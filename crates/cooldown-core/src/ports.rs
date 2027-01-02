//! The ports (traits) and the I/O-facing types that cross them.
//!
//! [`ToolRead`] is the read-side port the informational and gating use cases speak to: discovery,
//! dependency graphs, native policy, and lock-currency verification. [`ReleaseFetcher`] is the
//! registry-fetch port (classified releases and locked-release metadata), kept separate so the use
//! cases can only reach it through the run's release cache. [`ToolWrite`] is the mutation-side port
//! used only by commands that rewrite project state. [`PackageRegistry`] is the finer-grained port
//! each adapter is built from (constructor-injected, reusable and fakeable in unit tests).

use crate::error::{CoreError, Result};
use crate::fs::ManifestFamily;
use crate::model::{
    ApplyReport, ArtifactId, CandidateScope, Change, DepScope, Dependency, FetchContext,
    FileImages, LockComparison, LockInputs, LockReporting, LockVerifyReport, NestedOwnership,
    PackageId, Plan, Project, ProjectMarker, Release, ToolId, UnjudgedPackage, UpdateKind,
    VerifyReport, Version,
};
use crate::mutation::{
    AcceptedProjectState, MutationBaseline, ProjectMutationJournal, ProjectMutationState,
};
use crate::policy::{Origin, PolicyLayer, Rule, Selector, WindowSpec};
use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use jiff::{SignedDuration, Timestamp};
use std::cmp::Ordering;
use std::sync::Arc;

/// What an adapter can express, so the conformance suite can capability-gate the right invariants.
///
/// Each field is an independent capability flag describing a feature an tool adapter
/// supports. The conformance suite reads these to decide which invariants apply: an tool
/// without pseudo-versions, for example, is never asked to classify one. The flags describe what
/// the adapter *can* do, never what policy *should* do — they carry no opinions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent tool capability flags; a bitflags/enum would obscure each named capability"
)]
pub struct Capabilities {
    /// The tool has commit-pinned pseudo-versions (Go).
    pub has_pseudo: bool,
    /// The tool has `+incompatible`-style adoptable-but-untagged releases (Go).
    pub has_incompatible: bool,
    /// The tool has mutable dist-tags (npm `latest`).
    pub has_dist_tags: bool,
    /// `sync` can write the resolved policy back into native config.
    pub can_sync: bool,
    /// Releases are artifact-granular (a universal lock with per-file upload times, e.g. uv).
    pub artifact_granular: bool,
    /// The advisory database's ecosystem string for this tool's packages (`Go`, `crates.io`,
    /// `PyPI`, `npm`, `Maven`, `RubyGems`, `Hex`, `SwiftURL`), or `None` when the tool's mixed
    /// package graph has no safe single project-wide mapping (conda, pixi, Deno). The feature is
    /// then inert there, and any run with the feed enabled says so with an
    /// `advisory_ecosystem_unsupported` warning rather than pretending coverage.
    pub advisory_ecosystem: Option<&'static str>,
    /// The adapter honors [`Project::generated_members`]: a declared generated member's
    /// declarations follow the lock rather than drive candidates (cargo, for a cargo-hakari
    /// workspace-hack). `config` reports the declaration only where it is honored.
    pub honors_generated_members: bool,
}

/// The run's clock — the single source of the evaluation instant ("now").
///
/// Time is a port so the "now" boundary can be injected like any other dependency: production wires
/// a system clock, while tests and reproducible output (e.g. the README screenshots) wire a fixed
/// instant. The clock is sampled **once** at the start of a run and the resulting [`Timestamp`] is
/// threaded through the otherwise clock-free core, so every dependency in one run is judged against
/// the same "now" — sampling per call would let the instant drift mid-run. Implementations must be
/// `Send + Sync`.
pub trait Clock: Send + Sync {
    /// The current instant.
    fn now(&self) -> Timestamp;
}

/// The read-side port the use cases speak to, implemented once per tool adapter.
///
/// An `ToolRead` reads native project state (its dependencies and native cooldown config) and
/// verifies that native lock state is current. It is deliberately mechanism-only: it never decides
/// the cooldown (the core does) and never builds a [`Rule`]/[`WindowSpec`] (window normalisation
/// happens once, in [`normalize_native`]).
///
/// The registry-fetch methods live on the separate [`ReleaseFetcher`] port, so code holding a
/// `dyn ToolRead` *cannot* fetch releases — and therefore cannot sidestep the run's release cache.
///
/// The trait is made object-safe via [`macro@async_trait`] so the use cases can hold a
/// `dyn ToolRead` and drive any tool uniformly. Implementations must be `Send + Sync`.
#[async_trait]
pub trait ToolRead: Send + Sync {
    /// Returns the stable identifier of this tool (e.g. Go, Cargo, uv).
    ///
    /// Used to label diagnostics and to route projects to the adapter that detected them.
    fn id(&self) -> ToolId;

    /// Returns the adapter's [`Capabilities`] — what it can express, not opinions.
    ///
    /// The conformance suite and use cases read these flags to capability-gate behaviour, so the
    /// returned value must accurately reflect the features this adapter actually supports.
    fn capabilities(&self) -> Capabilities;

    /// Declares the marker by which projects of this tool are detected below a scan root.
    ///
    /// The orchestrator performs one gitignore-aware, exclude-aware scan for every adapter's
    /// marker.
    /// An adapter neither walks the tree nor decides `.gitignore` or exclude policy itself.
    fn project_marker(&self) -> ProjectMarker;

    /// Names the manifest family whose lease guards `project`: the file this tool rewrites at
    /// the root, which is the marker's manifest unless the adapter says otherwise.
    ///
    /// Tools of one family take turns at a root, since they rewrite the same file; tools of
    /// different families run side by side.
    /// The lane planner and every lease site read the family from here alone, so an adapter
    /// whose recorded manifest is not the file it rewrites overrides this to name the rewritten
    /// file.
    /// A tool that rewrites either of two spellings (deno's `deno.json` or `deno.jsonc`) keeps
    /// one family for both, since the family is a lease key rather than a path.
    fn lease_family(&self, _project: &Project) -> ManifestFamily {
        ManifestFamily::named(self.project_marker().manifest)
    }

    /// Reads how each of `nested` relates to the projects this run evaluates.
    ///
    /// For adapters that declare [`ProjectMarker::workspace_root`](crate::ProjectMarker), the
    /// orchestrator keeps only the topmost marked directory, because a workspace-root resolve
    /// already covers what lies below it. That claim is wrong for a nested directory the resolve
    /// does not actually reach — one that is a workspace root itself, one the enclosing root
    /// excludes, one no `members` entry matches — and an adapter overrides this to say so. Every
    /// `nested` entry lies strictly below a detected project root and carries the adapter's marker.
    ///
    /// The question is which *project* resolves the directory, so both sides of the scan are
    /// handed over: `primary` is the roots detection accepted, `nested` the directories under
    /// appeal. An adapter answers from those alone — it must not invent a project the run does not
    /// evaluate, because a resolve that never happens covers nothing.
    /// A [`Root`](NestedOwnership::Root) answer therefore names a directory that is either in
    /// `primary` or answered [`Standalone`](NestedOwnership::Standalone) in the same batch; the
    /// orchestrator rejects any other as a contract violation.
    ///
    /// The call is batched because `nested` holds every marked directory the topmost rule dropped —
    /// each member of a large workspace — and an adapter is expected to memoize its manifest loads
    /// across the batch rather than re-read one root manifest per member.
    ///
    /// The returned vector must be index-aligned with `nested`; the orchestrator rejects any other
    /// length rather than guessing which answer belongs to which directory.
    fn nested_ownership(
        &self,
        _primary: &[Utf8PathBuf],
        nested: &[Utf8PathBuf],
    ) -> Vec<NestedOwnership> {
        nested.iter().map(|_| NestedOwnership::Enclosing).collect()
    }

    /// Classifies a version-to-version movement of `package` using its native version semantics.
    ///
    /// The core normally carries [`UpdateKind`] from registry release metadata. This hook is for
    /// movements between two locked versions: those the final gate judges, and net rows synthesized
    /// after several lock movements collapse into one report row. Adapters that cannot classify
    /// arbitrary version strings cheaply can return `None`.
    fn classify_update_kind(
        &self,
        _package: &PackageId,
        _from: &str,
        _to: &str,
    ) -> Option<UpdateKind> {
        None
    }

    /// Whether this copy's attributed requirers admit a release on another line.
    fn requirers_admit(&self, _dep: &Dependency, _version: &Version) -> bool {
        false
    }

    /// Other packages tied to this copy by the same release in the resolved graph.
    /// The report can explain why a companion must wait without changing its window.
    fn release_companions(&self, _change: &Change, _graph: &[Dependency]) -> Vec<PackageId> {
        Vec::new()
    }

    /// Orders two versions of `package` by its native version semantics, or `None` when the adapter
    /// cannot.
    ///
    /// A [`ReleaseOrder`](crate::ReleaseOrder) only orders the releases of one listing, while this
    /// also orders versions that were looked up apart.
    fn compare_versions(
        &self,
        _package: &PackageId,
        _left: &str,
        _right: &str,
    ) -> Option<Ordering> {
        None
    }

    /// Translates an advisory database's version spelling into this tool's display spelling, so
    /// advisory range boundaries can be matched against the tool's release list (see
    /// [`classify_advisory`](crate::advisory::classify_advisory)).
    ///
    /// The identity default is correct for most tools; Go overrides it because OSV's `Go`
    /// ecosystem omits the `v` prefix the Go adapter displays.
    fn advisory_version(&self, version: &str) -> String {
        version.to_string()
    }

    /// Where a [`pinned`](Dependency::pinned) dependency without members has its pin, as a message
    /// names the place.
    fn pinned_in(&self) -> &'static str {
        "its manifest"
    }

    /// Confirms the advisory identities [`dependencies`](Self::dependencies) granted, with
    /// evidence only worth gathering when the advisory feed is about to be consulted — for npm,
    /// the package manager's *effective* registry routing, whose global and builtin layers no
    /// enumerable file walk can locate (they live at prefix-relative paths behind
    /// version-manager shims).
    ///
    /// The application calls this before identities are consumed — sent to the feed, matched
    /// against fetched advisories, or counted as withheld — and never on feed-disabled runs.
    /// An implementation may only *withhold* identities (set them to `None`), never grant or
    /// alter one, and handles its own failures by withholding — unknown routing must not pass
    /// as none. It should memoize per project: the residual gate re-reads the graph every
    /// pass. The default keeps the identities exactly as granted.
    async fn confirm_advisory_identities(&self, project: &Project, deps: &mut [Dependency]) {
        let _ = (project, deps);
    }

    /// Returns the **raw, unscoped** resolved dependencies for `project`.
    ///
    /// `scope` selects between direct-only dependencies and the full resolved graph, but this method
    /// applies no `--package` scoping and no `exclude` policy — the orchestrator owns those (it knows
    /// the run's config; an adapter must not). So the result still contains excluded/out-of-scope
    /// packages and their full [`members`](Dependency::members).
    ///
    /// Reporting commands must therefore read deps through the orchestrator's scoped path (which
    /// drops excluded members and out-of-scope packages), never this method directly. The only
    /// legitimate direct callers are whole-graph reads that intentionally need every dependency — the
    /// upgrade graph-violation check and the `explain` registry lookup — and they never surface
    /// `members`.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the manifest or lock cannot be read or parsed.
    async fn dependencies(&self, project: &Project, scope: DepScope) -> Result<Vec<Dependency>>;

    /// [`dependencies`](Self::dependencies) to judge what is locked, rather than to plan a change.
    ///
    /// They differ where the lock has several copies of a package that the project declares, and the
    /// tool can only upgrade all of them at once.
    /// Here a copy is [`direct`](Dependency::direct) only if the project's own declaration means it.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the manifest or lock cannot be read or parsed.
    async fn locked_dependencies(
        &self,
        project: &Project,
        scope: DepScope,
    ) -> Result<Vec<Dependency>> {
        self.dependencies(project, scope).await
    }

    /// The locked packages [`dependencies`](Self::dependencies) leaves out because they come from
    /// Git, a URL or a registry cooldown does not read.
    ///
    /// The project's own packages and local directories are not among them.
    /// Nor is a package that `dependencies` returns with an unknown age, or one whose lock
    /// [`verify_lock_current`](Self::verify_lock_current) never calls current, which `check`
    /// refuses.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the lock cannot be read or parsed.
    async fn unjudged(&self, project: &Project) -> Result<Vec<UnjudgedPackage>>;

    /// The workspace file whose build the project at `root` is a part of, such as a `go.work`.
    ///
    /// Projects with the same file share one build: `dependencies` lists a version that none of
    /// them requires itself for each of them, with a [`graph_ceiling`](Dependency::graph_ceiling).
    /// So a change of one project can bring in a version that the policy of another one forbids.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the workspace cannot be read.
    async fn shared_build(&self, _root: &Utf8Path) -> Result<Option<Utf8PathBuf>> {
        Ok(None)
    }

    /// The adapter's configured version-only invocation, when it has a native driver.
    fn version_command(&self) -> Option<crate::trace::ToolVersionCommand> {
        None
    }

    /// Declares exact native inputs and graph sources for a diagnostic snapshot.
    ///
    /// This is a filesystem-only inventory: it must not resolve, refresh, or mutate a project.
    /// The application streams these inputs while holding its existing project access lease.
    /// The default identifies only the manifest and explicitly declines complete coverage.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError`] when input ownership cannot be established.
    fn evidence(&self, project: &Project) -> Result<crate::trace::Evidence> {
        Ok(crate::trace::Evidence {
            inputs: vec![crate::trace::EvidenceInput {
                path: project.manifest.clone(),
                role: crate::trace::InputRole::Manifest,
            }],
            graphs: Vec::new(),
            limitations: vec![
                "this adapter does not declare a complete diagnostic input inventory".into(),
            ],
            environment: Vec::new(),
        })
    }

    /// Non-fatal observations about `project`'s manifests that a reporting command surfaces as
    /// warnings beside the rows [`dependencies`](Self::dependencies) returned — never anything
    /// that changes a row, a candidate, or a gate.
    ///
    /// The orchestrator calls this once per project read, right after `dependencies`, so an
    /// adapter may answer from what that read already established (cargo memoizes its
    /// generated-member facts per project root) rather than re-reading the graph.
    /// Cargo reports a member whose manifest carries a workspace-hack marker while the project
    /// declares no `[tool.cargo] generated-members`, and a declared generated member whose
    /// projection has gone stale — the hints [`Project::generated_members`] exists to make
    /// unnecessary. The default is empty.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the manifests or graph the observations
    /// need cannot be read.
    async fn manifest_notices(&self, _project: &Project) -> Result<Vec<crate::Diagnostic>> {
        Ok(Vec::new())
    }

    /// Every workspace member's declaration of `name`, for `explain`: the declared range, the
    /// version the member's own lock entry resolves to, and the manifest fields naming it —
    /// members the run excludes included, since the caller marks those.
    /// A member declaring the package at several ranges (one per manifest field) yields one
    /// declaration per range.
    /// The default is empty, for adapters whose lock records no per-member declarations.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the lock or a manifest cannot be read.
    async fn declarations(
        &self,
        _project: &Project,
        _name: &str,
    ) -> Result<Vec<crate::Declaration>> {
        Ok(Vec::new())
    }

    /// Re-derives the manifest-owned facts of `deps` after the orchestrator dropped the members at
    /// `excluded` from their attribution: [`pinned`](Dependency::pinned) and
    /// [`declared_bound`](Dependency::declared_bound) must reflect only the members that still own
    /// a row, or an excluded member's exact pin or explicit bound would keep holding — or start
    /// loosening — a dependency the run manages.
    /// Called with the already-pruned rows; a row with no member left is not the run's and is gone
    /// before this runs.
    /// The default does nothing, for adapters whose rows carry no member-level facts.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if a lock or manifest cannot be re-read.
    async fn rescope_members(
        &self,
        project: &Project,
        deps: &mut [Dependency],
        excluded: &[crate::MemberRef],
    ) -> Result<()> {
        let _ = (project, deps, excluded);
        Ok(())
    }

    /// Returns direct dependency-like requirements that exist only as manifest constraints, with no
    /// entry in the resolved lock graph. These are opt-in command inputs for flows that can evaluate
    /// and mutate a manifest floor directly (`outdated`/`upgrade`), not lock-gate inputs: commands
    /// that verify or fix the resolved graph read only [`dependencies`](ToolRead::dependencies).
    ///
    /// Each returned [`Dependency`] carries the requirement's lower-bound floor as its
    /// [`current`](Dependency::current), with empty `artifacts` and no graph floor/ceiling. The
    /// default is empty for tools whose actionable packages are all lock-backed.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the manifest cannot be read or parsed.
    async fn manifest_constraints(&self, _project: &Project) -> Result<Vec<Dependency>> {
        Ok(Vec::new())
    }

    /// Returns the tool's native cooldown config translated into the unified rule model.
    ///
    /// Each window is left RAW (see [`RawWindow`]) so the core normalises absolute-vs-rolling
    /// exactly once via [`normalize_native`]. Tools without a native cooldown concept (Go)
    /// return `None`.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the native config exists but cannot be parsed.
    async fn native_policy(&self, project: &Project) -> Result<Option<NativePolicyLayer>>;

    /// Verifies the lock is current relative to its manifest — the fail-closed `check` precondition.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] when the probe itself fails.
    /// A known stale lock or unsupported currency proof is reported in the
    /// [`LockVerifyReport`].
    async fn verify_lock_current(&self, project: &Project) -> Result<LockVerifyReport>;

    /// Whether one project's lock can resolve against another project's manifests, so an edit
    /// there can break it.
    ///
    /// The application [observes](ToolRead::lock_at_start) the locks of such a tool alone.
    fn locks_read_other_projects(&self) -> bool {
        false
    }

    /// Reads the lock before the run edits any project.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] when the probe fails.
    async fn lock_at_start(&self, project: &Project) -> Result<StartingLock> {
        let report = self.verify_lock_current(project).await?;
        Ok(StartingLock {
            current: (report.status == crate::LockStatus::Current).then(LockInputs::default),
            observed: Ok(None),
        })
    }

    /// Confirms that the inputs the last [`verify_lock_current`](ToolRead::verify_lock_current)
    /// of `project` proved current still match the files on disk, once the caller has read the
    /// graph that verdict covers.
    ///
    /// An adapter that verifies a copy of the project proves only the copy current, and the
    /// graph is read from the live files afterwards, so this binds the two reads together.
    /// The default confirms nothing, for adapters whose verification reads the live files
    /// themselves.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::LockConflict`] when an input changed, appeared, or vanished between
    /// the verification and this call.
    async fn confirm_verified_inputs(&self, _project: &Project) -> Result<()> {
        Ok(())
    }
}

/// Tells which releases of a dependency a caller wants.
pub type ReleaseFilter<'a> = dyn Fn(&Release) -> bool + Send + Sync + 'a;

/// The registry-fetch port: classified candidate releases and the locked release for a dependency.
///
/// Split out from [`ToolRead`] on purpose. These are the only methods that hit a registry, and the
/// application layer must route every listing and every locked release through the run-scoped release
/// cache (for single-flight dedup across a workspace and across `upgrade` fixpoint rounds) and
/// everything through the rate-limited HTTP client.
/// To make that non-optional, the use cases are never handed a `dyn ReleaseFetcher`: they hold a
/// [`ToolRead`] (which cannot fetch) and reach releases only through the `Workspace`, which caches
/// both. "Forgetting to cache" is then a compile error, not a code-review catch.
///
/// Adapters are typically assembled on top of the finer-grained [`PackageRegistry`] port. The trait
/// is object-safe via [`macro@async_trait`]; implementations must be `Send + Sync`.
///
/// # Contract
///
/// [`releases`](ReleaseFetcher::releases) must return its candidates sorted ascending by release
/// order — see [`debug_assert_sorted`], which the core relies on.
#[async_trait]
pub trait ReleaseFetcher: Send + Sync {
    /// Returns the classified candidate releases for `dep`, sorted ascending by release order.
    ///
    /// Each candidate carries its order, `kind_from_current`, and publish times, resolved via the
    /// underlying [`PackageRegistry`]. `fetch` supplies the project and artifact scope so each
    /// candidate's publish instant follows the candidate invariant (for artifact-granular tools,
    /// the instant reflects the artifacts selected by `fetch`).
    /// `candidates` communicates which candidate set the command actually cares about, so adapters
    /// such as Go can skip cross-major discovery unless it is in scope.
    ///
    /// Implementations must return the slice sorted ascending by order — see
    /// [`debug_assert_sorted`], which the core relies on.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the registry lookup fails.
    async fn releases(
        &self,
        dep: &Dependency,
        fetch: &FetchContext<'_>,
        candidates: CandidateScope,
    ) -> Result<Vec<Release>>;

    /// Warnings from incomplete release searches, collected once after all projects finish.
    fn release_warnings(&self) -> Vec<crate::Diagnostic> {
        Vec::new()
    }

    /// Marks which cached candidate releases of `dep` lie beyond what `project` declares: its
    /// explicit upper bound, and for Cargo its Rust version.
    ///
    /// The application calls this on its private clone after the shared registry lookup. Adapters
    /// that support either must classify it here instead of in [`releases`](Self::releases),
    /// because two projects can share a package/version cache key while declaring different
    /// requirements.
    fn classify_for_project(
        &self,
        _dep: &Dependency,
        _project: &Project,
        _releases: &mut [Release],
    ) {
    }

    /// Returns the currently-locked version of `dep` as a [`Release`].
    ///
    /// The returned release carries its `quality` (equal to `dep.current_quality`) and the publish
    /// instant of its locked artifacts. This is precisely what `check` evaluates for the pin.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the locked version cannot be read or its
    /// publish instant cannot be resolved.
    async fn locked_release(&self, dep: &Dependency, fetch: &FetchContext<'_>) -> Result<Release>;

    /// Derives the locked release from a candidate response when both registry operations are
    /// semantically equivalent.
    ///
    /// The default returns `None`: artifact- or project-sensitive registries may need a distinct
    /// lookup even when the candidate list contains the locked version. A registry adapter should
    /// opt in only when it can construct exactly the value [`locked_release`](Self::locked_release)
    /// would return, allowing the application cache to avoid the duplicate lookup.
    fn locked_release_from_candidates(
        &self,
        _dep: &Dependency,
        _releases: &[Release],
    ) -> Option<Release> {
        None
    }

    /// Whether this fetcher's results depend on the *asking project* (its lockfile, module graph, or
    /// resolved environment) rather than being a pure function of the package and version.
    ///
    /// The run-scoped release cache uses this to decide its key: a project-scoped fetcher is keyed
    /// per project, so two projects that share a `(package, version)` never serve each other's
    /// answer; a project-independent fetcher (a global registry index) is shared across the whole
    /// run. Defaults to `false` — correct for every registry-index adapter. Override to `true` when
    /// `releases`/`locked_release` read [`FetchContext::project`] or project-specific state beyond
    /// the declarations handled by [`classify_for_project`](Self::classify_for_project)
    /// (e.g. Go's per-module `go list -m -versions`, uv's per-project locked artifact times).
    fn releases_are_project_scoped(&self) -> bool {
        false
    }

    /// Every release of the package of `dep`, or `None` if [`releases`](Self::releases) leaves none
    /// out.
    ///
    /// Only `fix` asks for this, when the locked version is too young, since it can take many
    /// requests.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the registry lookup fails.
    async fn full_history(&self, _dep: &Dependency) -> Result<Option<Vec<Release>>> {
        Ok(None)
    }

    /// Dates older versions among `releases` that [`releases`](Self::releases) left without a date,
    /// newest first, until one that `wanted` accepts has `matured`.
    /// Returns whether one has.
    ///
    /// `fix` asks for this when the locked version of `dep` is too young, with the versions it could
    /// move to as `wanted`, and asks `matured` about one with its date.
    /// It fills in the caller's copy, so a later round, with another graph, starts afresh.
    /// Only an adapter that leaves dates out to save requests has any to look up.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the registry lookup fails.
    async fn date_older(
        &self,
        _dep: &Dependency,
        _releases: &mut [Release],
        _wanted: &ReleaseFilter<'_>,
        _matured: &ReleaseFilter<'_>,
        _fetch: &FetchContext<'_>,
    ) -> Result<bool> {
        Ok(false)
    }

    /// The releases of `requirer` whose own requirements admit `dependency` at `version`, or
    /// `None` when this tool cannot tell.
    ///
    /// `fix` reads this to propose older requirer versions that make room for a too-fresh
    /// dependency their current versions hold; the tool's resolver still decides whether a
    /// proposal resolves, so the answer only has to be good enough to propose and order.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the registry lookup fails.
    async fn releases_admitting(
        &self,
        _requirer: &PackageId,
        _dependency: &PackageId,
        _version: &Version,
    ) -> Result<Option<Vec<Version>>> {
        Ok(None)
    }
}

/// Observes candidate-level work hidden inside a tool's logical apply operation.
pub trait ApplyObserver: Send + Sync {
    /// Reports one native resolver invocation, optionally naming a candidate still being tried.
    ///
    /// A graph-only resolve has no candidate to start.
    /// The default forwards named invocations to [`candidate_started`](Self::candidate_started)
    /// for observers that only expose the current candidate.
    fn resolver_started(&self, change: Option<&Change>) {
        if let Some(change) = change {
            self.candidate_started(change);
        }
    }

    /// Reports the candidate whose native resolver operation is about to start.
    ///
    /// Batch-oriented adapters may leave this at its no-op default. Adapters that expand one
    /// logical plan into sequential native commands should call it immediately before each command
    /// so an application can expose the otherwise-hidden current candidate.
    fn candidate_started(&self, _change: &Change) {}
}

impl ApplyObserver for () {}

/// Who provides the project that an adapter's resolver trials run in.
#[derive(Clone, Copy)]
pub enum MutationExecution<'a> {
    /// The application: the source project under the cooperative project lease, or the generic copy
    /// for a preview.
    InPlace,
    /// The adapter: a faithful copy it stages itself, and publishes unless the run is a preview.
    Isolated(&'a dyn IsolatedMutationStrategy),
}

/// Prepares a tool-specific isolated project with a matching publication capability.
#[async_trait]
pub trait IsolatedMutationStrategy: Send + Sync {
    /// Stages every resolver input and output under the source project's captured coordination.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] when the source cannot be represented faithfully or changes while
    /// staging.
    async fn prepare(
        &self,
        source: &Project,
        coordination: &crate::fs::ProjectCoordination,
    ) -> Result<Box<dyn IsolatedMutation>>;
}

/// The source-visible state after publishing an accepted isolated trial.
#[derive(Debug)]
pub enum AcceptedPublication {
    /// Every accepted file is visible and no restart recovery remains pending.
    Published {
        /// Non-fatal durability or cleanup diagnostics.
        warnings: Vec<crate::Diagnostic>,
    },
    /// Every accepted file is visible, but a recovery marker still requires explicit cleanup.
    PublishedPendingRecovery {
        /// Non-fatal diagnostics recorded before marker cleanup became terminal.
        warnings: Vec<crate::Diagnostic>,
        /// The terminal recovery error that must be reported to the user.
        error: CoreError,
    },
}

/// How adapter-owned interrupted mutation state was settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDisposition {
    /// No interrupted mutation state was present.
    Unchanged,
    /// A completely published accepted candidate was retained.
    Accepted,
    /// A partial or speculative mutation was restored to its preimage.
    Restored,
    /// Only recovery artifacts remained and were consumed.
    CleanupOnly,
}

/// The settled recovery state and any non-fatal durability or cleanup diagnostics.
#[derive(Debug, Clone)]
pub struct MutationRecovery {
    /// The state selected by recovery.
    pub disposition: RecoveryDisposition,
    /// Non-fatal diagnostics produced after the visible state was settled.
    pub warnings: Vec<crate::Diagnostic>,
}

impl MutationRecovery {
    /// Constructs a recovery result without warnings.
    #[must_use]
    pub const fn settled(disposition: RecoveryDisposition) -> Self {
        MutationRecovery {
            disposition,
            warnings: Vec::new(),
        }
    }
}

/// A prepared isolated resolver trial tied to its accepted-state publisher.
#[async_trait]
pub trait IsolatedMutation: Send + Sync {
    /// The staged project that receives resolver mutations.
    fn project(&self) -> &Project;

    /// Captures the accepted outputs together with the source-input snapshot that authorized them.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if an output is outside the publication set or cannot be captured.
    fn accepted_state(&self) -> Result<AcceptedProjectState>;

    /// Revalidates the trial's topology and source inputs, then publishes its accepted state.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the source changed or publication cannot complete safely.
    async fn publish(&self, accepted: &AcceptedProjectState) -> Result<AcceptedPublication>;
}

/// A failed observation need not invalidate proof that the lock is current.
pub struct StartingLock {
    /// A current lock and the inputs the tool can identify.
    pub current: Option<LockInputs>,
    /// The lock other projects must respect, or the failure to report to the user.
    pub observed: Result<Option<Box<dyn ObservedLock>>>,
}

/// A lock that resolved when it was observed, which other projects' edits have to keep resolvable.
#[async_trait]
pub trait ObservedLock: Send + Sync {
    /// The tool's refusal to resolve the lock once the project at `root` has the files of `tree`,
    /// or `None` when a refresh resolves it or it reads none of the files that changed.
    ///
    /// `tree` is the project itself or a copy of it.
    /// Every other file is read as it is now, and only a throwaway copy is written.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] when the check cannot run, which says nothing about the files.
    async fn refusal(&self, root: &Utf8Path, tree: &Utf8Path) -> Result<Option<CoreError>>;
}

/// A project produced by an isolated mutation stage.
///
/// The private field prevents callers from wrapping an arbitrary [`Project`].
/// [`PreparedMutation::prepare_isolated`] separately checks that its tool family matches the
/// consuming writer and that the writer still declares isolated execution.
#[derive(Debug, Clone)]
pub struct IsolatedMutationProject {
    project: Project,
}

impl IsolatedMutationProject {
    /// The staged project represented by this capability.
    #[must_use]
    pub fn project(&self) -> &Project {
        &self.project
    }
}

impl dyn IsolatedMutation + '_ {
    /// Captures the staged-project capability needed by isolated-only mutation operations.
    #[must_use]
    pub fn mutation_project(&self) -> IsolatedMutationProject {
        IsolatedMutationProject {
            project: self.project().clone(),
        }
    }
}

/// An adapter apply attempt bound to its prepared mutation.
///
/// Adapters construct this value through [`PreparedMutation`] so an observed postimage cannot be
/// paired with another project or write set.
#[derive(Debug)]
pub struct ApplyAttempt {
    outcome: ApplyAttemptOutcome,
}

/// The ownership state produced by one validated adapter apply attempt.
///
/// A finished resolver failure may still have rewritten files, so it carries the postimage an
/// outer journal may conditionally restore.
/// A pending-recovery outcome deliberately carries no postimage because adapter-owned recovery
/// evidence is the only authority allowed to restore that state.
#[derive(Debug)]
pub enum ApplyAttemptOutcome {
    /// The adapter released mutation ownership to the application.
    Finished {
        /// The adapter's apply result.
        report: Result<ApplyReport>,
        /// The write set captured immediately after the adapter finished mutating it.
        postimage: Box<ProjectMutationState>,
    },
    /// Adapter-owned recovery evidence still controls the project state.
    PendingRecovery {
        /// The reason recovery evidence remains authoritative.
        detail: String,
    },
}

/// A project, plan, and rollback journal validated as one mutation authority.
///
/// Callers prepare this value through [`PreparedMutation::prepare`] and may derive only checked
/// plan subsets from it.
/// Its private fields prevent a plan from being paired with another project's journal at a
/// mutation boundary.
/// Dispatch is bound to a tool family, not to one concrete adapter instance.
#[derive(Debug, Clone)]
pub struct PreparedMutation {
    project: Project,
    plan: Plan,
    /// The changes planned beside this operation but left out of it (see [`Self::withheld`]).
    withheld: Vec<Change>,
    journal: Arc<ProjectMutationJournal>,
    baseline: Arc<MutationBaseline>,
    tool: ToolId,
    execution: PreparedMutationExecution,
    /// The root of the source project `project` stands for, `None` until a caller names it
    /// ([`Self::with_source_root`]).
    source_root: Option<Utf8PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreparedMutationExecution {
    InPlace,
    Isolated,
}

impl PreparedMutation {
    /// Captures the adapter's write set and binds it to `project` and `plan`.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] when the writer requires isolated execution, cannot capture the
    /// write set, or produces a journal that does not authorize the supplied project.
    pub async fn prepare(writer: &dyn ToolWrite, project: &Project, plan: &Plan) -> Result<Self> {
        if !matches!(writer.mutation_execution(), MutationExecution::InPlace) {
            return Err(CoreError::LockConflict(format!(
                "{} mutations require an adapter-prepared isolated project",
                writer.mutation_tool().as_str()
            )));
        }
        Self::prepare_for(writer, project, plan, PreparedMutationExecution::InPlace).await
    }

    /// Captures and binds an operation for an adapter-created isolated project.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] when the adapter cannot capture the write set or the resulting
    /// journal does not authorize the staged project.
    pub async fn prepare_isolated(
        writer: &dyn ToolWrite,
        project: &IsolatedMutationProject,
        plan: &Plan,
    ) -> Result<Self> {
        if !matches!(writer.preview_execution(), MutationExecution::Isolated(_)) {
            return Err(CoreError::LockConflict(
                "isolated project capability does not belong to an isolated mutation adapter"
                    .to_string(),
            ));
        }
        Self::prepare_for(
            writer,
            project.project(),
            plan,
            PreparedMutationExecution::Isolated,
        )
        .await
    }

    async fn prepare_for(
        writer: &dyn ToolWrite,
        project: &Project,
        plan: &Plan,
        execution: PreparedMutationExecution,
    ) -> Result<Self> {
        let tool = writer.mutation_tool();
        if project.kind != tool {
            return Err(CoreError::LockConflict(format!(
                "{} mutation authority cannot prepare a {} project",
                tool.as_str(),
                project.kind.as_str()
            )));
        }
        let journal = writer.mutation_journal(project, plan).await?;
        journal.validate_project(&project.root)?;
        let baseline = writer.mutation_baseline(project, plan).await?;
        Ok(PreparedMutation {
            project: project.clone(),
            plan: plan.clone(),
            withheld: Vec::new(),
            journal: Arc::new(journal),
            baseline: Arc::new(baseline),
            tool,
            execution,
            source_root: None,
        })
    }

    /// Names `root` as the root of the source project this operation's project stands for: the
    /// project's own root, or the source of a copy, such as a preview, that it runs in.
    #[must_use]
    pub fn with_source_root(self, root: &Utf8Path) -> Self {
        PreparedMutation {
            source_root: Some(root.to_owned()),
            ..self
        }
    }

    /// The root of the source project this operation's project stands for, or `None` when no
    /// caller named it, so an adapter cannot tell its project from a copy.
    ///
    /// An adapter that lets its resolver write outside the project judges those places against
    /// it, since a copy's own root says nothing about the source.
    #[must_use]
    pub fn source_root(&self) -> Option<&Utf8Path> {
        self.source_root.as_deref()
    }

    /// Revalidates the operation and its write set for one dispatch by `writer`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::LockConflict`] when the writer's tool family differs or it does not
    /// execute operations prepared this way, or when the project identity or writable topology
    /// changed after preparation.
    pub fn parts_for(
        &self,
        writer: &(impl ToolWrite + ?Sized),
    ) -> Result<(&Project, &Plan, &ProjectMutationJournal)> {
        let tool = writer.mutation_tool();
        if tool != self.tool {
            return Err(CoreError::LockConflict(format!(
                "{} tool family cannot dispatch an operation prepared for {}",
                tool.as_str(),
                self.tool.as_str()
            )));
        }
        let (accepted, prepared_for) = match self.execution {
            PreparedMutationExecution::InPlace => (
                matches!(writer.mutation_execution(), MutationExecution::InPlace),
                "in-place execution",
            ),
            PreparedMutationExecution::Isolated => (
                matches!(writer.preview_execution(), MutationExecution::Isolated(_)),
                "a copy its adapter staged",
            ),
        };
        if !accepted {
            return Err(CoreError::LockConflict(format!(
                "{} refuses an operation prepared for {prepared_for}",
                tool.as_str()
            )));
        }
        self.journal.validate_project(&self.project.root)?;
        Ok((&self.project, &self.plan, self.journal.as_ref()))
    }

    /// The plan carried by this prepared operation.
    #[must_use]
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// The project-bound rollback journal for this operation.
    #[must_use]
    pub fn journal(&self) -> &ProjectMutationJournal {
        self.journal.as_ref()
    }

    /// The changes planned beside this operation but left out of it: the ones a caller withholds
    /// explicitly ([`Self::withholding`]), and the prepared changes a retry subset leaves out,
    /// accumulated across nested subsets.
    ///
    /// They are observation-only: an adapter never applies, pins, widens, or authorizes them.
    /// An adapter that reports moves per copy and incoming edge reads them so that a partial move of
    /// a withheld change's copy, which carries that change's exact source and target, is never
    /// reported as an applied row the caller would read as the withheld change landing.
    #[must_use]
    pub fn withheld(&self) -> &[Change] {
        &self.withheld
    }

    /// Withholds `changes` from this operation as well, as changes planned beside it that it
    /// leaves out ([`Self::withheld`]).
    ///
    /// A change this operation applies is never withheld from it, so one listed here too is
    /// ignored.
    #[must_use]
    pub fn withholding(mut self, changes: &[Change]) -> Self {
        let planned = &self.plan.changes;
        self.withheld.extend(
            changes
                .iter()
                .filter(|change| !planned.contains(change))
                .cloned(),
        );
        self
    }

    /// The read-only files the adapter captured when this operation was prepared
    /// ([`ToolWrite::mutation_baseline`]), shared with every subset derived from it.
    #[must_use]
    pub fn baseline(&self) -> &Arc<MutationBaseline> {
        &self.baseline
    }

    /// Binds a finished adapter report and postimage to this operation's mutation authority.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::LockConflict`] when `postimage` belongs to another project or does not
    /// contain this operation's complete write set.
    pub fn finished_attempt(
        &self,
        report: Result<ApplyReport>,
        postimage: &ProjectMutationState,
    ) -> Result<ApplyAttempt> {
        let postimage = Box::new(postimage.state_for(self.journal())?);
        Ok(ApplyAttempt {
            outcome: ApplyAttemptOutcome::Finished { report, postimage },
        })
    }

    /// Retains adapter-owned recovery authority instead of releasing state to the application.
    #[must_use]
    pub fn pending_recovery_attempt(&self, detail: String) -> ApplyAttempt {
        ApplyAttempt {
            outcome: ApplyAttemptOutcome::PendingRecovery { detail },
        }
    }

    /// Derives a retry operation containing only changes authorized by this operation.
    ///
    /// All non-change plan policy remains identical to the prepared operation.
    /// The changes left out join [`Self::withheld`].
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::LockConflict`] when `changes` contains a change absent from the
    /// prepared plan or repeats one more times than the prepared plan does.
    pub fn subset(&self, changes: Vec<Change>) -> Result<Self> {
        let mut available = self.plan.changes.clone();
        for change in &changes {
            let Some(position) = available.iter().position(|candidate| candidate == change) else {
                return Err(CoreError::LockConflict(format!(
                    "retry plan contains unauthorized mutation for {}",
                    change.package.name
                )));
            };
            available.remove(position);
        }
        let mut plan = self.plan.clone();
        plan.changes = changes;
        let mut withheld = self.withheld.clone();
        withheld.extend(available);
        Ok(PreparedMutation {
            project: self.project.clone(),
            plan,
            withheld,
            journal: Arc::clone(&self.journal),
            baseline: Arc::clone(&self.baseline),
            tool: self.tool,
            execution: self.execution,
            source_root: self.source_root.clone(),
        })
    }
}

impl ApplyAttempt {
    /// Revalidates this attempt against the operation receiving its result.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::LockConflict`] when a finished postimage came from another project or
    /// write set.
    pub fn into_outcome_for(self, mutation: &PreparedMutation) -> Result<ApplyAttemptOutcome> {
        match self.outcome {
            ApplyAttemptOutcome::Finished { report, postimage } => {
                let postimage = Box::new(postimage.state_for(mutation.journal())?);
                Ok(ApplyAttemptOutcome::Finished { report, postimage })
            }
            ApplyAttemptOutcome::PendingRecovery { detail } => {
                Ok(ApplyAttemptOutcome::PendingRecovery { detail })
            }
        }
    }
}

/// The alternative targets an upgrade may retry when a planned target fails to land, as a
/// writer declares through [`ToolWrite::target_fallback`].
///
/// Every alternative is a matured version cooldown already judged adoptable (or exempt) for the
/// same dependency, so a fallback never admits a target the planner would not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TargetFallback {
    /// A held or rejected target stays held; nothing else is tried.
    #[default]
    None,
    /// The highest adoptable target on the current version's major line, tried only for a
    /// candidate whose planned target crosses to another line.
    ///
    /// A rejected cross-major candidate thus still adopts, as best effort, what a run without
    /// `--major` would have, and its major target stays reported as held with its original
    /// reason.
    /// The retries carry only these in-line targets on top of the accepted subset: one joint
    /// attempt, then one attempt per candidate when there are several.
    /// A candidate held as not eligible has no in-line target, because its missing editable
    /// requirement holds every target alike.
    /// When no rejected candidate has an in-line target, the run's outcome is exactly what it
    /// would be without a fallback.
    CurrentLine,
    /// Up to three lower adoptable targets on the line of the selected target, newest first, and
    /// then [`CurrentLine`](Self::CurrentLine)'s target for a candidate none of them lands.
    ///
    /// Every held or rejected candidate enters the lower-target retries, and a candidate with no
    /// lower target keeps its original target in them.
    /// `upgrade --fast` skips the lower targets.
    LowerThenCurrentLine,
}

/// The mutation-side port for tools that can rewrite project state.
///
/// Read-only commands depend only on [`ToolRead`]. Commands such as `upgrade` and `sync` opt
/// into this narrower side explicitly so they are the only call sites coupled to rollback/build
/// mechanics.
#[async_trait]
pub trait ToolWrite: Send + Sync {
    /// Returns the stable tool-family identifier authorized to consume prepared mutations.
    fn mutation_tool(&self) -> ToolId;

    /// Checks prerequisites shared by every candidate before planning a project's changes.
    ///
    /// A failure here stops the whole pass, including previews, before candidate isolation.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the tool cannot complete a change in this project.
    async fn check_update(&self, _project: &Project) -> Result<()> {
        Ok(())
    }

    /// Removes changes the project prevents the writer from requesting, before any trial.
    ///
    /// The caller reports the returned holds against the final graph.
    /// A resolve can still move a held copy as a consequence of another request.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] when the project's constraints cannot be read.
    async fn static_holds(
        &self,
        _project: &Project,
        _changes: &mut Vec<Change>,
        _excluded: &[crate::MemberRef],
    ) -> Result<Vec<crate::Skipped>> {
        Ok(Vec::new())
    }

    /// Selects where the resolver trials of a run that changes the source project run.
    fn mutation_execution(&self) -> MutationExecution<'_> {
        MutationExecution::InPlace
    }

    /// Selects where the resolver trials of a preview run, which never publishes.
    ///
    /// For [`MutationExecution::InPlace`] the application makes the generic copy that
    /// [`Self::resolve_inputs`] and [`Self::external_resolve_roots`] describe.
    fn preview_execution(&self) -> MutationExecution<'_> {
        self.mutation_execution()
    }

    /// Whether this tool's apply engine judges the settled lock for a package left at several
    /// resolved copies (Cargo and pnpm's whole-graph settlement guards), so that
    /// [`Plan::single_copy`](crate::Plan::single_copy) and `--fail-on-new-duplicate` have an
    /// effect. An engine without the guard leaves the policy inert, and the run says so rather
    /// than letting a CI job believe its graph is gated.
    fn guards_duplicate_copies(&self) -> bool {
        false
    }

    /// Whether applying a change installs, fetches, or compiles into an environment rather than
    /// only rewriting the manifest and lock: Swift's `package resolve` fetches and builds
    /// dependencies into directories a build writes too and an environment variable can share.
    ///
    /// Such an apply takes the environment turn a `--build` step takes, so it never overlaps
    /// another lane's install or build in an environment the lanes share.
    /// A tool whose apply only rewrites files and its own registry cache, which every package
    /// manager guards itself (cargo, pip's requirements rewrite, `uv lock`, `poetry lock`, the npm
    /// family's `--lockfile-only`, Bundler's `bundle lock`, Mix's fetch into a scratch directory),
    /// leaves this `false` and applies side by side.
    fn mutation_installs(&self) -> bool {
        false
    }

    /// Whether this tool's apply engine can move a *transitive* planned change — pin a package no
    /// manifest declares to an exact lock version (cargo's per-spec `--precise` pins, pnpm's
    /// temporary qualified overrides, `go get`, uv's `--upgrade-package`, Bundler's relock with
    /// each target the only candidate, Mix's relock from a lock holding each target).
    /// `upgrade` plans graph-wide transitive advance only when this holds; an engine that needs a
    /// declared requirement (npm/yarn/bun per-package landing) would report every such candidate
    /// not-eligible, so it keeps direct-only upgrade planning.
    /// `fix` is unaffected — a too-fresh transitive is a policy violation that must at least be
    /// reported.
    fn supports_transitive_advance(&self) -> bool {
        false
    }

    /// Whether this tool's apply widens a declared upper bound
    /// ([`Dependency::declared_bound`](crate::Dependency::declared_bound)) when
    /// [`Plan::rewrite`](crate::Plan::rewrite) is [`RewriteMode::Always`](crate::RewriteMode::Always).
    ///
    /// Only then may `upgrade --rewrite` plan past such a bound.
    /// Otherwise the run plans under [`RewriteMode::Auto`](crate::RewriteMode::Auto), the bound
    /// holds, and its row tells the reader to loosen the requirement.
    fn widens_declared_bounds(&self) -> bool {
        false
    }

    /// Whether this tool's apply repins a direct dependency's exact pin to a downgrade target when
    /// [`Plan::rewrite_pins`](crate::Plan::rewrite_pins) asks.
    ///
    /// Only then may `fix --downgrade-pinned` plan such a downgrade.
    /// Otherwise the pin is left in place with a warning to lower it by hand.
    fn repins_exact_pins(&self) -> bool {
        false
    }

    /// Which alternative targets upgrade trials may retry after a planned target fails to land.
    ///
    /// The executor bounds the retries, never trades an accepted target away, and reports the
    /// target that actually lands.
    /// See [`TargetFallback`] for each strategy's contract.
    fn target_fallback(&self) -> TargetFallback {
        TargetFallback::None
    }

    /// The position in `changes` of the one planned change a failed apply's `error` names as its
    /// cause, when the tool's own message identifies exactly one.
    ///
    /// Recovery tries the batch without that change before it isolates culprits by trial, so a
    /// wrong name costs one trial and never a hold.
    /// The default names none.
    fn named_culprit(&self, _error: &CoreError, _changes: &[Change]) -> Option<usize> {
        None
    }

    /// Absolute paths that this tool's resolver must read during a trial resolve but that the
    /// selective preview copy would not stage on its own — local path/editable dependency
    /// sources whose relative references would otherwise escape a throwaway project copy and
    /// dangle (`editable+../sibling` resolving to a path that does not exist under the copy's
    /// temp root). Roots are usually directories *outside* the project root; a single file (a
    /// local wheel/sdist archive) is valid too — even in-tree, where its extension matches no
    /// resolver-input filter — and is staged verbatim. The generic preview copy stages each root
    /// at its relative position.
    /// Adapters with tool-specific staging (cargo) handle their own topology and keep the
    /// default.
    ///
    /// # Errors
    ///
    /// Returns the error that keeps the adapter from naming every root an apply would stage, so
    /// the preview fails as the apply would rather than resolving a copy that lacks them.
    async fn external_resolve_roots(&self, _project: &Project) -> Result<Vec<camino::Utf8PathBuf>> {
        Ok(Vec::new())
    }

    /// Makes the preview copy of `project` stand for it, once all files are in place.
    ///
    /// A file beside the project can name it by an absolute path, which still leads to the original.
    /// `staged` has the place in the copy of each
    /// [external root](Self::external_resolve_roots) that is there.
    ///
    /// # Errors
    ///
    /// Returns the error that keeps the copy from standing for the project.
    async fn finish_preview(
        &self,
        _project: &Project,
        _copy: &Project,
        _staged: &std::collections::HashMap<camino::Utf8PathBuf, camino::Utf8PathBuf>,
    ) -> Result<()> {
        Ok(())
    }

    /// Captures the current contents of only the files `plan` may mutate.
    ///
    /// The returned [`ProjectMutationJournal`] is the rollback token the application layer restores
    /// if the trial is rejected or if `apply` fails after mutating files.
    /// The journal is scoped to this exact `project` and `plan`, so adapters should capture the
    /// smallest file set they may rewrite under `project.root`.
    /// A file outside the project the apply may rewrite, such as a shared workspace file, is
    /// captured through [`ProjectMutationJournal::capture_with_external`] and named by
    /// [`shared_write_files`](ToolWrite::shared_write_files).
    /// [`PreparedMutation::prepare`] binds the journal to the project and plan before handing the
    /// resulting capability to [`apply`](ToolWrite::apply).
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the relevant local files cannot be read.
    async fn mutation_journal(
        &self,
        project: &Project,
        plan: &Plan,
    ) -> Result<ProjectMutationJournal>;

    /// Names the files outside `project`'s own ownership that its mutations may rewrite, such as
    /// a Go workspace's `go.work` that sibling projects share.
    ///
    /// A run that mutates the project in place leases each file for the whole project run,
    /// before any journal is captured, so two cooldown processes never trial one shared file at
    /// once.
    /// Every file a [`mutation_journal`](ToolWrite::mutation_journal) declares through
    /// [`ProjectMutationJournal::capture_with_external`] must be among these, or the run refuses
    /// the mutation; paths are absolute and compared after
    /// [`canonical_shared_file`](crate::canonical_shared_file).
    /// The default names none.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the adapter cannot determine the files, such as when the tool
    /// that reports them fails.
    async fn shared_write_files(&self, _project: &Project) -> Result<Vec<camino::Utf8PathBuf>> {
        Ok(Vec::new())
    }

    /// Captures the read-only files every trial of this mutation is judged against, such as
    /// manifests the adapter must not write but whose declarations bind the resolve, and any fact
    /// the adapter [records](MutationBaseline::record) beside them.
    ///
    /// [`PreparedMutation::prepare`] captures it once, after the journal, and every recovery
    /// subset shares it, so a trial never judges against state an earlier trial left.
    /// The default captures nothing.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if a baseline file exists but cannot be read.
    async fn mutation_baseline(
        &self,
        _project: &Project,
        _plan: &Plan,
    ) -> Result<MutationBaseline> {
        Ok(MutationBaseline::default())
    }

    /// Applies a prepared operation and reports what was applied or skipped.
    ///
    /// Mechanics only (manifest rewrites, MVS, resolver runs).
    /// **Whole-plan** rollback belongs to
    /// the application layer: it captures a [`ProjectMutationJournal`] before calling `apply`,
    /// restores it if the trial is rejected, and verifies the resulting graph before
    /// committing/reporting a planned change as applied. An adapter MAY additionally restore that
    /// same journal internally to reject individual candidates whose landing it can prove wrong
    /// (the npm-family peer verification does), provided every rejected candidate is reported as
    /// a skip and the tree it returns is consistent — never a partially-applied state the caller
    /// cannot see. An adapter should still return only changes it believes reached their exact
    /// [`Change::to`] target, plus any collateral lock diff it can
    /// derive from the before/after lock state. Skips are reported as `Ok` data in the
    /// [`ApplyReport`], not errors.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::LockConflict`] when the prepared
    /// project's identity or writable topology changed.
    /// Returns another [`CoreError`] if the manifest cannot be rewritten or
    /// re-locking fails.
    async fn apply(&self, mutation: &PreparedMutation) -> Result<ApplyReport>;

    /// Applies a prepared operation like [`apply`](ToolWrite::apply), reporting sequential native
    /// candidate work through `observer`, and hands back the state the apply left in its write set.
    ///
    /// The apply starts from the prepared state, [`ProjectMutationJournal::state_for`] of the
    /// prepared journal, and advances it only through its own steps: a checked write
    /// ([`ProjectMutationState::write_owned`]), a checked restore
    /// ([`ProjectMutationState::restore_journal`]), or what a native command wrote to the files it
    /// may write ([`ProjectMutationState::run_native`]).
    /// It never takes a capture of the disk for that state, which would claim a change someone
    /// else made while the apply ran as cooldown's own and let a later rollback overwrite it.
    /// The method has no default, so no adapter inherits such a capture.
    /// An adapter that invokes its resolver once per candidate notifies the observer before each
    /// invocation.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the carried state cannot be bound to the operation.
    /// The adapter's own apply error remains inside [`ApplyAttemptOutcome::Finished`] so the caller
    /// receives the carried state even after a failed resolver mutates files.
    async fn apply_with_observer(
        &self,
        mutation: &PreparedMutation,
        observer: &dyn ApplyObserver,
    ) -> Result<ApplyAttempt>;

    /// Opt-in compile/sync after re-locking (the `--build` step).
    ///
    /// [`apply`](ToolWrite::apply) already guarantees a consistent, resolvable lock; this is the
    /// expensive extra confidence step that actually builds or syncs the project.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the build/sync invocation itself fails to run;
    /// a failed build is reported in the [`VerifyReport`].
    async fn build(&self, project: &Project) -> Result<VerifyReport>;

    /// Refreshes the lockfile before a read-only command evaluates it.
    ///
    /// This is opt-in for commands such as `check --lock` and `outdated --lock`: the caller has
    /// explicitly allowed a pre-read lockfile mutation so the following graph read can rely on the
    /// package manager's own resolver instead of merely probing a pre-existing lock. Adapters that
    /// cannot refresh locks independently return `None`.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the package manager cannot be spawned or
    /// rejects the refresh — a failed refresh establishes nothing about the lock, so it must stay
    /// fatal even where a *stale* lock may be waved through (`--allow-stale-lock`), exactly like
    /// a [`verify_lock_current`](ToolRead::verify_lock_current) probe that cannot run.
    /// A non-current [`LockVerifyReport`] is reserved for a refresh that ran and still left the
    /// lock out of date.
    ///
    /// A caller that tracks the lock passes `state`, whose files include it, and the refresh runs
    /// every command that may write it through
    /// [`ProjectMutationState::run_native`], so `state` ends holding only the writes the refresh
    /// made, failed or not.
    async fn refresh_lock(
        &self,
        _project: &Project,
        _state: Option<&mut ProjectMutationState>,
    ) -> Result<Option<LockVerifyReport>> {
        Ok(None)
    }

    /// Re-resolves a lock that edits this run made to its [inputs](LockInputs) left
    /// unresolvable, rather than merely stale: the package manager cannot satisfy the new
    /// requirements without moving locked packages that the ordinary
    /// [`refresh_lock`](ToolWrite::refresh_lock) keeps where they are.
    ///
    /// The adapter releases only the locked packages the resolver's conflict names, and the run
    /// gates whatever they resolve to before it evaluates the project.
    /// Returns `None` when the lock resolves as it is, or when the adapter has no such refresh.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the lock still does not resolve, for the same
    /// reason a failed [`refresh_lock`](ToolWrite::refresh_lock) is fatal.
    /// `state` is tracked as [`refresh_lock`](ToolWrite::refresh_lock) tracks it.
    async fn refresh_conflicted_lock(
        &self,
        _project: &Project,
        _state: Option<&mut ProjectMutationState>,
    ) -> Result<Option<LockVerifyReport>> {
        Ok(None)
    }

    /// What this writer reports of the lock its runs write: no lock, a lock it cannot pair yet,
    /// or one whose moves [`compare_lock`](ToolWrite::compare_lock) proves.
    ///
    /// The default is [`LockReporting::NoLock`], for a tool that edits manifests or installs
    /// into an environment.
    fn lock_reporting(&self) -> LockReporting {
        LockReporting::NoLock
    }

    /// Project-relative manifests a paired writer reads beside the lock at its first
    /// in-place write. Reading these files grants no authority to edit or restore them.
    ///
    /// The default names no extra manifests.
    ///
    /// # Errors
    ///
    /// Returns a `CoreError` when the writer cannot discover the manifests. The report can still
    /// use the files from the mutation journal.
    async fn lock_report_manifest_paths(&self, _project: &Project) -> Result<Vec<Utf8PathBuf>> {
        Ok(Vec::new())
    }

    /// Compares `before` and `after`, two images of the lock a [`LockReporting::Paired`] writer
    /// names.
    ///
    /// Each image holds the lock at its path and any manifests captured beside it, which can
    /// identify a declaration the lock alone cannot; a file a side lacks is evidence for neither.
    /// A lock captured absent records no release, and an image that did not capture the lock
    /// compares to nothing.
    /// A move is claimed only through a requirement both images identify uniquely, so a package
    /// that joined or left the lock, a requirement whose holder changed, and an ambiguous entry
    /// move nothing; nor do a change of source and a version the tool cannot order.
    /// Every release that left or entered the lock is listed whether or not a move ends at it
    /// ([`LockComparison::departed`], [`LockComparison::arrived`]), so the report can name each
    /// change no move accounts for.
    /// The comparison reads no file: `project` supplies only its configuration, such as its
    /// generated members.
    /// The default, for a writer without such a lock, proves no move and lists no release.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::LockUnreadable`] when an image cannot be parsed, or when a release
    /// that left or entered the lock has no version a report row could name.
    fn compare_lock(
        &self,
        _project: &Project,
        _before: &FileImages,
        _after: &FileImages,
    ) -> Result<LockComparison> {
        Ok(LockComparison::default())
    }

    /// Whether the lock in `image` still locks the package `name` at `version` from the source
    /// whose releases this tool's reader gives an advisory identity, under the tool's own version
    /// equality.
    ///
    /// The run asks it of the last image of its lock for each release that fixes an advisory and
    /// that a committed change moved away from, so a warning that the fix is no longer locked
    /// rests on the lock the run leaves.
    /// A release of the same name and version from another source, such as a private index,
    /// does not count.
    /// `None` when the writer cannot tell, as for an image it cannot read; the default, for a
    /// writer that does not read its lock's releases.
    fn locks_advisory_release(
        &self,
        _image: &FileImages,
        _name: &str,
        _version: &Version,
    ) -> Option<bool> {
        None
    }

    /// Whether [`refresh_lock`](ToolWrite::refresh_lock) can perform a standalone lock refresh.
    ///
    /// The application uses this to avoid taking a project mutation lock and printing refresh
    /// progress for adapters whose default implementation is a no-op.
    fn supports_lock_refresh(&self) -> bool {
        false
    }

    /// Whether a successful [`apply`](ToolWrite::apply) run proves the adapter's lockfile is current.
    ///
    /// Some adapters cannot independently verify an arbitrary existing lock, but their mutating path
    /// delegates to the package manager's own lock refresh command. After that command succeeds, the
    /// lock is current for this run even if `check` must still fail closed on a pre-existing lock.
    fn successful_apply_proves_lock_current(&self) -> bool {
        false
    }

    /// Refuses a read when adapter-owned interrupted mutation state is pending.
    ///
    /// The application calls this while holding shared project access.
    /// Implementations must not recover or otherwise mutate project state through this read-side
    /// hook.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] describing the pending transaction.
    async fn ensure_no_pending_mutation(&self, _project: &Project) -> Result<()> {
        Ok(())
    }

    /// Recovers adapter-owned state left by an interrupted mutation.
    ///
    /// The application invokes this at the start of a mutation lifecycle while holding the
    /// project's exclusive mutation lock represented by `coordination`.
    /// Read-side adapter methods must never perform recovery; they should instead report pending
    /// state without modifying the project.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if pending state cannot be validated or recovered.
    async fn recover_pending_mutation(
        &self,
        _project: &Project,
        _coordination: &crate::fs::ProjectCoordination,
    ) -> Result<MutationRecovery> {
        Ok(MutationRecovery::settled(RecoveryDisposition::Unchanged))
    }

    /// Captures the adapter-owned lock state needed to report edge bindings across a whole run.
    ///
    /// The application treats a returned snapshot as evidence that
    /// [`normalize_lock_edges`](ToolWrite::normalize_lock_edges) can produce an authoritative final
    /// edge report.
    /// Adapters without ambiguous lock edges return [`None`].
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the adapter's edge-bearing lock state cannot be
    /// read.
    async fn lock_edge_snapshot(&self, _project: &Project) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }

    /// Enforces the final lock **edge-binding** policy and reports its net relationship changes.
    ///
    /// `before` is the adapter snapshot of the lock before the run's first mutation of it, a
    /// refresh of a lock the run staled included.
    /// `committed` carries per-batch edge evidence, and an earlier pass's audit, whose corrective
    /// provenance may not be derivable from that snapshot when a target package was introduced
    /// during the run.
    /// Adapters reconcile both with the final saved lock, discarding superseded attempts.
    /// Every write the enforcement makes is a checked write through `owned`, the state of the
    /// mutation's write set, which the caller keeps whether the enforcement succeeds or fails.
    /// A healing policy such as
    /// [`EdgePolicy::Canonicalize`](crate::EdgePolicy) still runs when no version change landed.
    /// Adapters without ambiguous edge bindings keep the default no-op.
    /// A mutating implementation must require [`PreparedMutation::parts_for`] before touching the
    /// project.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the package manager cannot be spawned, the
    /// lock cannot be read, or the metadata the policy's requirement checks need cannot be fetched
    /// — a failed prerequisite must surface as the project error it is, never as a successful
    /// no-op.
    /// A correction that fails the adapter's own lock verification is rolled back and reported as
    /// held, not an error.
    async fn normalize_lock_edges(
        &self,
        _mutation: &PreparedMutation,
        _owned: &mut ProjectMutationState,
        _policy: crate::EdgePolicy,
        _before: Option<&[u8]>,
        _committed: &[crate::EdgeRebind],
    ) -> Result<crate::EdgeNormalizationReport> {
        Ok(crate::EdgeNormalizationReport::default())
    }

    /// Whether native sync of `project` needs evaluated exact locked-version admissions.
    ///
    /// Opting in requests read-side evaluation under the sync lease before writing.
    /// Evaluation failures preserve existing exact admissions while syncing the remaining policy.
    /// An adapter serving several native formats under one tool answers per project, so a
    /// project whose format has no native exemption list never pays for the evaluation.
    fn requires_sync_admission_evaluation(&self, _project: &Project) -> bool {
        false
    }

    /// Which locked versions of `project` the admission evaluation for `policy` must judge, so a
    /// sync that needs only a few verdicts does not fetch release metadata for every locked
    /// package.
    ///
    /// Asked only where [`requires_sync_admission_evaluation`] opts in, under the sync lease and
    /// before the evaluation, with `policy` as [`write_native`] then receives it apart from its
    /// [`admitted_versions`](ResolvedPolicy::admitted_versions).
    /// A bounded answer must leave every write and warning of [`write_native`] exactly as the
    /// full evaluation would, so an adapter that cannot bound them answers
    /// [`SyncAdmissionScope::Every`], the default.
    ///
    /// [`requires_sync_admission_evaluation`]: ToolWrite::requires_sync_admission_evaluation
    /// [`write_native`]: ToolWrite::write_native
    async fn sync_admission_scope(
        &self,
        _project: &Project,
        _policy: &ResolvedPolicy,
    ) -> SyncAdmissionScope {
        SyncAdmissionScope::Every
    }

    /// Whether a mutation of `project` records the young versions cooldown admits in a native
    /// exemption list (see [`assess_native_admissions`](ToolWrite::assess_native_admissions)).
    ///
    /// The application collects the [`JudgedPin`]s only for an adapter that answers `true`, so a
    /// tool without such a list never pays for them.
    fn accepts_native_admissions(&self, _project: &Project) -> bool {
        false
    }

    /// Assesses which young versions of a settled graph need an exact native exemption, without
    /// writing anything.
    ///
    /// The tool's native gate keeps applying its own window after cooldown accepts a graph, so a
    /// lock holding a version that only a shorter cooldown rule admits stays installable only
    /// with an exact exemption for that version.
    /// A version is young when it was published within the window the bare tool applies.
    /// The adapter ages each admitted version from the gate's publish time and grants none whose
    /// time it cannot attribute to the registry the lock resolved it from, while a version the
    /// tool itself refused at the start ([`NativeAdmissionQuery::refused_at_start`]) needs only
    /// to be locked still.
    /// It reads the lock and its native settings from [`NativeAdmissionQuery::snapshot`] alone,
    /// and returns the complete edit those grants make, which the application writes unchanged.
    /// Whether the tool then accepts the lock is the tool's own verdict
    /// ([`native_gate_refusal`](ToolWrite::native_gate_refusal)), never predicted here.
    /// The default grants and edits nothing.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] when the native configuration or the lock cannot be read, the
    /// native window cannot be determined, or the native list cannot record an exact version.
    async fn assess_native_admissions(
        &self,
        _query: NativeAdmissionQuery<'_>,
    ) -> Result<NativeAssessment> {
        Ok(NativeAssessment::default())
    }

    /// Runs the tool's own lock verification under the persisted native settings, with no trial
    /// override, and returns its refusal of versions too young for its native window.
    ///
    /// The verification runs in the project itself, which holds the settled graph, starting from
    /// `expected`, the state cooldown expects there.
    /// It runs through [`ProjectMutationState::run_native`], naming only the files the tool may
    /// write, such as the lock a frozen verification rewrites, so `expected` takes their bytes
    /// only when the run counts as having written them, and a change it cannot explain is a
    /// [`CoreError::LockConflict`].
    /// A run counts as having written them when it succeeds, and also when it refuses, for a tool
    /// whose refusal cannot show whether it wrote first.
    /// The application asks it of every trial that would commit, once the trial's own exemptions
    /// are written, and treats a refusal as that trial's policy verdict.
    /// Nothing runs when the gate is known to have nothing to refuse, such as when the tool
    /// applies no window or every locked version is older than it by
    /// [`NativeGateQuery::published`], and nothing the tool loads can set a window of its own.
    /// The default runs nothing and refuses nothing.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] when the verification fails for any other reason, such as a stale
    /// lock, a registry or configuration failure, or an interruption.
    async fn native_gate_refusal(
        &self,
        _query: NativeGateQuery<'_>,
        _expected: &mut ProjectMutationState,
    ) -> Result<Option<NativeGateRefusal>> {
        Ok(None)
    }

    /// Like [`native_gate_refusal`](ToolWrite::native_gate_refusal), for the lock the run starts
    /// from, and naming every version the gate refuses there, where the tool's report names only
    /// some of them, as pnpm's lists at most 20.
    ///
    /// The application asks it once per run, before any trial, and afterwards puts back every
    /// file whose bytes `expected` took from a verification.
    /// The default asks [`native_gate_refusal`](ToolWrite::native_gate_refusal), for a tool whose
    /// report names every version it refuses.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] when the verification fails for another reason, or when the
    /// refused versions cannot all be named.
    async fn native_gate_baseline(
        &self,
        query: NativeGateQuery<'_>,
        expected: &mut ProjectMutationState,
    ) -> Result<Option<NativeGateRefusal>> {
        self.native_gate_refusal(query, expected).await
    }

    /// Writes the resolved policy down into native config (the `sync` operation; opt-in, post-MVP).
    ///
    /// The default implementation returns [`SyncReport::Unsupported`]; adapters that can sync
    /// override it to write the [`ResolvedPolicy`] into their native cooldown config.
    ///
    /// When `dry_run` is set the adapter must compute and report what it *would* do
    /// ([`SyncReport::Written`] vs [`SyncReport::Unchanged`]) without touching any file.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the native config cannot be written.
    async fn write_native(
        &self,
        _project: &Project,
        _policy: &ResolvedPolicy,
        _dry_run: bool,
    ) -> Result<SyncReport> {
        Ok(SyncReport::Unsupported)
    }

    /// Where this adapter's native cooldown config lives, which decides how `sync` drives it.
    ///
    /// The default [`SyncScope::None`] is correct for tools without any native cooldown concept
    /// (Go): `sync` writes nothing for them. Adapters whose native config is per-project
    /// override to [`SyncScope::Project`] (and implement [`write_native`](ToolWrite::write_native));
    /// adapters whose native config is a single repo-level file override to [`SyncScope::Repo`] (and
    /// implement [`write_repo_native`](ToolWrite::write_repo_native)).
    fn sync_scope(&self) -> SyncScope {
        SyncScope::None
    }

    /// Whether the native config `sync` writes carries [`ResolvedPolicy::package_windows`], the
    /// window of each package a literal package selector names, as uv's `exclude-newer-package`
    /// does.
    ///
    /// `sync` reports every package window of a tool that answers `false` as policy its native
    /// config does not represent (see [`omitted_native_fields`](crate::omitted_native_fields)).
    /// The default is `false`.
    fn native_package_windows(&self) -> bool {
        false
    }

    /// The publish age that the tool itself requires of every release in `project`, with no
    /// exception for a single one.
    ///
    /// The application warns of each security fix a run lands before that age, since a later plain
    /// run of the tool can take it back.
    /// The default, `None`, is for a tool that requires no such age.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] when the tool's configuration cannot be read.
    fn age_without_exceptions(&self, _project: &Project) -> Result<Option<SignedDuration>> {
        Ok(None)
    }

    /// The policy registry every dependency this adapter age-evaluates carries, such as
    /// `crates.io` for Cargo.
    ///
    /// The windows `sync` writes into the native config, and the resolver cutoffs cooldown passes
    /// to the tool's own commands, are resolved for this registry, so a `[registry."…"]` rule
    /// reaches them exactly as it reaches cooldown's own gate.
    /// A rule for any other registry gates none of the adapter's packages, so `sync` does not
    /// report it.
    ///
    /// The default `None` declares no single registry: those windows resolve with no registry,
    /// and `sync` reports every registry rule field as policy the native config does not carry
    /// (see [`omitted_native_fields`](crate::omitted_native_fields)).
    fn policy_registry(&self) -> Option<&'static str> {
        None
    }

    /// Whether a package name of the adapter's registry can hold a character.
    ///
    /// A package rule whose pattern starts with any other character before its first glob syntax
    /// names no package of the adapter, so `sync` does not report it (see [`omitted_native_fields`](crate::omitted_native_fields)).
    /// The default admits every character.
    fn package_name_char(&self) -> fn(char) -> bool {
        |_| true
    }

    /// Writes the resolved repo-wide policy into a single repo-level native config file (the `sync`
    /// operation for [`SyncScope::Repo`] adapters, e.g. uv's root `uv.toml`).
    ///
    /// Called **once per repo**, not per project.
    /// The application holds access to every project that consumes the shared file for the duration
    /// of the call.
    /// The default returns [`SyncReport::Unsupported`]; only [`SyncScope::Repo`] adapters override
    /// it.
    /// As with
    /// [`write_native`](ToolWrite::write_native), `dry_run` must report what it *would* do without
    /// touching any file.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the repo-level native config cannot be written.
    async fn write_repo_native(
        &self,
        _repo_root: &Utf8Path,
        _policy: &ResolvedPolicy,
        _dry_run: bool,
    ) -> Result<SyncReport> {
        Ok(SyncReport::Unsupported)
    }

    /// The native policy that governs the repo root itself, which a [`SyncScope::Repo`] adapter's
    /// repo-wide window resolves against.
    ///
    /// It ranks where a project's [`native_policy`](ToolRead::native_policy) does, below the
    /// cooldown config cascade.
    /// It matters when the repo-level file [`write_repo_native`](ToolWrite::write_repo_native)
    /// writes is also a native input: without it, a policy that only sets the built-in default
    /// would overwrite the stricter native value it was resolved over.
    /// The default returns `None`, for adapters whose repo-level file is not read back as policy.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the native config cannot be read or is invalid.
    async fn repo_native_policy(&self, _repo_root: &Utf8Path) -> Result<Option<NativePolicyLayer>> {
        Ok(None)
    }

    /// The files this adapter's resolver preview reads from a heuristic throwaway project copy.
    ///
    /// Only adapters whose [`Self::preview_execution`] is in place use this generic path.
    /// It excludes bulk source and data that can make monorepo copies prohibitively expensive.
    /// The default [`ResolveInputs::DEFAULT`] is the union of dependency metadata across supported
    /// managers, with no source files.
    /// Adapters may add source extensions needed by their preview resolver.
    /// Any other adapter's [`IsolatedMutationStrategy`] stages its own authoritative read set and
    /// topology.
    fn resolve_inputs(&self) -> ResolveInputs {
        ResolveInputs::DEFAULT
    }
}

/// Files copied into a generic resolver preview without cloning the whole project tree.
///
/// Inputs are matched by exact basename, explicit project-relative path prefix, or opted-in source
/// extension.
#[derive(Debug, Clone, Copy)]
pub struct ResolveInputs {
    /// Exact file basenames to copy wherever they appear in the tree.
    pub filenames: &'static [&'static str],
    /// Project-relative path prefixes to copy, for config files whose basename is too generic or
    /// whose resolver support files live below an otherwise-pruned dot directory.
    pub path_prefixes: &'static [&'static str],
    /// File extensions (without the leading dot) to copy as source.
    /// Go (`go`) and adapters with executable manifests validate resolver input against source, so
    /// their generic preview must include it; declaration-only resolvers leave this empty.
    pub source_extensions: &'static [&'static str],
}

impl ResolveInputs {
    /// Every manifest, lockfile, and workspace/registry-config basename across all supported managers.
    /// Copying the union is safe — a basename a given tool never produces simply never matches — and
    /// keeps [`ProjectCopy`](crate) tool-agnostic while still excluding all source and data.
    pub const FILENAMES: &'static [&'static str] = &[
        // npm family
        "package.json",
        "package-lock.json",
        "npm-shrinkwrap.json",
        "pnpm-lock.yaml",
        "pnpm-workspace.yaml",
        ".npmrc",
        ".pnpmfile.cjs",
        ".pnpmfile.mjs",
        "yarn.lock",
        ".yarnrc",
        ".yarnrc.yml",
        "bun.lock",
        "bun.lockb",
        // deno
        "deno.json",
        "deno.jsonc",
        "deno.lock",
        // python / uv
        "pyproject.toml",
        "uv.lock",
        "uv.toml",
        ".python-version",
        "requirements.txt",
        "requirements.in",
        "setup.py",
        "setup.cfg",
        "Pipfile",
        "Pipfile.lock",
        "poetry.lock",
        // cargo
        "Cargo.toml",
        "Cargo.lock",
        // go
        "go.mod",
        "go.sum",
        "go.work",
        "go.work.sum",
        // ruby
        "Gemfile",
        "Gemfile.lock",
        // elixir / hex, and the Rebar config and lock of a Rebar dependency Mix resolves
        "mix.exs",
        "mix.lock",
        "rebar.config",
        "rebar.config.script",
        "rebar.lock",
        // maven
        "pom.xml",
        // swift
        "Package.swift",
        "Package.resolved",
        // conda
        "environment.yml",
        "environment.yaml",
        // pixi
        "pixi.toml",
        "pixi.lock",
    ];

    /// Resolver config paths that live below otherwise-pruned dot directories or have generic names.
    pub const PATH_PREFIXES: &'static [&'static str] = &[
        ".cargo/config",
        ".cargo/config.toml",
        ".swiftpm/configuration/mirrors.json",
        ".swiftpm/configuration/registries.json",
        ".yarn/releases",
        ".yarn/plugins",
        ".pixi/config.toml",
    ];

    /// The declaration-only default: every known manifest/lock/config basename, no source files.
    pub const DEFAULT: ResolveInputs = ResolveInputs {
        filenames: Self::FILENAMES,
        path_prefixes: Self::PATH_PREFIXES,
        source_extensions: &[],
    };
}

/// Where a tool's native cooldown config lives, which decides how `sync` drives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncScope {
    /// No native cooldown config at all (e.g. Go); `sync` writes nothing.
    None,
    /// Native config lives in each project's own manifest; `sync` writes it per project via
    /// [`ToolWrite::write_native`].
    Project,
    /// A single repo-level native file (e.g. uv's root `uv.toml`, Cargo's root
    /// `.cargo/config.toml`); `sync` writes it exactly once per repo via
    /// [`ToolWrite::write_repo_native`].
    Repo,
}

/// Convenience bound for concrete adapters that implement all three ports.
///
/// Application registration is still explicit: a concrete adapter may be registered as read/fetch
/// only, or as a mutator too, so implementing [`ToolWrite`] does not accidentally make a new adapter
/// writable at runtime.
pub trait Tool: ToolRead + ReleaseFetcher + ToolWrite {}

impl<T> Tool for T where T: ToolRead + ReleaseFetcher + ToolWrite {}

/// Native cooldown config, in the adapter's own structural terms.
///
/// Produced by [`ToolRead::native_policy`] and consumed by [`normalize_native`], which converts
/// it into a unified [`PolicyLayer`] at [`Origin::Native`].
#[derive(Debug, Clone)]
pub struct NativePolicyLayer {
    /// The native rules, each pairing a [`Selector`] with a still-[`RawWindow`].
    pub rules: Vec<NativeRule>,
}

/// One native rule: a selector and a raw (un-normalised) window.
#[derive(Debug, Clone)]
pub struct NativeRule {
    /// What this rule matches (a package, a group, or everything).
    pub selector: Selector,
    /// The cooldown window, kept raw so the core normalises it exactly once.
    pub window: RawWindow,
}

/// A native window before normalisation — kept raw so the core converts absolute-vs-rolling once.
#[derive(Debug, Clone)]
pub enum RawWindow {
    /// e.g. uv `exclude-newer = "2026-06-01"`.
    AbsoluteDate(Timestamp),
    /// e.g. pnpm `minimumReleaseAge` minutes, uv `exclude-newer = "14 days"`.
    RelativeDuration(SignedDuration),
    /// e.g. uv `exclude-newer-package = false` — a per-package exemption.
    OptOut,
}

/// Converts a [`NativePolicyLayer`] into a normal [`PolicyLayer`] at [`Origin::Native`].
///
/// This is where the absolute-vs-rolling decision is made — exactly once, per rule, by selector —
/// so that the rest of the core sees only normalised [`WindowSpec`]s. A [`RawWindow::OptOut`]
/// becomes an allowing rule rather than a window. Performing this conversion here keeps every
/// [`Tool`] adapter free of window-normalisation logic.
#[must_use]
pub fn normalize_native(native: NativePolicyLayer) -> PolicyLayer {
    let mut layer = PolicyLayer::new(Origin::Native);
    for nr in native.rules {
        let mut rule = Rule::new(nr.selector);
        match nr.window {
            RawWindow::RelativeDuration(d) => rule.window.default = Some(WindowSpec::MinAge(d)),
            RawWindow::AbsoluteDate(t) => rule.window.default = Some(WindowSpec::Freeze(t)),
            RawWindow::OptOut => rule.allow = true,
        }
        layer.rules.push(rule);
    }
    layer
}

/// The finer-grained registry port each [`Tool`] adapter is built from.
///
/// Where [`Tool`] speaks in terms of projects and classified releases, a `PackageRegistry`
/// answers raw questions about a single package: what versions exist and when each was published.
/// It is constructor-injected into adapters, which makes it reusable across adapters and easy to
/// fake in unit tests. Implementations must be `Send + Sync`.
#[async_trait]
pub trait PackageRegistry: Send + Sync {
    /// Returns all known releases for `package`, each carrying per-artifact upload times.
    ///
    /// The returned [`RawRelease`]s are unclassified — ordering and `kind_from_current` are the
    /// adapter's job once it has the project's current pin.
    ///
    /// `locked` is that pin, the anchor every candidate is compared with.
    /// A cached listing that lacks it was fetched before it was published, so the registry is asked
    /// again rather than the listing trusted.
    ///
    /// A package the registry does not know is [`CoreError::NotFound`] where the lock says that it
    /// comes from there.
    /// Where the lock cannot tell, the package has no releases, as its pin has no publish time: it
    /// can come from a registry cooldown does not read.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the registry is unreachable or its response
    /// cannot be parsed.
    async fn releases(&self, package: &PackageId, locked: &Version) -> Result<Vec<RawRelease>>;

    /// Returns the publish instant of the locked pin, or `None` if it is unknown.
    ///
    /// For artifact-granular tools this is the NEWEST upload time among the given `artifacts`,
    /// but `None` if ANY of them has an unknown time — a conservative choice that the core maps to
    /// `UnknownAge`. For version-granular tools it is the version-level publish instant and
    /// `artifacts` is ignored.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if the registry lookup fails.
    async fn published_at(
        &self,
        pkg: &PackageId,
        version: &Version,
        artifacts: &[ArtifactId],
    ) -> Result<Option<Timestamp>>;
}

/// A release as the [`PackageRegistry`] reports it, before classification.
#[derive(Debug, Clone)]
pub struct RawRelease {
    /// The version this release publishes.
    pub version: Version,
    /// The version-level publish instant, or `None` if the registry does not report one.
    pub published_at: Option<Timestamp>,
    /// Whether the registry has yanked/retracted this release.
    pub yanked: bool,
    /// The per-artifact breakdown: empty for version-granular tools; populated (`PyPI`) for
    /// artifact-granular ones.
    pub artifacts: Vec<RawArtifact>,
}

/// One artifact within a release (a uv wheel/sdist), with its own upload time (or `None`).
#[derive(Debug, Clone)]
pub struct RawArtifact {
    /// Identifies this artifact within its release.
    pub id: ArtifactId,
    /// This artifact's own upload instant, or `None` if the registry does not report one.
    pub published_at: Option<Timestamp>,
    /// The environment markers gating this artifact (e.g. platform/Python-version constraints),
    /// used to select the artifacts relevant to a target environment.
    pub markers: Vec<String>,
}

/// An exact locked version admitted by policy despite being younger than the native default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedVersion {
    /// Registry package name, including its scope when present.
    pub name: String,
    /// Exact locked registry version; never a range or package-wide exemption.
    pub version: Version,
    /// How long before the evaluation instant the version was published, by the publish time the
    /// verdict read, which an adapter ages against the window its native gate applies.
    pub age: SignedDuration,
}

/// Which locked versions' admission verdicts can change what `sync` writes into a project's
/// native exemption list ([`ToolWrite::sync_admission_scope`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SyncAdmissionScope {
    /// Every locked version's verdict may matter, so every one is evaluated.
    #[default]
    Every,
    /// Only the verdicts on versions cooldown may admit while younger than `floor`, and on every
    /// version of the `packages` named, matter.
    ///
    /// A version outside both is left unevaluated: whatever its verdict, `sync` writes and warns
    /// the same.
    Bounded {
        /// The window the native gate ages admitted versions against.
        floor: SignedDuration,
        /// The packages whose every locked version needs its verdict, such as the ones an
        /// existing exact native entry names.
        packages: std::collections::BTreeSet<String>,
    },
}

/// One locked registry version with the cooldown gate's verdict on it, the evidence a native
/// exemption list is derived from (see [`ToolWrite::assess_native_admissions`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JudgedPin {
    /// Registry package name, including its scope when present.
    pub name: String,
    /// Exact locked registry version.
    pub version: Version,
    /// The publish time the verdict read, or `None` when the registry reported none.
    pub published_at: Option<Timestamp>,
    /// Whether cooldown admits this exact version, as `sync` decides it: its verdict passes or
    /// is exempt, or a baseline entry acknowledges it, its publish time is known, and it is a
    /// registry release rather than a pseudo-version.
    pub admitted: bool,
}

/// An exact version of a package, as a lock holds it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LockedVersion {
    /// Registry package name, including its scope when present.
    pub name: String,
    /// Exact registry version.
    pub version: Version,
}

/// The settled graph handed to [`ToolWrite::assess_native_admissions`].
#[derive(Debug, Clone, Copy)]
pub struct NativeAdmissionQuery<'a> {
    /// The project whose native configuration is assessed.
    pub project: &'a Project,
    /// Every locked registry version of the project's graph, as the gate judged it.
    pub pins: &'a [JudgedPin],
    /// The versions the tool's own verification refused in the lock the run started from, empty
    /// when that verdict could not be read in full.
    ///
    /// The tool judged each against the window and the registry it actually applies, so one the
    /// lock still holds at that version earns an exact exemption on that verdict alone, which
    /// only keeps a pin the project already had, while cooldown's broader idea of a tolerated
    /// violation earns none.
    pub refused_at_start: &'a std::collections::HashSet<LockedVersion>,
    /// The evaluation instant the verdicts were reached at, which ages the publish times.
    pub evaluated_at: Timestamp,
    /// The state the mutation journal expects of its write set: the lock the gate judged and the
    /// native settings beside it, the one snapshot the assessment reads them from.
    pub snapshot: &'a ProjectMutationState,
}

/// What a settled graph needs from a native exemption list, as
/// [`ToolWrite::assess_native_admissions`] reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeAssessment {
    /// The locked versions to exempt exactly: each young one cooldown admits whose publish time
    /// came from the registry the lock resolved it from, and each one the tool refused in the
    /// lock the run started from ([`NativeAdmissionQuery::refused_at_start`]).
    pub grants: Vec<LockedVersion>,
    /// The native settings file with the grants written, or `None` when it already reads that
    /// way.
    pub edit: Option<NativeEdit>,
}

/// The complete new contents of one native settings file in the mutation's write set.
///
/// The application writes it through [`ProjectMutationState::write_owned`], so a rollback of the
/// journal takes the edit back without claiming a change someone else made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeEdit {
    /// The file, relative to the project root.
    pub path: Utf8PathBuf,
    /// The file's new bytes.
    pub contents: Vec<u8>,
}

/// The settled project handed to [`ToolWrite::native_gate_refusal`].
#[derive(Debug, Clone, Copy)]
pub struct NativeGateQuery<'a> {
    /// The project whose settled lock the tool verifies.
    pub project: &'a Project,
    /// The publish time of every locked registry version the gate judged, from any of its
    /// passes, since a version's publish time never changes.
    pub published: &'a std::collections::HashMap<LockedVersion, Timestamp>,
    /// The evaluation instant the gate judged at, which ages the publish times.
    pub evaluated_at: Timestamp,
}

/// The native gate's own refusal of a settled lock, as
/// [`ToolWrite::native_gate_refusal`] reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeGateRefusal {
    /// The versions the gate named as too young.
    pub versions: Vec<LockedVersion>,
    /// The tool's own explanation, unredacted.
    pub detail: String,
}

/// The resolved policy handed to [`ToolWrite::write_native`] for `sync`.
///
/// A repo-level sync ([`ToolWrite::write_repo_native`]) carries no package-wide exemptions:
/// discovery can exclude projects that still read the repo-level file, so cooldown cannot prove
/// an exemption against every stack that file governs.
#[derive(Debug, Clone)]
pub struct ResolvedPolicy {
    /// The default cooldown window to write into native config, if any.
    pub default_window: Option<WindowSpec>,
    /// Package selector globs (cooldown.toml `latest`/`allow`) proven to exempt every release of
    /// every package they match (see [`native_exemptions`](crate::native_exemptions)), to bake
    /// into a native per-package exemption list (pnpm's `minimumReleaseAgeExclude`).
    /// Empty for tools without such a native knob, which simply ignore it.
    /// An adapter writes only the selectors its native list reads exactly as cooldown does and
    /// reports each other one as a warning on its [`SyncReport`].
    pub exempt_packages: Vec<String>,
    /// The `latest`/`allow` package selectors withheld from
    /// [`exempt_packages`](Self::exempt_packages) because cooldown could not prove that it exempts
    /// every release they match.
    ///
    /// An adapter with a native exemption list reports each one as a warning on its
    /// [`SyncReport`]; the young locked versions cooldown admits reach the native list through
    /// [`admitted_versions`](Self::admitted_versions) instead.
    pub withheld_exemptions: Vec<String>,
    /// The effective window of every package a literal `package` selector names (see
    /// [`package_windows`](crate::package_windows)), to bake into a native per-package cutoff
    /// table (uv's `exclude-newer-package`).
    /// Tools without such a knob simply ignore it, and answer `false` to
    /// [`ToolWrite::native_package_windows`], so `sync` reports these windows for them.
    pub package_windows: std::collections::BTreeMap<String, crate::WindowSpec>,
    /// Exact locked versions admitted by read-side evaluation while still younger than the
    /// native default window.
    /// Successful evaluation supplies `Some`, including an empty list to prune expired admissions.
    /// `None` preserves every existing exact entry verbatim when evaluation fails.
    /// Under a bounded [`SyncAdmissionScope`] the list holds only the versions inside it.
    pub admitted_versions: Option<Vec<AdmittedVersion>>,
    /// The floor of the bounded [`SyncAdmissionScope`] that
    /// [`admitted_versions`](Self::admitted_versions) was evaluated under, or `None` after a full
    /// evaluation.
    ///
    /// The list lacks every verdict on a version as old as the floor or older, so an adapter whose
    /// native gate turns out stricter than the floor when it writes cannot judge the exact
    /// admissions, as when the evaluation failed.
    pub admission_bound: Option<SignedDuration>,
}

/// The outcome of a `sync`/[`ToolWrite::write_native`] (post-MVP).
#[derive(Debug, Clone)]
pub enum SyncReport {
    /// The adapter cannot sync; nothing was written. This is the default `write_native` result.
    Unsupported,
    /// The resolved policy was written to native config at `path`.
    Written {
        /// Path of the native config file that was written.
        path: camino::Utf8PathBuf,
        /// Non-fatal diagnostics about policy the native config cannot carry, such as a selector
        /// the native exemption list would read differently.
        /// The caller attributes them to the tool and project.
        warnings: Vec<crate::Diagnostic>,
    },
    /// The native config at `path` already matched the policy; nothing was rewritten.
    Unchanged {
        /// Path of the native config file that was already in sync.
        path: camino::Utf8PathBuf,
        /// Non-fatal diagnostics, as for [`SyncReport::Written`].
        warnings: Vec<crate::Diagnostic>,
    },
    /// Writing was deferred to an external `tool` rather than performed in-process.
    Deferred {
        /// Name of the external tool the write was deferred to.
        tool: String,
    },
}

/// Asserts, in debug builds, that an adapter's [`releases`](ReleaseFetcher::releases) output is sorted
/// ascending by release order.
///
/// The core relies on this ordering invariant, so adapters should call this on the slice they are
/// about to return. The check is a [`debug_assert!`] and compiles to nothing in release builds.
///
/// # Panics
///
/// Panics in debug builds if `releases` is not sorted ascending by [`Release::order`].
pub fn debug_assert_sorted(releases: &[Release]) {
    // Compare adjacent pairs via zipped iterators rather than `windows(2)` + indexing, so there is
    // no slice indexing that could panic and trip `clippy::indexing_slicing`.
    debug_assert!(
        releases
            .iter()
            .zip(releases.iter().skip(1))
            .all(|(prev, next)| prev.order <= next.order),
        "adapter must return releases sorted ascending by ReleaseOrder"
    );
}

/// Re-export so adapters can refer to a project path type without importing camino directly.
pub type PathRef<'a> = &'a Utf8Path;
