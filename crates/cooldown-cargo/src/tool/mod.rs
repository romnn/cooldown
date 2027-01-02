//! The Rust/Cargo [`Tool`](cooldown_core::Tool): detection, the
//! resolved graph via `cargo metadata`, classified releases from
//! the crates.io sparse index, and `cargo`-driven apply/build.
//!
//! The cooldown window is realized entirely in [`cooldown_core`]: cargo's own crates.io publish age
//! is read as native policy and kept out of the cargo commands this adapter runs (see the
//! `publish_age` module), because a resolver cutoff applied mid-apply can refuse a version the plan
//! still needs.
//! The crates.io sparse index supplies publish times, the core computes each crate's
//! newest-within-window target, and this adapter applies those targets as concrete
//! `cargo update --precise <version>` pins.
//!
//! Apply re-resolves the **whole** graph by issuing all planned pins as one logical unit.
//! Planned targets are seeded into the lock for one unlocked resolve; failed groups are bisected,
//! and only small rejected groups or targets the seed left short need individual precise commands.
//! A precise command Cargo refuses because a locked crate outside the plan blocks the target is
//! retried with that crate released, so an in-range target lands without a manifest edit.
//! Every lock-changing step is judged against the lock it started from and rolled back when it
//! moves a declared crate outside the plan or a planned crate off its course to its target.
//! Version reporting pairs the before/after `Cargo.lock` through requirements both locks identify
//! (see the `moves` module), while edge reporting audits moves paired across stable dependent
//! identities whose endpoints coexist in both snapshots.
//! The paired moves report collateral version changes, while a planned candidate that does not
//! reach its target receives a held row.
//! Changed dependent identities and unpaired entries remain package-set changes rather than
//! attributable binding rows.
//! A converged graph re-applies to a byte-stable fixed point.

use crate::CARGO_ID;
use crate::cargocmd::{
    Cargo, ConflictParty, PackageKey, RequiredBy, ResolvedGraph, RustVersion, conflict_parties,
    memoizable_resolver_rejection, resolve_generated_roots, seed_resolver_rejection,
};
use crate::command_memo::{CommandOutcomes, MemoizedCargo, StagedTrees};
use crate::edges;
use crate::index::{CRATES_IO, CratesIoIndex};
use crate::locked_reads::{LockedReader, LockedReads};
use crate::lockfile::{
    CargoLock, EntryIndex, LockPackageId, LockedVersions, PlannedNodeMove, SlotKey,
    rewrite_planned_nodes,
};
use crate::manifest;
use crate::msrv;
use crate::native::native_policy_layer;
use crate::observed_lock::ObservedCargoLock;
use crate::publish_age::CargoEnvironment;
use crate::rejection_memo::{
    DiagnosticOrigin, MemoKey, MemoMetadataMode, MemoOperation, MemoRejection, PinRejections,
    RejectionDetail, RejectionEffect, RejectionMemo, SplitHeal, TargetReach,
};
use crate::staging::StagingLayout;
use crate::version;
use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_adapter_util::{RegistryVersionClassifier, build_registry_releases};
use cooldown_core::{
    ApplyAttempt, ApplyObserver, ApplyReport, Capabilities, Change, CoreError, DepScope,
    Dependency, Diagnostic, DiagnosticKind, EdgeNormalizationReport, EdgePolicy, EdgeRebind,
    FetchContext, FileImages, GeneratedMembers, LockComparison, LockMove, LockReporting,
    LockStatus, LockVerifyReport, MemberRef, MutationExecution, NativePolicyLayer, PackageId,
    PackageRegistry, Plan, PreparedMutation, Project, ProjectMutationFile, ProjectMutationJournal,
    ProjectMutationState, Release, ReleaseFetcher, ReleaseOrder, ReleaseQuality, ResolvedPolicy,
    Result, RewriteMode, SkipReason, Skipped, StartingLock, SyncReport, SyncScope, TargetFallback,
    ToolId, ToolRead, ToolWrite, UnjudgedPackage, UpdateKind, VerifyReport, Version,
    fs::RecoveryAuthority,
};
use cooldown_registry::SharedHttp;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

mod acceptance;
mod landing;
mod moves;
mod owned;

use crate::lockstep::{LockstepEdges, Released, Role};
use acceptance::{ResolveBaseline, Violation};
use owned::{checkpoint, owned_writer, restore_checkpoint, run_cargo};

/// The line cargo-hakari writes above the dependency tables it generates. Read for one purpose
/// only: to hint that an *undeclared* member looks like a workspace-hack. It never decides
/// anything — the marker is a convention, not a contract (forks of the tool exist), and a
/// supply-chain tool must not narrow its own scope from a heuristic.
const HAKARI_SECTION_MARKER: &str = "### BEGIN HAKARI SECTION";

/// How many stale projected crates a staleness notice names before eliding the rest.
const STALE_NODES_NAMED: usize = 6;

/// What one graph read establishes about a project's generated members
/// ([`Project::generated_members`]): the members themselves, as the manifests a lock move must
/// be followed into, and the notices the read gives rise to. Memoized per project root so the
/// notice pass, the mutation journal, and the apply need no graph read of their own.
#[derive(Debug, Default)]
struct GeneratedFacts {
    /// The declared generated members, resolved to their manifests.
    members: Vec<MemberRef>,
    /// The same members as lock identities (name, version, no source), so an edge observation
    /// can be matched to a generated member exactly rather than to any source-less namesake.
    identities: Vec<crate::lockfile::LockPackageId>,
    /// The authored members' lock identities — the roots a lock-text walk starts from, since a
    /// source-less lock block can also be an external path package.
    authored_identities: Vec<crate::lockfile::LockPackageId>,
    /// Advisory only (see [`ToolRead::manifest_notices`]).
    notices: Vec<Diagnostic>,
}

/// The Rust/Cargo implementation of the [`Tool`](cooldown_core::Tool) port.
///
/// Pairs the crates.io sparse-index client ([`CratesIoIndex`]) with a [`Cargo`]
/// CLI wrapper: the index supplies publish times and the release set, while
/// `cargo` resolves the dependency graph and applies precise version changes.
pub struct CargoTool {
    index: CratesIoIndex,
    cargo: Cargo,
    /// The [`GeneratedFacts`] per project root, established by the first graph read of that root
    /// (workspace membership cannot change within a run). A staged copy is a root of its own and
    /// establishes its own.
    generated: tokio::sync::Mutex<HashMap<Utf8PathBuf, Arc<GeneratedFacts>>>,
    /// The Rust versions the resolver of each project root heeds ([`msrv::heeded`]), established by
    /// the dependency read whose rows the releases are then classified for.
    rust_versions: parking_lot::Mutex<HashMap<Utf8PathBuf, Vec<RustVersion>>>,
    /// The `(name, from, to)` moves a precise pin refused on their own during this run.
    ///
    /// Ordinary pin batches route it to its precise pin to avoid repeated bisection.
    /// Joint widen probes bypass this memory because their manifest context differs.
    refused_alone: parking_lot::Mutex<HashSet<(String, String, String)>>,
    /// The other planned crates each refused change of the current resolve per project root was
    /// refused over: a conflict party withheld because it is planned, or a planned crate the step
    /// would have moved off its own plan.
    ///
    /// A plan without those crates may land the change, so its hold is not attested.
    refusal_constraints: parking_lot::Mutex<HashMap<RefusalKey, BTreeSet<String>>>,
    /// The exact-pin edges of every graph the run read, which decide the lockstep family a
    /// refusal releases.
    lockstep: LockstepEdges,
    /// The split completions of the current resolve per project root that did not land.
    ///
    /// A completion's outcome is a function of the project files it starts from, its coalition
    /// and the plan, and the plan is fixed for one resolve, so a later step meeting the same
    /// coalition in the same files skips the resolve.
    failed_completions: parking_lot::Mutex<HashSet<CompletionKey>>,
    rejection_memo: RejectionMemo,
    rejection_memo_enabled: bool,
    /// Where earlier whole-graph resolves of the run ended, to warm-start later applies from.
    landings: landing::LandingMemo,
    /// The run's staged copies, the only places Cargo outcomes are reused in.
    staged_trees: StagedTrees,
    /// The run's recent `cargo metadata --locked` reads in staged copies, reused for identical
    /// native inputs.
    locked_reads: LockedReads,
    /// The run's recent lock-resolving commands in staged copies, replayed for identical native
    /// inputs.
    command_outcomes: CommandOutcomes,
}

impl CargoTool {
    /// Reads locked graphs, reusing an earlier read of the same native inputs in this run.
    fn locked_reader(&self) -> LockedReader<'_> {
        LockedReader {
            cargo: &self.cargo,
            memo: &self.rejection_memo,
            trees: &self.staged_trees,
            reads: &self.locked_reads,
            lockstep: &self.lockstep,
        }
    }

    /// Runs the lock-resolving commands of the mutation `journal` guards, replaying an earlier
    /// outcome of the same native inputs in this run.
    fn commands<'a>(&'a self, journal: &'a ProjectMutationJournal) -> MemoizedCargo<'a> {
        MemoizedCargo {
            cargo: &self.cargo,
            memo: &self.rejection_memo,
            outcomes: &self.command_outcomes,
            trees: &self.staged_trees,
            reads: &self.locked_reads,
            lockstep: &self.lockstep,
            enabled: self.rejection_memo_enabled,
            journal,
        }
    }

    /// Resolves `project`'s whole graph, writing the lock it settles on as a Cargo command of the
    /// apply that carries `owned`.
    async fn metadata_with_observer(
        &self,
        project: &Project,
        observer: Option<&dyn ApplyObserver>,
        journal: &ProjectMutationJournal,
        owned: &mut ProjectMutationState,
    ) -> Result<Result<ResolvedGraph>> {
        if let Some(observer) = observer {
            observer.resolver_started(None);
        }
        run_cargo(owned, self.commands(journal).metadata(project)).await
    }

    /// Creates an tool from an existing crates.io [`CratesIoIndex`] client.
    ///
    /// The [`Cargo`] CLI wrapper is constructed with its defaults (honoring the
    /// `COOLDOWN_CARGO` environment override).
    #[must_use]
    pub fn new(index: CratesIoIndex) -> Self {
        CargoTool {
            index,
            cargo: Cargo::new(),
            generated: tokio::sync::Mutex::new(HashMap::new()),
            rust_versions: parking_lot::Mutex::new(HashMap::new()),
            refused_alone: parking_lot::Mutex::new(HashSet::new()),
            refusal_constraints: parking_lot::Mutex::new(HashMap::new()),
            lockstep: LockstepEdges::default(),
            failed_completions: parking_lot::Mutex::new(HashSet::new()),
            rejection_memo: RejectionMemo::default(),
            rejection_memo_enabled: true,
            landings: landing::LandingMemo::default(),
            staged_trees: StagedTrees::default(),
            locked_reads: LockedReads::default(),
            command_outcomes: CommandOutcomes::default(),
        }
    }

    /// Enables or disables reuse of resolver rejections and Cargo command outcomes with identical
    /// resolution inputs.
    #[must_use]
    pub fn with_rejection_memo(mut self, enabled: bool) -> Self {
        self.rejection_memo_enabled = enabled;
        self
    }

    /// Registers `staged` as a staged copy of `original` whose topology lives in `tree`, a
    /// directory only cooldown writes.
    ///
    /// The copy is registered even with the memo disabled, since a command a signal killed there
    /// may run once more whether or not outcomes are reused.
    pub(crate) fn register_memo_origin(
        &self,
        staged: &Project,
        original: &Project,
        tree: &Utf8Path,
    ) {
        self.staged_trees
            .register(&staged.root, tree, self.rejection_memo_enabled);
        if !self.rejection_memo_enabled {
            return;
        }
        if let Err(err) = self
            .rejection_memo
            .register_origin(&staged.root, &original.root)
        {
            tracing::debug!(%err, "cargo rejection memo origin unavailable; bypassing memo");
        }
    }

    /// The generated-member facts for `project`: the memoized ones, else established from a
    /// fresh locked graph read — which the notice pass never needs, since it follows the
    /// dependency read that memoized them, and a mutation needs at most once per staged copy.
    /// A project that names no generated member has no followers and, short of the memoized
    /// hint a dependency read may have left, no notices either, so it never spawns cargo for
    /// them: the common workspace pays nothing for the feature.
    async fn generated_facts(
        &self,
        project: &Project,
        observer: Option<&dyn ApplyObserver>,
    ) -> Result<Arc<GeneratedFacts>> {
        if let Some(facts) = self.generated.lock().await.get(&project.root) {
            return Ok(Arc::clone(facts));
        }
        if project.generated_members.names().is_empty() {
            return Ok(Arc::new(GeneratedFacts::default()));
        }
        if let Some(observer) = observer {
            observer.resolver_started(None);
        }
        let graph = self.locked_reader().graph(project).await?;
        self.remember_generated_facts(project, &graph).await
    }

    async fn pin_followers(&self, project: &Project) -> Result<Vec<MemberRef>> {
        if let Some(facts) = self.generated.lock().await.get(&project.root) {
            return Ok(facts.members.clone());
        }
        // An identical staged trial can hit the rejection memo before it has a locked graph.
        // Resolve follower names from workspace manifests rather than spawning Cargo for the key.
        match self.rejection_memo.followers(project) {
            Ok(followers) => Ok(followers),
            Err(err) => {
                tracing::debug!(%err, "cargo rejection memo follower discovery bypassed");
                Ok(self.generated_facts(project, None).await?.members.clone())
            }
        }
    }

    /// Establishes and memoizes the facts a graph read of `project` yields.
    async fn remember_generated_facts(
        &self,
        project: &Project,
        graph: &ResolvedGraph,
    ) -> Result<Arc<GeneratedFacts>> {
        let facts = Arc::new(generated_facts(project, graph));
        self.generated
            .lock()
            .await
            .insert(project.root.clone(), Arc::clone(&facts));
        Ok(facts)
    }

    /// Creates an tool backed by the shared HTTP layer, building the index for you.
    ///
    /// Convenience constructor equivalent to `CargoTool::new(CratesIoIndex::new(http))`.
    #[must_use]
    pub fn from_http(http: SharedHttp) -> Self {
        CargoTool::new(CratesIoIndex::new(http))
    }

    pub(crate) const fn cargo(&self) -> &Cargo {
        &self.cargo
    }
}

/// Derives the [`GeneratedFacts`] of `project` from one resolved `graph`.
///
/// With generated members declared, the notice is staleness: nodes only the generated members
/// reach are declared by a projection that nothing authored still needs, so the projection lags
/// the workspace and a regeneration would drop them. Without a declaration at all, the notice is
/// the hint: an authored member whose manifest carries the hakari marker looks like the shape the
/// declaration exists for, and its declarations are about to be proposed as upgrades. An explicit
/// empty declaration is the user saying every member is authored, and gets neither.
fn generated_facts(project: &Project, graph: &ResolvedGraph) -> GeneratedFacts {
    let members = graph.generated_member_refs();
    let mut notices = Vec::new();
    let stale = graph.nodes_reached_only_via_generated();
    if project.generated_members.is_declared() && !stale.is_empty() {
        let declared = members
            .iter()
            .map(|member| format!("`{}`", member.name))
            .collect::<Vec<_>>()
            .join(", ");
        let mut named = stale
            .iter()
            .take(STALE_NODES_NAMED)
            .map(|(name, version)| format!("{name} {version}"))
            .collect::<Vec<_>>()
            .join(", ");
        if let Some(elided) = stale.len().checked_sub(STALE_NODES_NAMED)
            && elided > 0
        {
            use std::fmt::Write as _;
            let _ = write!(named, " and {elided} more");
        }
        let mut notice = Diagnostic::new(
            DiagnosticKind::StaleLock,
            format!(
                "generated member {declared} declares {} crate(s) no authored member reaches ({named}); the projection is stale relative to the workspace, so regenerate it (cargo-hakari: `cargo hakari generate`) and re-lock",
                stale.len()
            ),
        );
        if let [only] = members.as_slice() {
            notice = notice.with_path(manifest::member_manifest_rel(&only.path).as_str());
        }
        notices.push(notice);
    }
    if !project.generated_members.is_declared() {
        for member in hakari_marked_members(project, graph) {
            let declarations = graph.edges.get(&member.id).map_or(0, Vec::len);
            notices.push(
                Diagnostic::new(
                    DiagnosticKind::Config,
                    format!(
                        r#"member `{}` carries a `{HAKARI_SECTION_MARKER}` marker, so its manifest looks generated by cargo-hakari, yet cooldown treats its {declarations} dependency declarations as authored and proposes upgrades for them; declare it in `[tool.cargo] generated-members = ["{}"]` so they follow the lock instead, or set `generated-members = []` to keep them authored and silence this hint"#,
                        member.name, member.name
                    ),
                )
                .with_path(manifest::member_manifest_rel(&member.path).as_str()),
            );
        }
    }
    let identity_of = |root: &String| {
        graph.packages.get(root).map(|info| {
            crate::lockfile::LockPackageId::from_metadata(
                &info.name,
                &info.version,
                info.source.as_deref(),
            )
        })
    };
    let identities = graph
        .generated_roots
        .iter()
        .filter_map(identity_of)
        .collect();
    let authored_identities = graph
        .roots
        .iter()
        .filter(|root| !graph.generated_roots.contains(*root))
        .filter_map(identity_of)
        .collect();
    GeneratedFacts {
        members,
        identities,
        authored_identities,
        notices,
    }
}

/// A workspace member whose manifest carries the hakari marker, with its graph node id.
struct MarkedMember {
    id: String,
    name: String,
    path: String,
}

/// The authored members whose manifests carry the hakari marker, sorted by name. A manifest that
/// cannot be read contributes nothing: this is a hint, and a read failure is the graph read's to
/// report.
fn hakari_marked_members(project: &Project, graph: &ResolvedGraph) -> Vec<MarkedMember> {
    let mut marked: Vec<MarkedMember> = graph
        .roots
        .iter()
        .filter(|root| !graph.generated_roots.contains(*root))
        .filter_map(|root| graph.packages.get(root).map(|info| (root, info)))
        .filter(|(_, info)| {
            std::fs::read_to_string(project.root.join(manifest::member_manifest_rel(&info.path)))
                .is_ok_and(|manifest| manifest.contains(HAKARI_SECTION_MARKER))
        })
        .map(|(root, info)| MarkedMember {
            id: root.clone(),
            name: info.name.clone(),
            path: info.path.clone(),
        })
        .collect();
    marked.sort_by(|a, b| a.name.cmp(&b.name));
    marked
}

fn classify_quality(v: &str) -> ReleaseQuality {
    if version::is_prerelease(v) {
        ReleaseQuality::Prerelease
    } else {
        ReleaseQuality::Stable
    }
}

/// Classifies raw crates.io releases into ordered, deduped [`Release`]s relative to `current`.
///
/// Unparsable versions are dropped, the rest are sorted by [`version::compare`] and deduplicated,
/// then each is stamped with a [`ReleaseOrder`] token reflecting its rank (ascending). `current` is
/// the currently pinned version, used to compute each release's [`UpdateKind`]
/// via [`version::classify_kind`].
#[must_use]
pub fn build_releases(current: &str, raw: Vec<cooldown_core::RawRelease>) -> Vec<Release> {
    build_registry_releases(
        current,
        raw,
        RegistryVersionClassifier {
            is_valid: |value| version::parse(value).is_some(),
            compare: version::compare,
            major_key: version::major_key,
            major_number: version::major_number,
            classify_kind: version::classify_kind,
            classify_quality,
        },
    )
}

fn derive_locked_release(dep: &Dependency, releases: &[Release]) -> Option<Release> {
    let candidate = releases
        .iter()
        .find(|release| release.version == dep.current)?;
    Some(Release {
        version: dep.current.clone(),
        order: ReleaseOrder(Vec::new()),
        major: version::major_key(dep.current.as_str()),
        major_number: version::major_number(dep.current.as_str()),
        kind_from_current: None,
        beyond_declared_bound: false,
        beyond_latest_tag: false,
        needs_rust: None,
        published_at: candidate.published_at,
        yanked: false,
        quality: dep.current_quality,
    })
}

#[async_trait]
impl ToolRead for CargoTool {
    fn version_command(&self) -> Option<cooldown_core::trace::ToolVersionCommand> {
        Some(cooldown_core::trace::ToolVersionCommand {
            program: self.cargo.program().to_string(),
            arguments: vec!["--version".into()],
        })
    }

    fn evidence(&self, project: &Project) -> Result<cooldown_core::trace::Evidence> {
        use cooldown_core::trace::GraphCoverage;
        let mut evidence = cooldown_adapter_util::evidence::native(
            project,
            "Cargo.lock",
            GraphCoverage::Resolved,
            &[],
            &["rust-toolchain", "rust-toolchain.toml"],
        );
        cooldown_adapter_util::evidence::ancestors(
            &mut evidence,
            &project.root,
            cooldown_core::trace::InputRole::Configuration,
            &[".cargo/config", ".cargo/config.toml"],
        );
        let candidates =
            cooldown_adapter_util::evidence::candidates(&project.root, &["Cargo.toml"])?;
        let directories: Vec<_> = candidates
            .into_iter()
            .filter_map(|path| path.parent().map(Utf8Path::to_owned))
            .collect();
        for member in crate::ownership::workspace_member_directories(&project.root, &directories) {
            evidence.inputs.push(cooldown_core::trace::EvidenceInput {
                path: member.join("Cargo.toml"),
                role: cooldown_core::trace::InputRole::Manifest,
            });
        }
        let (local, ambient) = crate::staging::cargo_config_dirs(&project.root)?;
        let config_dirs = local.union(&ambient).cloned().collect();
        for path in crate::staging::cargo_config_paths(&config_dirs)? {
            evidence.inputs.push(cooldown_core::trace::EvidenceInput {
                path,
                role: cooldown_core::trace::InputRole::Configuration,
            });
        }
        evidence.limitations.push("build scripts, external sources and Cargo config includes may read further inputs; actual native metadata and validated mutation inputs are recorded when consumed".into());
        cooldown_adapter_util::evidence::environment(
            &mut evidence,
            &[
                "CARGO_HOME",
                "CARGO_BUILD_TARGET",
                "RUSTFLAGS",
                "CARGO_ENCODED_RUSTFLAGS",
                "RUSTUP_TOOLCHAIN",
                "CARGO_UNSTABLE_LOCKFILE_PATH",
            ],
        );
        Ok(evidence)
    }

    fn id(&self) -> ToolId {
        CARGO_ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            has_pseudo: false,
            has_incompatible: false,
            has_dist_tags: false,
            can_sync: false,
            artifact_granular: false,
            advisory_ecosystem: Some("crates.io"),
            honors_generated_members: true,
        }
    }

    fn project_marker(&self) -> cooldown_core::ProjectMarker {
        crate::PROJECT_MARKER
    }

    fn nested_ownership(
        &self,
        primary: &[Utf8PathBuf],
        nested: &[Utf8PathBuf],
    ) -> Vec<cooldown_core::NestedOwnership> {
        crate::ownership::nested_ownership(primary, nested)
    }

    fn classify_update_kind(
        &self,
        _package: &PackageId,
        from: &str,
        to: &str,
    ) -> Option<UpdateKind> {
        version::classify_kind(from, to)
    }

    fn release_companions(&self, change: &Change, graph: &[Dependency]) -> Vec<PackageId> {
        crate::lockstep::release_companions(change, graph)
    }

    fn requirers_admit(&self, dep: &Dependency, version: &Version) -> bool {
        !dep.hold_edges.is_empty()
            && dep
                .hold_edges
                .iter()
                .all(|edge| version::version_in_range(&edge.requirement, version.as_str()))
    }

    fn compare_versions(
        &self,
        _package: &PackageId,
        left: &str,
        right: &str,
    ) -> Option<std::cmp::Ordering> {
        Some(version::compare(left, right))
    }

    async fn unjudged(&self, project: &Project) -> Result<Vec<UnjudgedPackage>> {
        crate::lockfile::unjudged(&std::fs::read_to_string(project.root.join("Cargo.lock"))?)
    }

    async fn dependencies(&self, project: &Project, scope: DepScope) -> Result<Vec<Dependency>> {
        crate::staging::reject_custom_lockfile(&project.root)?;
        edges::enforce::ensure_no_pending(project)?;
        let graph = self.locked_reader().graph(project).await?;
        self.remember_generated_facts(project, &graph).await?;
        let heeded = msrv::heeded(project, &graph, &CargoEnvironment::current())?;
        self.rust_versions
            .lock()
            .insert(project.root.clone(), heeded);
        let reaching = graph.reaching_members_by_node();
        let mut deps = Vec::new();
        for (id, info) in &graph.packages {
            if graph.roots.contains(id) || !info.is_crates_io() {
                continue; // skip workspace members and non-crates.io sources
            }
            let direct = graph.is_direct(id);
            if scope == DepScope::Direct && !direct {
                continue;
            }
            // The demanded minimum across this node's active non-root requirers, read from the
            // resolved graph. A re-resolve picks the newest version each requirer's range admits, so a
            // transitive node can float far above this floor; recording it lets `fix`/reconcile mature
            // a too-fresh node back down to the newest release still at or above the floor.
            let graph_floor = graph
                .graph_floor(&info.name, &info.version)
                .map(|floor| Version::new(floor.to_string()));
            // A workspace member's own exact pin is `pinned` (held, with a repin target shown); the
            // ceiling is reserved for *transitive* caps a requirer imposes that the project cannot
            // repin away, so it is only set when the node is not already pinned.
            let pinned = graph.is_exact_pinned(&info.name, &info.version);
            deps.push(Dependency {
                package: PackageId::new(CARGO_ID, info.name.clone(), Some(CRATES_IO.to_string())),
                // Non-crates.io sources are skipped above, so every dependency here is provably
                // the crate OSV's `crates.io` ecosystem describes.
                advisory_identity: Some(info.name.clone()),
                current: Version::new(info.version.clone()),
                current_quality: classify_quality(&info.version),
                direct,
                artifacts: Vec::new(),
                graph_floor,
                graph_ceiling: (!pinned && graph.is_graph_capped(&info.name, &info.version))
                    .then(|| Version::new(info.version.clone())),
                declared_bound: graph
                    .declared_bound(&info.name, &info.version)
                    .map(str::to_string),
                // Direct deps are attributed to their declarers; a transitive dep is attributed to
                // the members that reach it through the graph (rendered as "via …").
                members: if direct {
                    graph.direct_members(id)
                } else {
                    reaching.get(id.as_str()).cloned().unwrap_or_default()
                },
                pinned,
                hold_edges: graph.node_hold_edges(&info.name, &info.version).to_vec(),
            });
        }
        Ok(deps)
    }

    async fn manifest_notices(&self, project: &Project) -> Result<Vec<Diagnostic>> {
        Ok(self.generated_facts(project, None).await?.notices.clone())
    }

    async fn native_policy(&self, project: &Project) -> Result<Option<NativePolicyLayer>> {
        native_policy_layer(
            &project.root,
            &project.manifest,
            &CargoEnvironment::current(),
        )
    }

    async fn verify_lock_current(&self, project: &Project) -> Result<LockVerifyReport> {
        crate::staging::reject_custom_lockfile(&project.root)?;
        edges::enforce::ensure_no_pending(project)?;
        match self.locked_reader().graph(project).await {
            Ok(_) => Ok(LockVerifyReport {
                status: LockStatus::Current,
                detail: "Cargo.lock is current".to_string(),
            }),
            // The probe reports what cargo refused, verbatim: the detail already names the project
            // — a repository can hold several Cargo locks (a parked nested workspace, standalone
            // fuzz targets) and `check` prints the detail without the path — and already carries
            // the remedy for the refusal cargo actually raised, so deriving a second one here
            // could only disagree with it.
            Err(CoreError::StaleLock(detail)) => Ok(LockVerifyReport {
                status: LockStatus::Stale,
                detail,
            }),
            Err(e) => Err(e),
        }
    }

    fn locks_read_other_projects(&self) -> bool {
        true
    }

    async fn lock_at_start(&self, project: &Project) -> Result<StartingLock> {
        let Some(raw) = ObservedCargoLock::read(&self.cargo, project).await? else {
            return Ok(StartingLock {
                current: None,
                observed: Ok(None),
            });
        };
        let layout =
            Cargo::topology(&raw).and_then(|metadata| StagingLayout::new(project, metadata));
        // A bad generated-member declaration prevents a refresh, but the lock still gets a say in
        // another project's edits.
        let current = resolve_generated_roots(&raw, &project.generated_members)
            .ok()
            .map(|_| {
                layout
                    .as_ref()
                    .map(StagingLayout::lock_inputs)
                    .unwrap_or_default()
            });
        let observed = layout
            .and_then(|layout| ObservedCargoLock::capture(&self.cargo, project, layout))
            .map(Some);
        Ok(StartingLock { current, observed })
    }
}

#[async_trait]
impl ReleaseFetcher for CargoTool {
    async fn releases(
        &self,
        dep: &Dependency,
        _fetch: &FetchContext<'_>,
        _candidates: cooldown_core::CandidateScope,
    ) -> Result<Vec<Release>> {
        let mut needs_rust = HashMap::new();
        let mut raw = Vec::new();
        let listed = self
            .index
            .releases_with_rust_version(&dep.package, &dep.current)
            .await?;
        for (release, rust_version) in listed {
            if let Some(rust_version) = rust_version {
                needs_rust.insert(release.version.to_string(), rust_version);
            }
            raw.push(release);
        }
        let mut releases = build_releases(dep.current.as_str(), raw);
        for release in &mut releases {
            release.needs_rust = needs_rust.remove(release.version.as_str());
        }
        Ok(releases)
    }

    fn classify_for_project(&self, dep: &Dependency, project: &Project, releases: &mut [Release]) {
        let rust_versions = self.rust_versions.lock();
        let heeded = rust_versions
            .get(&project.root)
            .map(Vec::as_slice)
            .unwrap_or_default();
        msrv::keep_unsupported(heeded, &dep.current, releases);
        if let Some(requirement) = dep.declared_bound.as_deref() {
            // The requirement admits the locked version, so an older release it excludes lies below
            // it, and only `fix` goes there.
            for release in releases {
                let version = release.version.as_str();
                release.beyond_declared_bound = version::compare(version, dep.current.as_str())
                    .is_gt()
                    && !version::version_in_range(requirement, version);
            }
        }
    }

    async fn locked_release(&self, dep: &Dependency, _fetch: &FetchContext<'_>) -> Result<Release> {
        let time = self
            .index
            .published_at(&dep.package, &dep.current, &[])
            .await?;
        Ok(Release {
            version: dep.current.clone(),
            order: ReleaseOrder(Vec::new()),
            major: version::major_key(dep.current.as_str()),
            major_number: version::major_number(dep.current.as_str()),
            kind_from_current: None,
            beyond_declared_bound: false,
            beyond_latest_tag: false,
            needs_rust: None,
            published_at: time,
            yanked: false,
            quality: dep.current_quality,
        })
    }

    fn locked_release_from_candidates(
        &self,
        dep: &Dependency,
        releases: &[Release],
    ) -> Option<Release> {
        derive_locked_release(dep, releases)
    }

    async fn releases_admitting(
        &self,
        requirer: &PackageId,
        dependency: &PackageId,
        version: &Version,
    ) -> Result<Option<Vec<Version>>> {
        // Only the crates.io index carries per-release requirements cooldown reads.
        let on_crates_io = |package: &PackageId| package.registry.as_deref() == Some(CRATES_IO);
        if !on_crates_io(requirer) || !on_crates_io(dependency) {
            return Ok(None);
        }
        self.index
            .releases_admitting(&requirer.name, &dependency.name, version.as_str())
            .await
            .map(Some)
    }
}

/// Selects the currently resolved node that represents a planned change without changing the
/// change's immutable baseline `from` version.
///
/// The original crates.io node wins while it exists. Once another planned pin has moved it, the
/// retry may address a unique off-target crates.io node in the target slot. Multiple candidates are
/// ambiguous Cargo version lines, so the adapter leaves them untouched for the final held
/// classification instead of risking a pin against the wrong line.
fn current_selector(lock: &CargoLock, change: &Change) -> Option<String> {
    if change.package.registry.as_deref() != Some(CRATES_IO) {
        return None;
    }
    let slots = lock.crates_io_locked_slots();
    let source_key = (
        change.package.name.clone(),
        version::major_key(change.from.as_str()).0,
    );
    let target_key = (
        change.package.name.clone(),
        version::major_key(change.to.as_str()).0,
    );
    let source_versions = slots.get(&source_key);
    if source_versions.is_some_and(|versions| versions.contains(change.from.as_str())) {
        return Some(change.from.to_string());
    }

    let target_versions = slots.get(&target_key);
    if target_versions.is_some_and(|versions| versions.contains(change.to.as_str())) {
        return None;
    }
    if let Some(version) = target_versions
        .filter(|versions| versions.len() == 1)
        .and_then(|versions| versions.first())
    {
        return Some(version.clone());
    }

    if source_key != target_key {
        return source_versions
            .filter(|versions| versions.len() == 1)
            .and_then(|versions| versions.first())
            .cloned();
    }
    None
}

#[derive(Default)]
struct MemoStats {
    hits: usize,
    misses: usize,
}

impl MemoStats {
    fn include(&mut self, other: &Self) {
        self.hits += other.hits;
        self.misses += other.misses;
    }
}

#[derive(Default)]
struct PinBatchStats {
    resolves: usize,
    /// Target visits in seeded resolves, including failed attempts.
    seeded: usize,
    /// Exact target landings kept from seeded resolves.
    landed: usize,
    bisected: usize,
    per_crate: usize,
    memo: MemoStats,
    resolver_rejected: bool,
    memo_disqualified: bool,
    rejection_effects: Vec<RejectionEffect>,
    /// The splits the batch's refusals stand on (see [`MemoRejection::heals`]).
    heals: Vec<SplitHeal>,
    /// The batch's latest precise pin, while no later resolve proved the lock it wrote.
    unproven: Option<UnprovenPin>,
    /// The [`rejection_key`]s of the pins whose lock did not resolve, each with the lock it
    /// started from: a pin is tried again only once another move changed that lock.
    graph_breaking: BTreeMap<(String, String, String), String>,
}

/// A precise pin that Cargo accepted and whose written lock no later resolve has read yet.
///
/// `cargo update --precise` can write a lock its own next resolve refuses, such as one that adds
/// a registry copy beside a patched one.
struct UnprovenPin {
    change: Change,
    /// The lock the pin started from.
    before: String,
}

impl PinBatchStats {
    /// The [`current_selector`] of `change` in `lock`, unless the batch found that its pin breaks
    /// the graph from this very lock, whose text is `text`.
    fn pin_selector(&self, lock: &CargoLock, text: &str, change: &Change) -> Option<String> {
        current_selector(lock, change).filter(|_| {
            self.graph_breaking
                .get(&rejection_key(change))
                .is_none_or(|before| before != text)
        })
    }

    /// Records that a precise pin of `change` was accepted on the lock `before`, unless it left
    /// that lock as it was.
    fn accept_pin(&mut self, project: &Project, change: &Change, before: String) -> Result<()> {
        if std::fs::read_to_string(project.root.join("Cargo.lock"))? != before {
            self.unproven = Some(UnprovenPin {
                change: change.clone(),
                before,
            });
        }
        Ok(())
    }

    fn record_rejection(&mut self, resolver_rejection: bool) {
        self.resolver_rejected |= resolver_rejection;
        self.memo_disqualified |= !resolver_rejection;
    }

    fn memoizable_rejection(&self) -> bool {
        self.resolver_rejected && !self.memo_disqualified
    }

    fn record_effects(&mut self, rejection: &MemoRejection, rejections: &mut PinRejections) {
        rejection.apply(rejections);
        self.rejection_effects
            .extend(rejection.effects.iter().cloned());
        self.heals.extend(rejection.heals.iter().cloned());
    }

    /// Records Cargo's refusal `err` of a step for `change`'s held row, and whether the same
    /// native inputs reproduce it.
    fn record_refusal(&mut self, change: &Change, err: &CoreError, rejections: &mut PinRejections) {
        if let Some(detail) = pin_rejection_detail(err, change) {
            let rejection = MemoRejection {
                effects: vec![RejectionEffect {
                    key: rejection_key(change),
                    detail,
                }],
                ..MemoRejection::default()
            };
            self.record_effects(&rejection, rejections);
        }
        // Reach failure alone is not a resolver rejection eligible for memoization.
        self.record_rejection(memoizable_resolver_rejection(err));
    }
}

struct SeedGroup<'a> {
    moves: &'a [PlannedNodeMove],
    changes: &'a [&'a Change],
    /// The whole plan, which the seeded resolve's [acceptance rule](acceptance) is judged against.
    plan: &'a Plan,
    /// Whether a refusal naming a lockstep family member is retried with the family released.
    ///
    /// Only the final atomic attempt over the rejected changes retries: a bisecting worklist
    /// splits a refused group anyway, and a retry per split would multiply its resolves.
    release_lockstep: bool,
}

impl SeedGroup<'_> {
    /// The operation a refusal of this seed is remembered under, which tells a family seed from a
    /// plain one because only the former releases the lockstep family.
    fn memo_operation(&self) -> MemoOperation {
        if self.release_lockstep {
            MemoOperation::FamilySeed
        } else {
            MemoOperation::Seed
        }
    }
}

struct MemoAttempt<'a> {
    project: &'a Project,
    /// Every change of the plan, which decides whether a refusal guarded by a split still stands
    /// (see [`MemoRejection::heals`]).
    plan: &'a [Change],
    operation: MemoOperation,
    metadata_mode: MemoMetadataMode,
    changes: &'a [&'a Change],
    followers: &'a [MemberRef],
    journal: &'a ProjectMutationJournal,
}

impl MemoAttempt<'_> {
    fn validate(&self) -> Result<()> {
        self.journal.validate_project(&self.project.root)?;
        cooldown_core::interrupt::ensure_not_requested("checking cargo rejection memo")
    }

    fn key(&self, memo: &RejectionMemo) -> Result<MemoKey> {
        memo.key(
            self.project,
            self.operation,
            self.changes,
            self.followers,
            self.metadata_mode,
        )
    }
}

/// The outcome of a whole-graph resolve.
struct WholeGraphResolve {
    rejections: PinRejections,
    /// The state the resolve started and ended in, when it warm-started and landed nothing more.
    unmoved: Option<UnmovedResolve>,
}

/// A warm-started resolve that ended where it started: the key of its inputs, its starting lock,
/// and the files its landing rewrote.
struct UnmovedResolve {
    key: MemoKey,
    lock: CargoLock,
    files: Vec<(Utf8PathBuf, String)>,
}

/// What a whole-graph resolve started from: the key of its inputs and the write set's contents.
struct LandingStart {
    key: MemoKey,
    lock: CargoLock,
    files: Vec<(Utf8PathBuf, Option<Vec<u8>>)>,
}

struct SeededResolve {
    before: CargoLock,
    after: CargoLock,
    snapshot: ProjectMutationJournal,
}

/// How one seeded resolve ended; anything but a landing left the lock as the seed found it.
enum SeedOutcome {
    Landed(SeededResolve),
    /// The resolve broke the [acceptance rule](acceptance) and was restored.
    Violated(Violation),
    /// Cargo refused the seed, or it was not attempted.
    Refused,
}

impl SeedOutcome {
    fn into_landed(self) -> Option<SeededResolve> {
        match self {
            SeedOutcome::Landed(seeded) => Some(seeded),
            SeedOutcome::Violated(_) | SeedOutcome::Refused => None,
        }
    }
}

impl Violation {
    /// The planned moves that would heal this violation, when it is a split of a declared crate.
    fn heal(&self) -> Option<SplitHeal> {
        match self {
            Violation::DirectSplit {
                name, retainers, ..
            } => Some(SplitHeal {
                name: name.clone(),
                retainers: retainers.clone(),
            }),
            Violation::DeclaredMoved { .. }
            | Violation::PlannedDrifted { .. }
            | Violation::TargetDisplaced { .. } => None,
        }
    }

    /// The names of the planned crates a violation points at, whose own moves broke the rule.
    ///
    /// A displaced target names no culprit: some other move of the step pushed it off.
    fn culprits(&self) -> BTreeSet<&str> {
        match self {
            Violation::DeclaredMoved { name, .. } | Violation::PlannedDrifted { name, .. } => {
                BTreeSet::from([name.as_str()])
            }
            Violation::DirectSplit { name, movers, .. } => movers
                .iter()
                .map(String::as_str)
                .chain(std::iter::once(name.as_str()))
                .collect(),
            Violation::TargetDisplaced { .. } => BTreeSet::new(),
        }
    }

    /// Whether the step bound `change`'s own declaration above its target on the target's line,
    /// so it judged a move the plan never asked for.
    ///
    /// A per-change widen resolves the widened requirement to the newest release it admits, which
    /// can lie past the target when Cargo refused to pin the target itself.
    fn overshoots(&self, change: &Change) -> bool {
        match self {
            Violation::DeclaredMoved {
                name,
                from,
                to: Some(to),
            } => {
                *name == change.package.name
                    && from == change.from.as_str()
                    && version::major_key(to) == version::major_key(change.to.as_str())
                    && version::compare(to, change.to.as_str()).is_gt()
            }
            _ => false,
        }
    }

    /// The other planned crate whose own plan the violation enforced against `change`'s step.
    fn planned_constraint(&self, change: &Change) -> Option<&str> {
        match self {
            Violation::PlannedDrifted { name, .. } | Violation::TargetDisplaced { name, .. }
                if *name != change.package.name =>
            {
                Some(name)
            }
            _ => None,
        }
    }

    /// The `changes` the violation names and the rest, when both are non-empty.
    fn split_culprits<'a>(&self, changes: &[&'a Change]) -> Option<CulpritSplit<'a>> {
        let culprits = self.culprits();
        let (named, rest): (Vec<&Change>, Vec<&Change>) = changes
            .iter()
            .copied()
            .partition(|change| culprits.contains(change.package.name.as_str()));
        (!named.is_empty() && !rest.is_empty()).then_some(CulpritSplit { named, rest })
    }
}

/// The changes of a group a violation names, and the rest of the group.
struct CulpritSplit<'a> {
    named: Vec<&'a Change>,
    rest: Vec<&'a Change>,
}

#[derive(Default)]
struct WholeGraphStats {
    rounds: usize,
    joint_probes: usize,
    /// Joint probes repeated without the candidates Cargo named in the previous probe's refusal.
    joint_retries: usize,
    joint_full_successes: usize,
    partial_replays_kept: usize,
    partial_replays_discarded: usize,
    per_change_attempts: usize,
    memo: MemoStats,
}

struct ResolveCounter<'a> {
    observer: Option<&'a dyn ApplyObserver>,
    invocations: AtomicUsize,
}

impl ApplyObserver for ResolveCounter<'_> {
    fn resolver_started(&self, change: Option<&Change>) {
        self.invocations.fetch_add(1, Ordering::Relaxed);
        if let Some(observer) = self.observer {
            observer.resolver_started(change);
        }
    }

    fn candidate_started(&self, change: &Change) {
        if let Some(observer) = self.observer {
            observer.candidate_started(change);
        }
    }
}

#[derive(Clone, Copy)]
struct WidenProbe<'a> {
    project: &'a Project,
    /// The whole plan, which each widen's [acceptance rule](acceptance) is judged against.
    plan: &'a Plan,
    /// The plan's rewrite mode, which decides whether an already admitting requirement is kept.
    rewrite: RewriteMode,
    candidates: &'a [&'a Change],
    protected: &'a [&'a Change],
    followers: &'a [MemberRef],
    journal: &'a ProjectMutationJournal,
    observer: Option<&'a dyn ApplyObserver>,
}

impl<'a> WidenProbe<'a> {
    fn scope(&self) -> PinScope<'a> {
        PinScope {
            project: self.project,
            plan: self.plan,
            journal: self.journal,
            observer: self.observer,
        }
    }

    /// The first way `after` breaks the [acceptance rule](acceptance) against `baseline`.
    fn violation(&self, baseline: &ResolveBaseline, after: &CargoLock) -> Option<Violation> {
        baseline.violation(after, &self.project.generated_members, self.plan)
    }

    /// Every way `after` breaks the [acceptance rule](acceptance) against `baseline`, first to
    /// last.
    fn violations<'s>(
        &self,
        baseline: &'s ResolveBaseline,
        after: &'s CargoLock,
    ) -> impl Iterator<Item = Violation> + 's
    where
        'a: 's,
    {
        baseline.violations(after, &self.project.generated_members, self.plan)
    }

    fn metadata_mode(&self) -> MemoMetadataMode {
        if self
            .candidates
            .iter()
            .chain(self.protected)
            .any(|change| needs_member_graph(change))
        {
            MemoMetadataMode::Resolve
        } else {
            MemoMetadataMode::Skip
        }
    }
}

struct WidenEvidence {
    versions: LockedVersions,
    graph: Option<ResolvedGraph>,
}

/// Which candidates a joint widen probe leaves out after a resolve breaks the
/// [acceptance rule](acceptance).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CulpritDrop {
    /// Those the first violation names, so the next resolve shows whether the rest still break
    /// the rule without them.
    First,
    /// Those every violation of the resolve names, at once (`upgrade --fast`).
    ///
    /// It saves a resolve per further culprit, but may leave out a candidate that would have
    /// landed once an earlier culprit was gone.
    /// A candidate left out still gets its own per-change attempt.
    All,
}

impl CulpritDrop {
    /// The culprits a joint probe for `plan` drops: all at once under `upgrade --fast`.
    fn of(plan: &Plan) -> Self {
        if plan.fast { Self::All } else { Self::First }
    }

    /// The outcome of a resolve that bound `landed`: the acceptance-rule breaches in `violations`,
    /// with the culprits this mode drops, or the resolve itself when it broke none.
    fn judged(
        self,
        mut violations: impl Iterator<Item = Violation>,
        landed: WidenEvidence,
    ) -> GroupResolve {
        let Some(violation) = violations.next() else {
            return GroupResolve::Resolved(Box::new(landed));
        };
        tracing::debug!(%violation, "cargo joint widen broke the acceptance rule");
        let mut culprits = BTreeMap::new();
        let mut blame = |violation: &Violation| {
            let detail = violation.to_string();
            for culprit in violation.culprits() {
                culprits
                    .entry(culprit.to_string())
                    .or_insert_with(|| detail.clone());
            }
        };
        blame(&violation);
        // Only a probe that drops them all reads the rest, so only it pays for finding them.
        if self == Self::All {
            for further in violations {
                blame(&further);
            }
        }
        GroupResolve::Violated {
            violation,
            culprits,
            landed: Box::new(landed),
        }
    }

    /// The `candidates` a probe retries without after `outcome` refused or violated the group,
    /// or `None` when it drops none or all of them and the probe stops.
    ///
    /// Every candidate a violation names is recorded with that violation either way, and so is
    /// the candidate a refused pin back left short with Cargo's refusal: a probe that stops still
    /// decided the hold, and the candidate's own attempt may not run again to explain it.
    fn retry_without<'c>(
        self,
        outcome: &GroupResolve,
        candidates: &[&'c Change],
        rejections: &mut PinRejections,
    ) -> Option<Vec<&'c Change>> {
        outcome.blame(candidates, rejections);
        let dropped = self.dropped(outcome, candidates);
        if dropped.is_empty() || dropped.len() == candidates.len() {
            return None;
        }
        Some(dropped)
    }

    /// The `candidates` a probe retries without after `outcome` refused or violated the group.
    fn dropped<'c>(self, outcome: &GroupResolve, candidates: &[&'c Change]) -> Vec<&'c Change> {
        match outcome {
            // Only the candidate a refused pin back left short missed its target there.
            GroupResolve::Refused {
                short: Some(short), ..
            } => candidates
                .iter()
                .copied()
                .filter(|change| rejection_key(change) == short.key)
                .collect(),
            GroupResolve::Refused { parties, chain, .. } => {
                refused_candidates(candidates, parties, chain)
            }
            // A violation that names the planned crates whose own moves broke the rule retries
            // without them like a refusal naming them.
            GroupResolve::Violated {
                violation,
                culprits,
                ..
            } => match self {
                Self::First => violation
                    .split_culprits(candidates)
                    .map(|split| split.named)
                    .unwrap_or_default(),
                Self::All => candidates
                    .iter()
                    .copied()
                    .filter(|change| culprits.contains_key(&change.package.name))
                    .collect(),
            },
            GroupResolve::Resolved(_) | GroupResolve::Discarded => Vec::new(),
        }
    }
}

/// The outcome of resolving one widened group.
enum GroupResolve {
    /// The group resolved within the acceptance rule.
    Resolved(Box<WidenEvidence>),
    /// Cargo refused the group, naming the packages it could not select and every package its
    /// explanation cites (both empty for a refusal it does not explain).
    Refused {
        parties: Vec<ConflictParty>,
        chain: BTreeSet<String>,
        /// The candidate whose overshoot Cargo refused to pin back to its target.
        short: Option<ShortCandidate>,
    },
    /// The resolve broke the acceptance rule.
    Violated {
        /// The first way it broke the rule.
        violation: Violation,
        /// The planned crates the violations the resolve's [`CulpritDrop`] selects name as
        /// culprits, the first violation's or every violation's, each with the first violation
        /// that names it.
        culprits: BTreeMap<String, String>,
        /// What the resolve bound, which tells a culprit blamed by name whether its own move
        /// reached its target.
        landed: Box<WidenEvidence>,
    },
    /// The resolve moved a seeded package to a version the plan does not name, or the seed could
    /// not be written.
    Discarded,
}

impl GroupResolve {
    /// Cargo's refusal `error` of a step of the group, which left `short`, when given, short of
    /// its target.
    fn refused(error: &CoreError, short: Option<&Change>) -> Self {
        let parties = rejection_parties(error);
        Self::Refused {
            short: short.map(|change| ShortCandidate {
                key: rejection_key(change),
                detail: pin_rejection_detail(error, change),
            }),
            chain: rejection_chain(error),
            parties,
        }
    }

    /// The candidate a refused pin back left short of its target, when that refused the group.
    fn short(&self) -> Option<&ShortCandidate> {
        match self {
            Self::Refused { short, .. } => short.as_ref(),
            Self::Resolved(_) | Self::Violated { .. } | Self::Discarded => None,
        }
    }

    /// Records each of the `dropped` candidates' rejection as the violation that names it, or as
    /// Cargo's refusal of its pin back.
    ///
    /// Under `--fast` one resolve drops the culprits of several violations, so each dropped
    /// candidate is blamed with its own violation, not the resolve's first.
    fn blame(&self, dropped: &[&Change], rejections: &mut PinRejections) {
        let (culprits, landed) = match self {
            Self::Violated {
                culprits, landed, ..
            } => (culprits, landed),
            Self::Refused {
                short: Some(short), ..
            } => {
                if dropped
                    .iter()
                    .any(|change| rejection_key(change) == short.key)
                {
                    short.record(rejections);
                }
                return;
            }
            Self::Resolved(_) | Self::Refused { .. } | Self::Discarded => return,
        };
        MemoRejection {
            effects: dropped
                .iter()
                .filter_map(|change| {
                    let violation = culprits.get(&change.package.name)?;
                    let reach = if landed.reached(change) {
                        TargetReach::Reached
                    } else {
                        TargetReach::Missed
                    };
                    Some(RejectionEffect {
                        key: rejection_key(change),
                        detail: RejectionDetail::violation(violation.clone(), reach),
                    })
                })
                .collect(),
            ..MemoRejection::default()
        }
        .apply(rejections);
    }

    fn into_evidence(self) -> Option<WidenEvidence> {
        match self {
            Self::Resolved(evidence) => Some(*evidence),
            Self::Refused { .. } | Self::Violated { .. } | Self::Discarded => None,
        }
    }
}

impl WidenEvidence {
    fn reached(&self, change: &Change) -> bool {
        reached_after(&self.versions, self.graph.as_ref(), change)
    }

    /// Whether this evidence shows `change` at its exact target, which later resolves must keep;
    /// a change another move superseded is not, and its line may return.
    fn landed(&self, change: &Change) -> bool {
        self.reached(change) && !superseded(&self.versions, change)
    }

    /// The `changes` this evidence leaves nothing to move.
    fn reached_of<'c>(&self, changes: &[&'c Change]) -> Vec<&'c Change> {
        changes
            .iter()
            .copied()
            .filter(|change| self.reached(change))
            .collect()
    }
}

struct WidenRound<'a> {
    evidence: WidenEvidence,
    protected: Vec<&'a Change>,
}

impl<'a> WidenRound<'a> {
    fn new(project: &Project, changes: &'a [Change], graph: Option<ResolvedGraph>) -> Result<Self> {
        let evidence = WidenEvidence {
            versions: read_lock(project)?.crates_io_locked_versions(),
            graph,
        };
        let protected = changes
            .iter()
            .filter(|change| evidence.landed(change))
            .collect();
        Ok(Self {
            evidence,
            protected,
        })
    }

    fn accept(&mut self, evidence: WidenEvidence, changes: &'a [Change]) {
        self.protected = changes
            .iter()
            .filter(|change| evidence.landed(change))
            .collect();
        self.evidence = evidence;
    }
}

/// The files the tentative widens of `candidates` may touch — their members' manifests, the
/// workspace root's (the inherited-requirement fallback), the generated `followers`' and the lock —
/// with the contents `owned` expects there, so a widen whose pin cannot land is restored
/// byte-identically instead of leaving a requirement the lock does not honor.
///
/// The lock belongs in this checkpoint because the rollback runs *after* the unlocked
/// `cargo metadata` probe, which can itself re-lock the widened requirement — forking a major that
/// no requirement admits once the manifests are restored. Restoring the manifests alone would
/// leave that poisoned lock for `resolver_lock` and the preserve preflight to observe until a
/// later unlocked resolve incidentally healed it.
fn widen_checkpoint(
    project: &Project,
    owned: &ProjectMutationState,
    candidates: &[&Change],
    followers: &[MemberRef],
) -> Result<ProjectMutationJournal> {
    checkpoint(project, owned, widen_paths(candidates, followers))
}

/// The files of a [`widen_checkpoint`] of `candidates` and `followers`.
fn widen_paths(candidates: &[&Change], followers: &[MemberRef]) -> BTreeSet<Utf8PathBuf> {
    let mut paths: BTreeSet<_> = candidates
        .iter()
        .flat_map(|change| &change.members)
        .chain(followers)
        .map(|member| manifest::member_manifest_rel(&member.path))
        .collect();
    paths.insert(Utf8PathBuf::from("Cargo.toml"));
    paths.insert(Utf8PathBuf::from("Cargo.lock"));
    paths
}

struct WidenFingerprint {
    manifests: String,
    lock: String,
}

enum TentativeWiden {
    Unchanged,
    Landed(Box<WidenEvidence>),
    Rejected,
}

#[derive(Debug)]
enum PrecisePinOutcome {
    Completed,
    Rejected {
        /// What the held row reports: Cargo's refusal, or the acceptance-rule violation the
        /// landed pin was restored for.
        detail: Option<RejectionDetail>,
        resolver_rejection: bool,
        /// The packages Cargo's conflict set against the pin, when it reported one.
        parties: Vec<ConflictParty>,
        /// The split of a declared crate the pin's landing caused, when that refused it.
        split: Option<SplitHeal>,
    },
}

/// The apply-wide context every pin batch runs in.
#[derive(Clone, Copy)]
struct PinScope<'a> {
    project: &'a Project,
    /// The plan being applied, which each resolve step's [acceptance rule](acceptance) is judged
    /// against.
    plan: &'a Plan,
    journal: &'a ProjectMutationJournal,
    observer: Option<&'a dyn ApplyObserver>,
}

/// The context every precise pin of one pin batch runs in.
#[derive(Clone, Copy)]
struct PinPass<'a> {
    scope: PinScope<'a>,
    /// Every obligation of the running pin batch, whose crates reach their own targets through
    /// their own pins and so are never released as another pin's blockers.
    batch: &'a [&'a Change],
}

/// A precise pin Cargo refused, with what its refusal said.
struct RefusedPin<'a> {
    change: &'a Change,
    /// The locked version the pin addresses.
    current: &'a str,
    detail: Option<RejectionDetail>,
    resolver_rejection: bool,
    parties: Vec<ConflictParty>,
    split: Option<SplitHeal>,
}

/// A refused precise pin's identity: the project root and the change's `(name, from, to)`.
type RefusalKey = (Utf8PathBuf, (String, String, String));

/// What releasing a refused pin's blockers achieved.
enum Unlocking {
    Landed,
    /// Every attempt was refused.
    Refused {
        /// The split the last attempt would cause, when that is why it was refused.
        split: Option<UnlockedSplit>,
        /// The acceptance-rule violation the last attempt was restored for, when it resolved.
        violation: Option<String>,
    },
    /// The refusal named no blocker the batch may release, so no unlocking was attempted.
    NothingToRelease,
}

/// A split of a declared crate an unlocking pin caused while releasing `released`.
struct UnlockedSplit {
    heal: SplitHeal,
    released: Vec<PackageKey>,
}

/// The split a refused pin's own landing caused, with no blocker released beside it.
fn unreleased_split(heal: SplitHeal) -> UnlockedSplit {
    UnlockedSplit {
        heal,
        released: Vec::new(),
    }
}

/// What [`CargoTool::pin_overshoots_back`] left.
struct PinnedBack<'c> {
    /// The graph of the lock the pins left, or the resolve's own graph when none landed.
    graph: ResolvedGraph,
    /// Whether any pin back ran, landed or refused.
    ran: bool,
    /// Cargo's refusal of the last pin back of each change still short of its target, in the
    /// order of the changes.
    refused: Vec<(&'c Change, CoreError)>,
}

/// A candidate a joint resolve left short of its target because Cargo refused to pin its
/// overshoot back.
#[derive(Clone)]
struct ShortCandidate {
    key: (String, String, String),
    /// Cargo's refusal for the candidate's held row, when Cargo explained it.
    detail: Option<RejectionDetail>,
}

impl ShortCandidate {
    /// Records Cargo's refusal for the candidate's held row, under the precedence
    /// [`MemoRejection::apply`] keeps.
    fn record(&self, rejections: &mut PinRejections) {
        if let Some(detail) = &self.detail {
            MemoRejection {
                effects: vec![RejectionEffect {
                    key: self.key.clone(),
                    detail: detail.clone(),
                }],
                ..MemoRejection::default()
            }
            .apply(rejections);
        }
    }
}

/// What [`CargoTool::complete_split`] achieved.
enum SplitCompletion {
    /// The step landed together with the planned moves that heal its split.
    Landed(Box<WidenEvidence>),
    /// No planned move heals the split, so no resolve was tried.
    Unhealable,
    /// The healing moves were tried together and did not land, with the coalition member Cargo
    /// refused to pin back to its target when that decided the last attempt.
    Refused(Option<ShortCandidate>),
}

/// A split completion's identity within one resolve: the project root, a digest of the project
/// files it starts from, the coalition and the changes it must not displace, the rewrite mode its
/// widens use, and the locked nodes it releases.
#[derive(Clone, PartialEq, Eq, Hash)]
struct CompletionKey {
    root: Utf8PathBuf,
    state: [u8; 32],
    coalition: BTreeSet<(String, String, String)>,
    protected: BTreeSet<(String, String, String)>,
    rewrite: RewriteMode,
    /// The locked nodes the completion releases, which change the commands it runs.
    released: BTreeSet<(String, String)>,
}

/// How many rounds of newly named blockers one refused pin may release before it stays held.
const PIN_BLOCKER_ROUNDS: usize = 3;

/// How many rounds of newly named blockers a conflicted lock refresh may release before it fails.
/// Each round releases at least one more node Cargo named, so a family that moves together (the
/// four pest crates and the `psm` they pin) settles well inside it.
const LOCK_CONFLICT_ROUNDS: usize = 8;

fn widen_fingerprint(
    project: &Project,
    journal: &ProjectMutationJournal,
) -> Result<Option<WidenFingerprint>> {
    if !tracing::enabled!(tracing::Level::DEBUG) {
        return Ok(None);
    }
    let JournaledDigests { manifests, lock } = journaled_digests(project, journal)?;
    Ok(Some(WidenFingerprint {
        manifests: format!("{:02x?}", manifests.finalize().as_slice()),
        lock: format!("{:02x?}", lock.finalize().as_slice()),
    }))
}

/// A digest of every journaled project file as it is on disk now.
fn journaled_state(project: &Project, journal: &ProjectMutationJournal) -> Result<[u8; 32]> {
    let JournaledDigests { manifests, lock } = journaled_digests(project, journal)?;
    let mut state = Sha256::new();
    state.update(manifests.finalize());
    state.update(lock.finalize());
    Ok(state.finalize().into())
}

struct JournaledDigests {
    manifests: Sha256,
    lock: Sha256,
}

/// The digests of the journaled manifests and of the lock, each over every file's path, presence
/// and contents in path order.
fn journaled_digests(
    project: &Project,
    journal: &ProjectMutationJournal,
) -> Result<JournaledDigests> {
    let mut manifests = Sha256::new();
    let mut lock = Sha256::new();
    let mut files: Vec<_> = journal.files().iter().collect();
    files.sort_by_key(|file| file.path());
    for file in files {
        let path = file.path();
        let contents = match std::fs::read(project.root.join(path)) {
            Ok(contents) => Some(contents),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        let hash = if path == Utf8Path::new("Cargo.lock") {
            &mut lock
        } else {
            &mut manifests
        };
        hash.update(path.as_str().len().to_le_bytes());
        hash.update(path.as_str().as_bytes());
        hash.update([u8::from(contents.is_some())]);
        if let Some(contents) = contents {
            hash.update(contents.len().to_le_bytes());
            hash.update(contents);
        }
    }
    Ok(JournaledDigests { manifests, lock })
}

/// Rejects seeded slots that resolve to a new version on their lines other than their original or
/// requested one.
///
/// A seeded crate that left its lines is the [acceptance rule](acceptance)'s to judge, which
/// every seeded resolve keeps.
fn seed_has_drive_by(before: &CargoLock, after: &CargoLock, moves: &[PlannedNodeMove]) -> bool {
    moves.iter().any(|planned| {
        after.package.iter().any(|package| {
            package.name == planned.name
                && package.source.as_deref() == Some(crate::lockfile::CRATES_IO_SOURCE)
                && package.version.as_ref().is_some_and(|resolved| {
                    resolved != &planned.from
                        && resolved != &planned.to
                        && !before.has_crates_io_package(&planned.name, resolved)
                        && (version::major_key(resolved) == version::major_key(&planned.from)
                            || version::major_key(resolved) == version::major_key(&planned.to))
                })
        })
    })
}

/// The planned, unreached changes of `plan` that would heal `split`: the move of the split crate
/// itself, and the moves of the requirers still binding its old line, other than `coalition`'s.
fn split_partners<'a>(
    plan: &'a [Change],
    lock: &CargoLock,
    split: &SplitHeal,
    coalition: &[&Change],
) -> Vec<&'a Change> {
    plan.iter()
        .filter(|planned| {
            !coalition.contains(planned)
                && current_selector(lock, planned).is_some()
                && (planned.package.name == split.name
                    || split.retainers.iter().any(|retainer| {
                        retainer.name == planned.package.name
                            && retainer.version == planned.from.as_str()
                    }))
        })
        .collect()
}

/// The candidates of a refused joint group the refusal names: those Cargo could not select, or
/// failing any, those its explanation cites.
fn refused_candidates<'a>(
    candidates: &[&'a Change],
    parties: &[ConflictParty],
    chain: &BTreeSet<String>,
) -> Vec<&'a Change> {
    let party = |change: &&Change| {
        parties
            .iter()
            .any(|party| party.name == change.package.name)
    };
    if candidates.iter().any(party) {
        candidates.iter().copied().filter(party).collect()
    } else {
        candidates
            .iter()
            .copied()
            .filter(|change| chain.contains(&change.package.name))
            .collect()
    }
}

/// The lock moves a seed of `changes` writes: every change whose target `lock` does not carry yet.
fn seed_moves(lock: &CargoLock, changes: &[&Change]) -> Vec<PlannedNodeMove> {
    changes
        .iter()
        .filter(|change| !lock.has_crates_io_package(&change.package.name, change.to.as_str()))
        .map(|change| PlannedNodeMove {
            name: change.package.name.clone(),
            from: change.from.to_string(),
            to: change.to.to_string(),
        })
        .collect()
}

/// How the log names one precise pin's end, given whether the project still `validated` after it.
fn pin_outcome_label(validated: &Result<()>, updated: &Result<PrecisePinOutcome>) -> &'static str {
    match (validated, updated) {
        (Err(_), _) => "topology-error",
        (Ok(()), Ok(PrecisePinOutcome::Rejected { .. })) => "rejected",
        (Ok(()), Ok(PrecisePinOutcome::Completed)) => "completed",
        (Ok(()), Err(_)) => "error",
    }
}

/// Logs one per-change pin attempt with the inputs it was judged against.
fn log_pin_attempt(
    change: &Change,
    fingerprint: Option<&WidenFingerprint>,
    memo_hit: bool,
    outcome: &str,
) {
    tracing::debug!(
        change = ?rejection_key(change),
        members = ?change.members,
        manifest_hash = fingerprint.map(|hash| hash.manifests.as_str()),
        lock_hash = fingerprint.map(|hash| hash.lock.as_str()),
        memo_hit,
        outcome,
        "cargo per-change pin attempt"
    );
}

/// The [`PinRejections`] key of one planned change: its `(name, from, to)` line.
fn rejection_key(change: &Change) -> (String, String, String) {
    (
        change.package.name.clone(),
        change.from.as_str().to_string(),
        change.to.as_str().to_string(),
    )
}

/// Each planned candidate either reached cooldown's target (its newest-within-window) — reported
/// applied — or fell short because a mutually-exclusive `=`-pin or single-major shared transitive
/// won — reported held, naming the blocker.
fn classify_planned_changes(
    plan: &Plan,
    crates_io_after: &LockedVersions,
    graph: Option<&crate::cargocmd::ResolvedGraph>,
    pin_rejections: &PinRejections,
    report: &mut ApplyReport,
) {
    for change in &plan.changes {
        if superseded(crates_io_after, change) {
            report.superseded.push(change.clone());
            continue;
        }
        if reached_after(crates_io_after, graph, change) {
            report.applied.push(change.clone());
        } else {
            let rejection = pin_rejections.get(&rejection_key(change));
            // The dependency Cargo named as excluding the target holds it; otherwise an `=` pin
            // capping the shared node does, when the graph shows one.
            let offender = rejection
                .and_then(|rejection| rejection.holder.clone())
                .or_else(|| {
                    graph.and_then(|graph| {
                        blocking_requirer(graph, &change.package.name, change.to.as_str())
                    })
                })
                .unwrap_or_else(|| change.package.name.clone());
            // Cargo's own rejection sentence (which requirement, declared by whom) beats
            // both the generic reason and the `=`-pin-only graph offender.
            let detail = rejection.map(|rejection| reported_rejection(rejection, graph));
            report.skipped.push(Skipped {
                change: change.clone(),
                // A pin cargo itself refused is the resolver's rejection, and its sentence says
                // why; a candidate the resolve merely left short is capped by another crate's
                // requirement, a hold with a different way forward.
                reason: if detail.is_some() {
                    SkipReason::ResolverConflict
                } else {
                    SkipReason::GraphCeilingHeld
                },
                offending: Some(PackageId::new(
                    CARGO_ID,
                    offender,
                    Some(CRATES_IO.to_string()),
                )),
                detail,
            });
        }
    }
}

/// The held row's text for a recorded `rejection`, naming the workspace member's exact pin when
/// Cargo's refusal set the move against it.
///
/// Cargo's summary names the requirement it could not satisfy, which for a pinned node is the
/// requirer that wanted it to move, not the authored pin that kept it.
/// The pin is named only when a conflict party read from Cargo's raw stderr, at the version the
/// diagnostic states, is a node `graph` shows a workspace member pinning exactly.
fn reported_rejection(rejection: &RejectionDetail, graph: Option<&ResolvedGraph>) -> String {
    let pin = graph.and_then(|graph| {
        rejection.parties.iter().find_map(|party| {
            let version = party.version.as_deref()?;
            graph
                .is_exact_pinned(&party.name, version)
                .then_some((party.name.as_str(), version))
        })
    });
    match pin {
        Some((name, version)) if rejection.origin == DiagnosticOrigin::Resolver => format!(
            "held by the exact pin of {name} = {version} in a workspace member; {}",
            rejection.text
        ),
        _ => rejection.text.clone(),
    }
}

/// Compresses a rejected `cargo update --precise` stderr into one report-friendly line, read from
/// its first error alone: the explanation Cargo gives for a refusal no version choice resolves, or
/// else cargo's `error:` sentence and the first `required by package` attribution — the facts
/// that say what blocked the pin and where to change it. `None` when the error carries no stderr
/// (nothing better than the generic reason exists). The summary reaches the TTY and JSON reports
/// verbatim, so embedded URLs are stripped of credentials here, at construction.
fn summarize_pin_rejection(error: &CoreError) -> Option<String> {
    use std::fmt::Write as _;
    let CoreError::Tool { stderr, .. } = error else {
        return None;
    };
    let mut lines = stderr
        .lines()
        .map(str::trim)
        .skip_while(|line| !line.starts_with("error: ") && !line.starts_with("error["));
    let sentence = lines.next().map(|line| {
        line.strip_prefix("error: ")
            .or_else(|| line.strip_prefix("error["))
            .unwrap_or(line)
            .trim_end_matches('.')
    })?;
    let lines: Vec<&str> = lines
        .take_while(|line| !line.starts_with("error: "))
        .collect();
    // Cargo's explanation names the package it could not select, so it stands alone, leaving the
    // row's room to the feature or library it names.
    if let Some(explanation) = refusal_explanation(&lines) {
        return Some(report_line(&explanation));
    }
    let mut summary = sentence.to_string();
    if let Some(requirer) = lines.iter().find_map(|line| {
        // Cargo prints the first attribution either bare (`required by package …`) or as a chain
        // continuation (`... required by package …`); accept both.
        line.trim_start_matches('.')
            .trim_start()
            .strip_prefix("required by package `")
            .and_then(|rest| rest.split('`').next())
    }) {
        let _ = write!(summary, " (required by {})", workspace_free(requirer));
    }
    Some(report_line(&summary))
}

/// Cargo's explanation of a refusal no version choice resolves, from the `lines` of one error: a
/// feature the selected package lacks, or a second package linking the same native library.
fn refusal_explanation(lines: &[&str]) -> Option<String> {
    lines.iter().enumerate().find_map(|(index, line)| {
        // `package `app` depends on `c` with feature `x` but `c` does not have that feature.`,
        // or the plural form older Cargo prints.
        if line.contains("` does not have that feature")
            || line.contains("` does not have these features")
        {
            return Some(line.trim_end_matches('.').to_string());
        }
        // `package `b-sys` links to the native library `native`, but it conflicts with a previous
        // package which links to `native` as well:`, followed by that previous package.
        let rest = line
            .strip_prefix("package `")
            .or_else(|| line.strip_prefix("the package `"))?;
        let (linker, rest) = rest.split_once("` links to the native library `")?;
        let (library, _) = rest.split_once('`')?;
        // Cargo lists the candidate versions it tried; a single one is the linker's version.
        let tried = lines.iter().find_map(|line| {
            // Cargo can put `(locked to …)` between the requirement and its versions.
            line.strip_prefix("versions that meet the requirements `")?
                .split_once(" are: ")
                .map(|(_, versions)| versions)
        });
        let linker = match tried {
            Some(version) if !version.contains(',') => format!("{linker} v{version}"),
            _ => linker.to_string(),
        };
        let previous = lines
            .get(index + 1)?
            .strip_prefix("package `")?
            .split('`')
            .next()?;
        Some(format!(
            "{linker} and {} both link the native library `{library}`, which only one package may",
            workspace_free(previous)
        ))
    })
}

/// A package as Cargo spells it, without the path or source suffix it prints for a workspace
/// member, which is noise at report width.
fn workspace_free(package: &str) -> &str {
    package.split(" (").next().unwrap_or(package)
}

/// `text` made fit for a held row, which the TTY and JSON reports show verbatim.
fn report_line(text: &str) -> String {
    // Cargo quotes registry URLs inside requirement errors; a private-registry URL can embed
    // credentials, so redact before the cap bounds the (possibly lengthened) line.
    let mut line = cooldown_core::redact::url_secrets(text);
    // Char-boundary-safe cap: the requirement sentence quotes tool-controlled strings.
    if let Some((cut, _)) = line.char_indices().nth(220) {
        line.truncate(cut);
        line.push('…');
    }
    line
}

/// Cargo's refusal of `change`, summarized for its held row, with the packages it sets against each
/// other and, when a dependency's requirement excludes the target, that dependency as the holder.
fn pin_rejection_detail(error: &CoreError, change: &Change) -> Option<RejectionDetail> {
    let CoreError::Tool { stderr, .. } = error else {
        return None;
    };
    let parties = rejection_parties(error);
    if let Some(held) = requirement_holder(stderr, change) {
        let text = report_line(&format!(
            "held: {} requires {} {}",
            held.requirer, held.name, held.requirement
        ));
        return Some(RejectionDetail {
            holder: Some(held.requirer),
            ..RejectionDetail::resolver(text, parties)
        });
    }
    summarize_pin_rejection(error).map(|summary| RejectionDetail::resolver(summary, parties))
}

/// A dependency's requirement that Cargo reports excluding a planned target.
#[derive(Debug, PartialEq, Eq)]
struct RequirementHolder {
    /// The package that declares the requirement.
    requirer: String,
    /// The required crate, as Cargo names it.
    name: String,
    /// The requirement, as declared.
    requirement: String,
}

/// The dependency whose requirement holds `change` back, read from Cargo's refusal `stderr`.
///
/// Only the first error is read, and every fact comes from its own lines: the `failed to select a
/// version for the requirement` form, for the change's own crate on crates.io, whose requirement
/// admits the change's current version but not its target, which Cargo lists among the candidates
/// that did not match; and the first `required by package` line, naming the requirer.
///
/// Any other shape names no holder: a requirement nothing published satisfies, one for another
/// copy of the crate (another source, or `locked to` another version), one that excludes the
/// current version too, or a target Cargo refused for another reason, such as its age.
fn requirement_holder(stderr: &str, change: &Change) -> Option<RequirementHolder> {
    let mut lines = stderr
        .lines()
        .map(str::trim)
        .skip_while(|line| !line.starts_with("error: "));
    let header = lines
        .next()?
        .strip_prefix("error: failed to select a version for the requirement `")?;
    let lines: Vec<&str> = lines
        .take_while(|line| !line.starts_with("error: "))
        .collect();
    let (requirement, rest) = header.split_once('`')?;
    let (name, quoted) = requirement.split_once(" = ")?;
    let requirement = quoted.trim_matches('"');
    if name != change.package.name {
        return None;
    }
    // Cargo appends the copy it tried to keep; a refusal for another copy says nothing of this one.
    if let Some((_, locked)) = rest.split_once("(locked to ")
        && locked.trim_end_matches(')') != change.from.as_str()
    {
        return None;
    }
    if !lines.contains(&"location searched: crates.io index")
        || change.package.registry.as_deref() != Some(CRATES_IO)
    {
        return None;
    }
    let mismatched = lines.iter().any(|line| {
        line.strip_prefix("candidate versions found which didn't match: ")
            .is_some_and(|versions| versions.split(", ").any(|v| v == change.to.as_str()))
    });
    if !mismatched
        || !version::version_in_range(requirement, change.from.as_str())
        || version::version_in_range(requirement, change.to.as_str())
    {
        return None;
    }
    let requirer = lines.iter().find_map(|line| {
        line.trim_start_matches('.')
            .trim_start()
            .strip_prefix("required by package `")
            .and_then(|rest| rest.split(" v").next())
    })?;
    Some(RequirementHolder {
        requirer: requirer.to_string(),
        name: name.to_string(),
        requirement: requirement.to_string(),
    })
}

/// The crate whose `=x.y.z` requirement structurally holds `held` out of the graph at `target` —
/// the cargo analog of uv's `blocking_requirer`. A held cargo candidate is almost always blocked by
/// an exact pin on a shared single-major node (cargo coexists distinct majors, so an open caret
/// range rarely conflicts): some *other* crate's `graph_ceiling` (an active `=` edge) caps the
/// shared node below the candidate's target. Returns the requirer that caps `held`, or `None` so the
/// caller falls back to the unattributed graph-ceiling message.
fn blocking_requirer(
    graph: &crate::cargocmd::ResolvedGraph,
    held: &str,
    target: &str,
) -> Option<String> {
    // A workspace member's own exact pin holds the candidate: name the member.
    let pinned_below = graph
        .exact_pins
        .iter()
        .any(|(name, pinned)| name == held && version::compare(target, pinned).is_gt());
    if pinned_below {
        // The held crate is exact-pinned below its target by the project itself; the project is the
        // blocker, but naming the crate itself yields the generic message, which is correct here.
        return None;
    }
    // Some requirer caps the shared `held` node with an active `=` edge below the target: find the
    // crate that declares that exact requirement (its edge resolves to a `held` node).
    let blocker = graph.exact_requirer_of(held, target);
    blocker.filter(|name| name != held)
}

/// Re-resolves a lock its inputs left unresolvable, releasing only the locked crates.io packages
/// Cargo's conflict names, or returns `None` when it resolves as it is.
pub(crate) async fn resolve_conflicted_lock(
    cargo: &Cargo,
    project: &Project,
    mut state: Option<&mut ProjectMutationState>,
) -> Result<Option<LockVerifyReport>> {
    let Err(mut error) = cargo
        .verify_locked(&project.root, &project.generated_members)
        .await
    else {
        return Ok(None);
    };
    let mut released: Vec<PackageKey> = Vec::new();
    for _ in 0..LOCK_CONFLICT_ROUNDS {
        let mut blockers = locked_parties(&read_lock(project)?, &rejection_parties(&error));
        blockers.retain(|node| !released.contains(node));
        if blockers.is_empty() {
            break;
        }
        released.append(&mut blockers);
        let update = cargo.update_unlocking(&project.root, &released);
        let updated = ProjectMutationState::run_tracked(
            state.as_deref_mut(),
            &[Utf8Path::new("Cargo.lock")],
            update,
        )
        .await;
        match updated {
            Ok(()) => {
                let nodes: Vec<String> = released
                    .iter()
                    .map(|node| format!("{}@{}", node.name, node.version))
                    .collect();
                return Ok(Some(LockVerifyReport {
                    status: LockStatus::Current,
                    detail: format!("Cargo.lock re-resolved with {} unlocked", nodes.join(", ")),
                }));
            }
            Err(err) if err.is_local_environment_failure() || err.is_tool_spawn_failure() => {
                return Err(err);
            }
            Err(err) => error = err,
        }
    }
    Err(error)
}

/// Every package a resolver refusal's explanation cites, or none for any other failure.
fn rejection_chain(error: &CoreError) -> BTreeSet<String> {
    match error {
        CoreError::Tool { stderr, .. } if memoizable_resolver_rejection(error) => {
            crate::cargocmd::diagnostic_packages(stderr)
        }
        _ => BTreeSet::new(),
    }
}

/// The parties of a resolver conflict `error` reports, or none for any other refusal.
fn rejection_parties(error: &CoreError) -> Vec<ConflictParty> {
    match error {
        CoreError::Tool { stderr, .. } if memoizable_resolver_rejection(error) => {
            conflict_parties(stderr)
        }
        _ => Vec::new(),
    }
}

/// The crates.io nodes of `lock` that `parties` name: each party at its stated version, or, when
/// the diagnostic stated none, at the version its requirer's lock entry binds, else the only
/// version the lock carries of it.
///
/// Cargo states a version for the side it could not select only when its requirement is locked,
/// so which side it prints first must not decide whether the locked copy is found: the requirer
/// names it even beside other copies of the crate.
fn locked_parties(lock: &CargoLock, parties: &[ConflictParty]) -> Vec<PackageKey> {
    let entries = EntryIndex::new(lock);
    let mut nodes: Vec<PackageKey> = Vec::new();
    for party in parties {
        let version = match &party.version {
            Some(version) if lock.has_crates_io_package(&party.name, version) => version.clone(),
            Some(_) => continue,
            None => match party
                .requirer
                .as_ref()
                .and_then(|requirer| required_version(lock, &entries, requirer, &party.name))
            {
                Some(version) => version,
                None => match lock.crates_io_versions(&party.name).as_slice() {
                    [only] => (*only).to_string(),
                    _ => continue,
                },
            },
        };
        let node = PackageKey::new(party.name.clone(), version);
        if !nodes.contains(&node) {
            nodes.push(node);
        }
    }
    nodes
}

/// The crates.io version of `name` that the crates.io `requirer`'s lock entry binds, when it binds
/// exactly one crates.io copy, one that meets the requirement Cargo reported.
fn required_version(
    lock: &CargoLock,
    entries: &EntryIndex<'_>,
    requirer: &RequiredBy,
    name: &str,
) -> Option<String> {
    let row = lock.package.iter().find(|package| {
        package.name == requirer.name
            && package.version.as_deref() == Some(&requirer.version)
            && package.is_crates_io()
    })?;
    match entries.entry_targets(row).get(name)?.as_slice() {
        [only]
            if only.source() == Some(crate::lockfile::CRATES_IO_SOURCE)
                && version::version_in_range(&requirer.requirement, &only.version) =>
        {
            Some(only.version.clone())
        }
        _ => None,
    }
}

/// The locked nodes of a refused pin's conflict other than the candidate itself.
fn conflicting_nodes(
    lock: &CargoLock,
    change: &Change,
    parties: &[ConflictParty],
) -> Vec<PackageKey> {
    locked_parties(lock, parties)
        .into_iter()
        .filter(|node| node.name != change.package.name)
        .collect()
}

/// The locked nodes a refused pin of `change` may release: the [`conflicting_nodes`] that are
/// neither planned nor declared by an authored package.
///
/// A planned crate reaches its own target through its own pin.
/// A directly declared node is never moved outside the plan (see [`acceptance`]), so releasing
/// one would only buy a landing the rule then refuses.
/// The planned crates other than `change` among the conflict parties [`pin_blockers`] withholds
/// because `batch` plans them.
fn withheld_planned(
    lock: &CargoLock,
    change: &Change,
    batch: &[&Change],
    parties: &[ConflictParty],
) -> BTreeSet<String> {
    conflicting_nodes(lock, change, parties)
        .into_iter()
        .filter(|node| {
            node.name != change.package.name
                && batch
                    .iter()
                    .any(|planned| planned.package.name == node.name)
        })
        .map(|node| node.name)
        .collect()
}

fn pin_blockers(
    lock: &CargoLock,
    baseline: &ResolveBaseline,
    change: &Change,
    batch: &[&Change],
    parties: &[ConflictParty],
) -> Vec<PackageKey> {
    conflicting_nodes(lock, change, parties)
        .into_iter()
        .filter(|node| {
            !baseline.declares_crates_io(&node.name, &node.version)
                && batch
                    .iter()
                    .all(|planned| planned.package.name != node.name)
        })
        .collect()
}

/// Writes a seed: the `seeded` lock, with the generated projections following its `moves` as they
/// follow a pin.
fn write_seed(
    project: &Project,
    journal: &ProjectMutationJournal,
    owned: &mut ProjectMutationState,
    moves: &[PlannedNodeMove],
    followers: &[MemberRef],
    seeded: &str,
) -> Result<()> {
    for planned in moves {
        manifest::follow_constraint_checked(
            &project.root,
            followers,
            &planned.name,
            &planned.from,
            &planned.to,
            owned_writer(project, journal, owned),
        )?;
    }
    journal.validate_project(&project.root)?;
    owned.write_owned(Utf8Path::new("Cargo.lock"), seeded.as_bytes())
}

/// The [`Role`] each lockstep family member plays in an attempt on `subjects`.
///
/// The attempt pins or seeds its subjects itself.
/// It holds every crate an authored package declares, which never moves outside the plan; every
/// planned target, which a released family member must not displace; and the original node of
/// each planned change it `dropped`, whose failure it already established.
fn attempt_roles<'a>(
    baseline: &'a ResolveBaseline,
    plan: &'a [Change],
    subjects: &'a [&'a Change],
    dropped: &'a [&'a Change],
) -> impl Fn(&PackageKey) -> Role + 'a {
    move |node| {
        let names = |change: &Change, version: &str| {
            change.package.name == node.name && version == node.version
        };
        if subjects
            .iter()
            .any(|change| names(change, change.from.as_str()))
        {
            Role::Subject
        } else if baseline.declares_crates_io(&node.name, &node.version)
            || dropped
                .iter()
                .any(|change| names(change, change.from.as_str()))
            || plan.iter().any(|change| names(change, change.to.as_str()))
        {
            Role::Held
        } else {
            Role::Free
        }
    }
}

impl CargoTool {
    fn rejection_memo_key(&self, attempt: &MemoAttempt<'_>) -> Result<Option<MemoKey>> {
        attempt.validate()?;
        if self.rejection_memo_enabled {
            match attempt.key(&self.rejection_memo) {
                Ok(key) if key.is_cacheable() => Ok(Some(key)),
                Ok(_) => Ok(None),
                Err(err) => {
                    tracing::debug!(operation = ?attempt.operation, %err, "cargo rejection memo input capture bypassed");
                    Ok(None)
                }
            }
        } else {
            Ok(None)
        }
    }

    fn recall_rejection(
        &self,
        attempt: &MemoAttempt<'_>,
        key: Option<&MemoKey>,
        stats: &mut MemoStats,
    ) -> Result<Option<MemoRejection>> {
        // A hit has no subprocess to perform the supervisor's interruption check.
        attempt.validate()?;
        let Some(key) = key else {
            return Ok(None);
        };
        let mut rejection = self
            .rejection_memo
            .get(key)
            .filter(|recalled| recalled.lockstep_edges == self.lockstep.len());
        if let Some(recalled) = &rejection
            && !recalled.heals.is_empty()
        {
            let lock = read_lock(attempt.project)?;
            if recalled
                .heals
                .iter()
                .any(|heal| !split_partners(attempt.plan, &lock, heal, attempt.changes).is_empty())
            {
                rejection = None;
            }
        }
        if rejection.is_some() {
            stats.hits += 1;
        } else {
            stats.misses += 1;
        }
        Ok(rejection)
    }

    fn remember_rejection(
        &self,
        attempt: &MemoAttempt<'_>,
        before: Option<MemoKey>,
        rejection: MemoRejection,
    ) -> Result<()> {
        if let Some(before) = before
            && self.inputs_restored(attempt, &before)?
        {
            let rejection = MemoRejection {
                lockstep_edges: self.lockstep.len(),
                ..rejection
            };
            self.rejection_memo.insert(before, rejection);
        }
        Ok(())
    }

    /// Whether `attempt` left every native input as it found it, which is what makes its refusal
    /// reusable: an input it changed and did not restore belongs to a state no later attempt starts
    /// from.
    fn inputs_restored(&self, attempt: &MemoAttempt<'_>, before: &MemoKey) -> Result<bool> {
        attempt.validate()?;
        Ok(self.rejection_memo_key(attempt)?.as_ref() == Some(before))
    }

    /// Re-resolves the **whole** graph under cooldown's window.
    ///
    /// `upgrade` is informational for the rewrite policy.
    /// Cargo has no date cutoff, so each planned target is expressed as a concrete `--precise` pin
    /// computed by the core.
    /// Under `Always`, every owning constraint is widened up front, before the pin batch.
    /// Under `Auto`, the pin batch runs first, then every widen round tries its remaining targets
    /// jointly and replays partial landings with only their own edits.
    /// Targets still short get a tentative individual widen, kept when the re-pin lands and
    /// restored when it does not.
    #[cfg(all(test, unix))]
    async fn whole_graph_resolve(
        &self,
        project: &Project,
        plan: &Plan,
        journal: &ProjectMutationJournal,
        observer: Option<&dyn ApplyObserver>,
    ) -> Result<PinRejections> {
        // Like an apply, the resolve starts from the prepared state.
        let mut owned = journal.state_for(journal)?;
        self.resolve_whole_graph(project, plan, journal, &mut owned, observer)
            .await
            .map(|resolved| resolved.rejections)
    }

    /// [`Self::whole_graph_resolve`], with what the resolve settled for attesting its holds.
    async fn resolve_whole_graph(
        &self,
        project: &Project,
        plan: &Plan,
        journal: &ProjectMutationJournal,
        owned: &mut ProjectMutationState,
        observer: Option<&dyn ApplyObserver>,
    ) -> Result<WholeGraphResolve> {
        let counter = ResolveCounter {
            observer,
            invocations: AtomicUsize::new(0),
        };
        let mut stats = WholeGraphStats::default();
        let result = self
            .whole_graph_resolve_inner(project, plan, journal, owned, Some(&counter), &mut stats)
            .await;
        tracing::debug!(
            rounds = stats.rounds,
            joint_probes = stats.joint_probes,
            joint_retries = stats.joint_retries,
            joint_full_successes = stats.joint_full_successes,
            partial_replays_kept = stats.partial_replays_kept,
            partial_replays_discarded = stats.partial_replays_discarded,
            per_change_attempts = stats.per_change_attempts,
            memo_hits = stats.memo.hits,
            memo_misses = stats.memo.misses,
            cargo_invocations = counter.invocations.load(Ordering::Relaxed),
            outcome = if result.is_ok() { "resolved" } else { "error" },
            "cargo whole graph resolve finished"
        );
        result
    }

    async fn whole_graph_resolve_inner(
        &self,
        project: &Project,
        plan: &Plan,
        journal: &ProjectMutationJournal,
        owned: &mut ProjectMutationState,
        observer: Option<&dyn ApplyObserver>,
        stats: &mut WholeGraphStats,
    ) -> Result<WholeGraphResolve> {
        let followers = self.pin_followers(project).await?;
        self.forget_resolve_state(&project.root);
        let start = self.landing_start(project, journal, &followers)?;
        let warm = match &start {
            Some(start) => self.warm_start(project, plan, journal, owned, start)?,
            None => None,
        };
        // Widen the owning manifest constraints for all candidates up front under `Always`; under
        // `Auto`, widen only those whose own declared requirement would otherwise cap them below the
        // target (a cross-major bump). The pin itself follows.
        if matches!(plan.rewrite, RewriteMode::Always) {
            widen_all_up_front(project, journal, owned, plan, &followers)?;
        }
        let mut rejections = BTreeMap::new();
        let scope = PinScope {
            project,
            plan,
            journal,
            observer,
        };
        let mut pins = PinBatchStats::default();
        for _ in 0..=plan.changes.len() {
            let pinned = self
                .pin_batch_recorded(scope, &plan.changes, &mut rejections, &mut pins, owned)
                .await;
            stats.memo.include(&std::mem::take(&mut pins.memo));
            pinned?;
            // The last pin has no later refusal to expose it, and the steps below start from its
            // lock. Undoing it can put back another change it had carried to its target, which
            // then needs a pin of its own.
            if !self
                .undo_graph_breaking_pin(scope, &mut rejections, &mut pins, owned)
                .await?
            {
                break;
            }
        }

        if matches!(plan.rewrite, RewriteMode::Auto) {
            self.widen_in_rounds(scope, plan, &mut rejections, stats, owned)
                .await?;
        }
        self.land_rejected_group_atomically(scope, plan, &mut rejections, &mut stats.memo, owned)
            .await?;
        self.reconcile_projections(scope, owned).await?;
        let mut unmoved = None;
        if let Some(start) = start {
            let files = self.remember_landing(project, plan, &start)?;
            // A resolve that ended on its warm start's files landed nothing beyond it, so every
            // refusal it met was met in that one state.
            if files.is_some() && files == warm {
                unmoved = Some(UnmovedResolve {
                    key: start.key,
                    lock: start.lock,
                    files: files.unwrap_or_default(),
                });
            }
        }
        Ok(WholeGraphResolve {
            rejections,
            unmoved,
        })
    }

    /// The key and files a whole-graph resolve starts from, when the run may reuse its landing.
    fn landing_start(
        &self,
        project: &Project,
        journal: &ProjectMutationJournal,
        followers: &[MemberRef],
    ) -> Result<Option<LandingStart>> {
        // The landing key never recalls a rejection, so no plan guards it.
        let attempt = MemoAttempt {
            project,
            plan: &[],
            operation: MemoOperation::Landing,
            metadata_mode: MemoMetadataMode::Skip,
            changes: &[],
            followers,
            journal,
        };
        let Some(key) = self.rejection_memo_key(&attempt)? else {
            return Ok(None);
        };
        let mut files = Vec::new();
        for file in journal.files() {
            let contents = match std::fs::read(project.root.join(file.path())) {
                Ok(contents) => Some(contents),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(CoreError::from(error)),
            };
            files.push((file.path().to_path_buf(), contents));
        }
        Ok(Some(LandingStart {
            key,
            lock: read_lock(project)?,
            files,
        }))
    }

    /// Writes the landing of an earlier resolve that `plan` may start from, if one is recorded,
    /// and returns its files.
    fn warm_start(
        &self,
        project: &Project,
        plan: &Plan,
        journal: &ProjectMutationJournal,
        owned: &mut ProjectMutationState,
        start: &LandingStart,
    ) -> Result<Option<Vec<(Utf8PathBuf, String)>>> {
        let Some(warm) = self.landings.recall(
            &start.key,
            &start.lock,
            plan,
            journal,
            &project.generated_members,
        ) else {
            return Ok(None);
        };
        journal.validate_project(&project.root)?;
        owned.write_owned_all(
            warm.files
                .iter()
                .map(|(path, contents)| (path.as_path(), contents.as_bytes())),
        )?;
        tracing::debug!(
            touched = warm.touched,
            files = warm.files.len(),
            "cargo whole graph resolve warm-started from an earlier landing"
        );
        Ok(Some(warm.files))
    }

    /// Records where the resolve that began at `start` ended, for later applies of the run, and
    /// returns the files it changed, unless one is no longer text.
    fn remember_landing(
        &self,
        project: &Project,
        plan: &Plan,
        start: &LandingStart,
    ) -> Result<Option<Vec<(Utf8PathBuf, String)>>> {
        let mut files = Vec::new();
        for (path, before) in &start.files {
            let after = match std::fs::read(project.root.join(path)) {
                Ok(contents) => Some(contents),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(CoreError::from(error)),
            };
            if after == *before {
                continue;
            }
            // Only rewritten text files are replayed; a landing that removed or garbled one is
            // not reused.
            let Some(text) = after.and_then(|bytes| String::from_utf8(bytes).ok()) else {
                return Ok(None);
            };
            files.push((path.clone(), text));
        }
        self.landings.remember(landing::Finished {
            start: start.key.clone(),
            rewrite: plan.rewrite,
            plan: &plan.changes,
            start_lock: &start.lock,
            lock: read_lock(project)?,
            files: files.clone(),
        });
        Ok(Some(files))
    }

    async fn widen_in_rounds(
        &self,
        context: PinScope<'_>,
        plan: &Plan,
        rejections: &mut PinRejections,
        stats: &mut WholeGraphStats,
        owned: &mut ProjectMutationState,
    ) -> Result<()> {
        // Widen only the candidates the pin batch could not place at their target because their
        // own declared requirement caps them, then re-pin. Each widen is *tentative*: a widened
        // requirement whose pin still cannot land (a third-party crate holds the old major)
        // would leave the manifest demanding a version the lock does not carry, and that poisons
        // the whole batch at lock verification (`--locked`) — so a widen whose candidate stays
        // short is restored, and the candidate remains a held skip carrying its recorded
        // rejection. A short candidate whose widen is a *no-op* (its own requirement already
        // admits the target, or nothing declares it) may be held only by a sibling's
        // not-yet-widened requirement, so a round in which any widen+pin progresses re-pins
        // those candidates before it ends; a round that progresses nowhere proves the
        // remaining short candidates conflict with another crate (a real conflict the diff
        // reports), and only then does the loop stop widening.
        // The member-aware reach check is the only thing in this loop that needs the resolved
        // graph, so the initial preflight skips metadata when no candidate is a direct member
        // dep; every joint probe still resolves its seeded graph.
        // When a member graph is needed, fail closed: a lock-slot fallback is a false positive.
        let followers = self.pin_followers(context.project).await?;
        let needs_graph = plan.changes.iter().any(needs_member_graph);
        let graph = self.widen_round_graph(context, needs_graph, owned).await?;
        let scope = WidenProbe {
            project: context.project,
            plan,
            rewrite: plan.rewrite,
            candidates: &[],
            protected: &[],
            followers: &followers,
            journal: context.journal,
            observer: context.observer,
        };
        let culprit_drop = CulpritDrop::of(plan);
        // Carry post-command evidence between rounds; another unlocked preflight could displace it.
        let mut round = WidenRound::new(context.project, &plan.changes, graph)?;
        for _ in 0..plan.changes.len() {
            let candidates: Vec<_> = plan
                .changes
                .iter()
                .filter(|change| !round.evidence.reached(change))
                .collect();
            if candidates.is_empty() {
                break;
            }
            stats.rounds += 1;
            // A lone candidate gains nothing from a joint probe: its own tentative widen below
            // widens, pins and resolves it alone.
            let retained = if candidates.len() > 1 {
                self.joint_widen_probe(
                    WidenProbe {
                        candidates: &candidates,
                        protected: &round.protected,
                        ..scope
                    },
                    culprit_drop,
                    rejections,
                    stats,
                    owned,
                )
                .await?
            } else {
                None
            };
            let mut progressed = retained.is_some();
            if let Some(retained) = retained {
                round.accept(retained, &plan.changes);
            }
            let mut unwidened_short = Vec::new();
            for change in &plan.changes {
                if round.evidence.reached(change) {
                    continue;
                }
                stats.per_change_attempts += 1;
                let attempt = self
                    .tentative_widen_logged(
                        WidenProbe {
                            candidates: &candidates,
                            protected: &round.protected,
                            ..scope
                        },
                        change,
                        rejections,
                        &mut stats.memo,
                        owned,
                    )
                    .await?;
                match attempt {
                    TentativeWiden::Unchanged => unwidened_short.push(change.clone()),
                    TentativeWiden::Landed(evidence) => {
                        progressed = true;
                        round.accept(*evidence, &plan.changes);
                    }
                    TentativeWiden::Rejected => {}
                }
            }
            // A sibling's landed widen can remove the blocker behind an unwidened candidate.
            if progressed
                && !unwidened_short.is_empty()
                && let Some(evidence) = self
                    .pin_unwidened_protected(
                        WidenProbe {
                            candidates: &candidates,
                            protected: &round.protected,
                            ..scope
                        },
                        &unwidened_short,
                        rejections,
                        &mut stats.memo,
                        owned,
                    )
                    .await?
            {
                round.accept(evidence, &plan.changes);
            }
            if !progressed {
                break;
            }
        }
        Ok(())
    }

    async fn widen_round_graph(
        &self,
        scope: PinScope<'_>,
        needed: bool,
        owned: &mut ProjectMutationState,
    ) -> Result<Option<ResolvedGraph>> {
        if !needed {
            return Ok(None);
        }
        let PinScope {
            project,
            journal,
            observer,
            ..
        } = scope;
        journal.validate_project(&project.root)?;
        let resolved = self
            .metadata_with_observer(project, observer, journal, owned)
            .await?;
        journal.validate_project(&project.root)?;
        resolved.map(Some)
    }

    // A probe never routes through pin_batch: lone-refusal memory belongs to its old context.
    // A candidate dropped for a violation keeps that violation as its rejection, which its own
    // per-change attempt can still replace.
    async fn joint_widen_probe(
        &self,
        probe: WidenProbe<'_>,
        culprit_drop: CulpritDrop,
        rejections: &mut PinRejections,
        stats: &mut WholeGraphStats,
        owned: &mut ProjectMutationState,
    ) -> Result<Option<WidenEvidence>> {
        if probe.candidates.is_empty() {
            return Ok(None);
        }
        let mut candidates = probe.candidates.to_vec();
        candidates.sort_by_key(|change| rejection_key(change));
        probe.journal.validate_project(&probe.project.root)?;
        let owners: Vec<_> = candidates.iter().chain(probe.protected).copied().collect();
        let checkpoint = widen_checkpoint(probe.project, owned, &owners, probe.followers)?;
        stats.joint_probes += 1;
        // One candidate Cargo cannot select (a target that dropped a feature a member enables)
        // refuses the whole group, so retry without the candidates the refusal names before
        // leaving every candidate to its own per-change attempt.
        // Cargo names the package it could not select, which may be a dependency of the widened
        // candidate (a `links` clash of its new `-sys` crate); the candidate then appears only
        // further up the explanation's chain.
        // A candidate dropped wrongly only falls back to its own attempt.
        // A refusal naming a locked lockstep family member is first retried with the family
        // released beside the same candidates, since dropping a candidate cannot free a node a
        // locked family member pins.
        // Each retry drops at least one candidate or releases at least one more node, at most
        // PIN_BLOCKER_ROUNDS times per subset, which bounds the loop.
        let mut released = Released::default();
        let resolved = loop {
            let outcome = match self
                .resolve_widened_group(&probe, &candidates, released.nodes(), culprit_drop, owned)
                .await?
            {
                GroupResolve::Resolved(evidence) => break Some(*evidence),
                GroupResolve::Discarded => break None,
                outcome @ (GroupResolve::Refused { .. } | GroupResolve::Violated { .. }) => outcome,
            };
            restore_checkpoint(probe.project, probe.journal, owned, &checkpoint)?;
            if let GroupResolve::Refused { parties, .. } = &outcome
                && released.grow(self.group_lockstep_releases(&probe, &candidates, parties)?)
            {
                stats.joint_retries += 1;
                tracing::debug!(
                    released = ?released.nodes(),
                    "retrying cargo joint widen with its lockstep family released"
                );
                continue;
            }
            let Some(dropped) = culprit_drop.retry_without(&outcome, &candidates, rejections)
            else {
                break None;
            };
            candidates.retain(|change| !dropped.contains(change));
            released = Released::default();
            stats.joint_retries += 1;
            tracing::debug!(
                dropped = ?dropped.iter().map(|change| change.package.name.as_str()).collect::<Vec<_>>(),
                remaining = candidates.len(),
                "retrying cargo joint widen without the refused candidates"
            );
        };
        let reached = resolved
            .as_ref()
            .map(|resolved| resolved.reached_of(&candidates))
            .unwrap_or_default();
        let displaced: Vec<_> = resolved
            .as_ref()
            .map(|resolved| {
                probe
                    .protected
                    .iter()
                    .filter(|change| !resolved.reached(change))
                    .map(|change| change.package.name.as_str())
                    .collect()
            })
            .unwrap_or_default();
        tracing::debug!(
            resolved = resolved.is_some(),
            candidates = candidates.len(),
            reached = reached.len(),
            ?displaced,
            "cargo joint widen probe finished"
        );
        if let Some(resolved) = resolved
            && reached.len() == candidates.len()
            && displaced.is_empty()
        {
            stats.joint_full_successes += 1;
            return Ok(Some(resolved));
        }
        restore_checkpoint(probe.project, probe.journal, owned, &checkpoint)?;
        if reached.is_empty() || reached.len() == candidates.len() {
            return Ok(None);
        }
        // Evidence from the full probe cannot authorize A without the failed B's edits.
        // Rebuild the subset from the checkpoint and resolve exactly those edits again.
        let Some(replayed) = self
            .replay_reached(
                &probe,
                &candidates,
                &reached,
                &released,
                culprit_drop,
                rejections,
                owned,
            )
            .await?
        else {
            stats.partial_replays_discarded += 1;
            restore_checkpoint(probe.project, probe.journal, owned, &checkpoint)?;
            return Ok(None);
        };
        stats.partial_replays_kept += 1;
        Ok(Some(replayed))
    }

    /// Resolves the `reached` subset of a joint probe's `candidates` again from its checkpoint,
    /// releasing the same family save the original nodes of the candidates that fell short.
    ///
    /// The replay counts only when it reaches every one of the subset and of the protected
    /// changes.
    /// A candidate the replay leaves short of its target because Cargo refused its pin back keeps
    /// that refusal in `rejections`.
    #[expect(
        clippy::too_many_arguments,
        reason = "the copyable read-only scope travels beside the mutation state it advances, \
                  which is a separate `&mut` so the scope stays `Copy`"
    )]
    async fn replay_reached(
        &self,
        probe: &WidenProbe<'_>,
        candidates: &[&Change],
        reached: &[&Change],
        released: &Released,
        culprit_drop: CulpritDrop,
        rejections: &mut PinRejections,
        owned: &mut ProjectMutationState,
    ) -> Result<Option<WidenEvidence>> {
        let lock = read_lock(probe.project)?;
        let baseline = ResolveBaseline::capture(&lock, &probe.project.generated_members);
        let short: Vec<_> = candidates
            .iter()
            .copied()
            .filter(|change| !reached.contains(change))
            .collect();
        let role = attempt_roles(&baseline, &probe.plan.changes, reached, &short);
        let replay_released: Vec<_> = released
            .nodes()
            .iter()
            .filter(|node| role(node) == Role::Free)
            .cloned()
            .collect();
        let outcome = self
            .resolve_widened_group(probe, reached, &replay_released, culprit_drop, owned)
            .await?;
        if let Some(short) = outcome.short() {
            short.record(rejections);
        }
        Ok(outcome.into_evidence().filter(|replayed| {
            reached
                .iter()
                .chain(probe.protected)
                .all(|change| replayed.reached(change))
        }))
    }

    /// The lockstep family a joint probe of `candidates` releases after a refusal naming
    /// `parties`, read from the restored checkpoint.
    ///
    /// The probe's other candidates were dropped, so their original nodes stay where they are.
    fn group_lockstep_releases(
        &self,
        probe: &WidenProbe<'_>,
        candidates: &[&Change],
        parties: &[ConflictParty],
    ) -> Result<Vec<PackageKey>> {
        let lock = read_lock(probe.project)?;
        let baseline = ResolveBaseline::capture(&lock, &probe.project.generated_members);
        let dropped: Vec<_> = probe
            .candidates
            .iter()
            .copied()
            .filter(|change| !candidates.contains(change))
            .collect();
        let role = attempt_roles(&baseline, &probe.plan.changes, candidates, &dropped);
        Ok(self
            .lockstep
            .releases(&lock, &locked_parties(&lock, parties), role))
    }

    /// Widens and seeds `candidates` together and resolves them in one step, also releasing the
    /// locked nodes `released` names so they may move wherever the candidates need them.
    ///
    /// A step that breaks the acceptance rule reports the culprits of the violations
    /// `culprit_drop` selects.
    async fn resolve_widened_group(
        &self,
        probe: &WidenProbe<'_>,
        candidates: &[&Change],
        released: &[PackageKey],
        culprit_drop: CulpritDrop,
        owned: &mut ProjectMutationState,
    ) -> Result<GroupResolve> {
        let baseline =
            ResolveBaseline::capture(&read_lock(probe.project)?, &probe.project.generated_members);
        let mut edited = 0;
        for change in candidates {
            let rewrite = widen_and_follow(
                &probe.project.root,
                change,
                probe.followers,
                probe.rewrite,
                owned_writer(probe.project, probe.journal, owned),
            )?;
            edited += usize::from(!rewrite.modified.is_empty());
        }
        tracing::debug!(
            candidates = candidates.len(),
            edited,
            companions = candidates.len() - edited,
            "cargo joint widen seed"
        );
        let lock_path = probe.project.root.join("Cargo.lock");
        let lock_text = std::fs::read_to_string(&lock_path)?;
        let before = CargoLock::parse(&lock_text)?;
        let mut identities = BTreeSet::new();
        let moves: Vec<_> = candidates
            .iter()
            .filter(|change| {
                current_selector(&before, change).is_some()
                    && !before.has_crates_io_package(&change.package.name, change.to.as_str())
                    && identities.insert(rejection_key(change))
            })
            .map(|change| PlannedNodeMove {
                name: change.package.name.clone(),
                from: change.from.to_string(),
                to: change.to.to_string(),
            })
            .collect();
        if !moves.is_empty() {
            let Some(seeded) = rewrite_planned_nodes(&lock_text, &moves) else {
                return Ok(GroupResolve::Discarded);
            };
            probe.journal.validate_project(&probe.project.root)?;
            owned.write_owned(Utf8Path::new("Cargo.lock"), seeded.as_bytes())?;
        }
        probe.journal.validate_project(&probe.project.root)?;
        if let Some(observer) = probe.observer {
            observer.resolver_started(candidates.first().copied());
        }
        // A metadata resolve keeps every locked version its requirements admit, so a blocker the
        // candidates conflict with is released by name first.
        if !released.is_empty() {
            let unlocked = run_cargo(
                owned,
                self.commands(probe.journal)
                    .update_unlocking(probe.project, released),
            )
            .await?;
            probe.journal.validate_project(&probe.project.root)?;
            match unlocked {
                Ok(()) => {}
                Err(err) if seed_resolver_rejection(&err) => {
                    return Ok(GroupResolve::refused(&err, None));
                }
                Err(err) => return Err(err),
            }
        }
        let resolved =
            run_cargo(owned, self.commands(probe.journal).metadata(probe.project)).await?;
        // Topology failure forbids any rejected-path restoration through another writer's files.
        probe.journal.validate_project(&probe.project.root)?;
        let graph = match resolved {
            Ok(graph) => graph,
            Err(err) if seed_resolver_rejection(&err) => {
                return Ok(GroupResolve::refused(&err, None));
            }
            Err(err) => return Err(err),
        };
        let pinned = self
            .pin_overshoots_back(probe.scope(), &baseline, candidates, graph, owned)
            .await?;
        // The first candidate still short drops alone, while the rest resolve again without it.
        if let Some((change, error)) = pinned.refused.first() {
            return Ok(GroupResolve::refused(error, Some(change)));
        }
        let graph = pinned.graph;
        // No follower edit follows this call: the graph and lock describe the retained manifests.
        let lock = read_lock(probe.project)?;
        if seed_has_drive_by(&before, &lock, &moves) {
            tracing::debug!("cargo joint widen moved a seeded package to an unplanned version");
            return Ok(GroupResolve::Discarded);
        }
        let landed = WidenEvidence {
            versions: lock.crates_io_locked_versions(),
            graph: Some(graph),
        };
        Ok(culprit_drop.judged(probe.violations(&baseline, &lock), landed))
    }

    /// Lands `change`, whose own step split a declared crate, together with the planned moves
    /// that heal the split, as one atomic step.
    ///
    /// The partners are the planned, unreached moves of the split crate itself and of the
    /// requirers still binding its old line; a step that splits again names further partners.
    /// Each round adds at least one planned change to the coalition, so the plan's size bounds
    /// the rounds.
    /// The step releases `released` too, the blockers `change`'s own step had to release.
    /// It is kept only when every partner reaches its exact target and the step keeps the
    /// [acceptance rule](acceptance); otherwise the files are restored byte for byte.
    async fn complete_split(
        &self,
        probe: &WidenProbe<'_>,
        change: &Change,
        heal: SplitHeal,
        released: &[PackageKey],
        owned: &mut ProjectMutationState,
    ) -> Result<SplitCompletion> {
        let start = journaled_state(probe.project, probe.journal)?;
        let completion_key = |coalition: &[&Change]| CompletionKey {
            root: probe.project.root.clone(),
            state: start,
            coalition: coalition
                .iter()
                .map(|change| rejection_key(change))
                .collect(),
            protected: probe
                .protected
                .iter()
                .map(|change| rejection_key(change))
                .collect(),
            rewrite: probe.rewrite,
            released: released
                .iter()
                .map(|node| (node.name.clone(), node.version.clone()))
                .collect(),
        };
        let mut coalition = vec![change];
        let mut split = heal;
        let mut tried = Vec::new();
        for _ in 0..probe.plan.changes.len() {
            let partners = split_partners(
                &probe.plan.changes,
                &read_lock(probe.project)?,
                &split,
                &coalition,
            );
            if partners.is_empty() {
                break;
            }
            coalition.extend(partners);
            let key = completion_key(&coalition);
            if self.completion_failed(&key) {
                break;
            }
            tried.push(key);
            let owners: Vec<&Change> = coalition.iter().chain(probe.protected).copied().collect();
            let checkpoint = widen_checkpoint(probe.project, owned, &owners, probe.followers)?;
            let outcome = self
                .resolve_widened_group(probe, &coalition, released, CulpritDrop::First, owned)
                .await?;
            tracing::debug!(
                change = ?rejection_key(change),
                coalition = ?coalition.iter().map(|change| rejection_key(change)).collect::<Vec<_>>(),
                landed = matches!(outcome, GroupResolve::Resolved(_)),
                "cargo split completion attempt"
            );
            match outcome {
                GroupResolve::Resolved(evidence)
                    if coalition
                        .iter()
                        .chain(probe.protected)
                        .all(|change| evidence.reached(change)) =>
                {
                    return Ok(SplitCompletion::Landed(evidence));
                }
                GroupResolve::Violated { violation, .. } => {
                    restore_checkpoint(probe.project, probe.journal, owned, &checkpoint)?;
                    let Some(next) = violation.heal() else {
                        break;
                    };
                    split = next;
                }
                // The refusal reaches the refused member's held row, which a repeat skipped at
                // any coalition this completion tried could not report again, so none of them
                // is remembered as failed.
                GroupResolve::Refused {
                    short: Some(short), ..
                } => {
                    restore_checkpoint(probe.project, probe.journal, owned, &checkpoint)?;
                    return Ok(SplitCompletion::Refused(Some(short)));
                }
                GroupResolve::Resolved(_)
                | GroupResolve::Refused { .. }
                | GroupResolve::Discarded => {
                    restore_checkpoint(probe.project, probe.journal, owned, &checkpoint)?;
                    break;
                }
            }
        }
        if coalition.len() == 1 {
            return Ok(SplitCompletion::Unhealable);
        }
        self.failed_completions.lock().extend(tried);
        Ok(SplitCompletion::Refused(None))
    }

    /// Whether a completion of the same coalition from the same files already failed in this
    /// resolve.
    fn completion_failed(&self, key: &CompletionKey) -> bool {
        self.failed_completions.lock().contains(key)
    }

    async fn tentative_widen_logged(
        &self,
        probe: WidenProbe<'_>,
        change: &Change,
        rejections: &mut PinRejections,
        memo_stats: &mut MemoStats,
        owned: &mut ProjectMutationState,
    ) -> Result<TentativeWiden> {
        let changes = [change];
        let memo_attempt = MemoAttempt {
            project: probe.project,
            plan: &probe.plan.changes,
            operation: MemoOperation::Widen,
            metadata_mode: probe.metadata_mode(),
            changes: &changes,
            followers: probe.followers,
            journal: probe.journal,
        };
        let key = self.rejection_memo_key(&memo_attempt)?;
        let fingerprint = widen_fingerprint(probe.project, probe.journal)?;
        let recalled = self.recall_rejection(&memo_attempt, key.as_ref(), memo_stats)?;
        let memo_hit = recalled.is_some();
        let attempt = if let Some(recalled) = recalled {
            recalled.apply(rejections);
            Ok(TentativeWiden::Rejected)
        } else {
            let owners: Vec<_> = std::iter::once(change)
                .chain(probe.protected.iter().copied())
                .collect();
            let checkpoint = widen_checkpoint(probe.project, owned, &owners, probe.followers)?;
            let mut pins = PinBatchStats::default();
            let result = self
                .tentative_widen(probe, change, &checkpoint, rejections, &mut pins, owned)
                .await;
            memo_stats.include(&pins.memo);
            if matches!(&result, Ok(TentativeWiden::Rejected)) && pins.memoizable_rejection() {
                self.remember_rejection(
                    &memo_attempt,
                    key,
                    MemoRejection {
                        effects: pins.rejection_effects,
                        heals: pins.heals,
                        ..MemoRejection::default()
                    },
                )?;
            }
            result
        };
        tracing::debug!(
            change = ?rejection_key(change),
            members = ?change.members,
            manifest_hash = fingerprint.as_ref().map(|hash| hash.manifests.as_str()),
            lock_hash = fingerprint.as_ref().map(|hash| hash.lock.as_str()),
            memo_hit,
            outcome = match &attempt {
                Ok(TentativeWiden::Unchanged) => "no-op",
                Ok(TentativeWiden::Landed(_)) => "landed",
                Ok(TentativeWiden::Rejected) => "rejected",
                Err(_) => "error",
            },
            "cargo per-change widen attempt"
        );
        attempt
    }

    /// Refuses `change`'s widen, whose step broke the [acceptance rule](acceptance) with
    /// `violation`, unless the step lands together with the planned moves that heal its split.
    #[expect(
        clippy::too_many_arguments,
        reason = "the copyable read-only scope travels beside the mutation state it advances, \
                  which is a separate `&mut` so the scope stays `Copy`"
    )]
    async fn settle_widen_violation(
        &self,
        probe: &WidenProbe<'_>,
        change: &Change,
        violation: &Violation,
        checkpoint: &ProjectMutationJournal,
        rejections: &mut PinRejections,
        stats: &mut PinBatchStats,
        owned: &mut ProjectMutationState,
    ) -> Result<TentativeWiden> {
        tracing::debug!(
            change = ?rejection_key(change),
            %violation,
            "cargo per-change widen broke the acceptance rule"
        );
        self.note_refusal_constraints(
            &probe.project.root,
            change,
            violation.planned_constraint(change).map(str::to_owned),
        );
        let reach = if violation.overshoots(change) {
            TargetReach::Overshot
        } else {
            TargetReach::Unknown
        };
        let detail = RejectionDetail::violation(violation.to_string(), reach);
        let effect = RejectionEffect {
            key: rejection_key(change),
            detail,
        };
        MemoRejection {
            effects: vec![effect.clone()],
            ..MemoRejection::default()
        }
        .apply(rejections);
        stats.rejection_effects.push(effect);
        restore_checkpoint(probe.project, probe.journal, owned, checkpoint)?;
        let heal = violation.heal();
        let completion = match heal.clone() {
            Some(heal) => self.complete_split(probe, change, heal, &[], owned).await?,
            None => SplitCompletion::Refused(None),
        };
        // A refused coalition member keeps Cargo's refusal, below this change's own split.
        if let SplitCompletion::Refused(Some(short)) = &completion {
            short.record(rejections);
        }
        match (completion, heal) {
            (SplitCompletion::Landed(evidence), _) => {
                return Ok(TentativeWiden::Landed(evidence));
            }
            // A split refuses the step under every plan, and only a planned move can heal
            // it, so the refusal stands wherever the plan carries none.
            (SplitCompletion::Unhealable, Some(heal)) => {
                stats.record_rejection(true);
                stats.heals.push(heal);
            }
            // Any other verdict depends on the plan, which the memo key omits.
            (SplitCompletion::Unhealable | SplitCompletion::Refused(_), _) => {
                stats.memo_disqualified = true;
            }
        }
        Ok(TentativeWiden::Rejected)
    }

    async fn tentative_widen(
        &self,
        probe: WidenProbe<'_>,
        change: &Change,
        checkpoint: &ProjectMutationJournal,
        rejections: &mut PinRejections,
        stats: &mut PinBatchStats,
        owned: &mut ProjectMutationState,
    ) -> Result<TentativeWiden> {
        probe.journal.validate_project(&probe.project.root)?;
        let baseline =
            ResolveBaseline::capture(&read_lock(probe.project)?, &probe.project.generated_members);
        if widen_and_follow(
            &probe.project.root,
            change,
            probe.followers,
            probe.rewrite,
            owned_writer(probe.project, probe.journal, owned),
        )?
        .modified
        .is_empty()
        {
            return Ok(TentativeWiden::Unchanged);
        }
        self.pin_batch_recorded(
            probe.scope(),
            std::slice::from_ref(change),
            rejections,
            stats,
            owned,
        )
        .await?;
        // Metadata may land a fork that a precise pin could not express.
        // A candidate rejection retains Cargo's own explanation and restores the tentative widen.
        let landed_graph = if probe.metadata_mode() == MemoMetadataMode::Resolve {
            probe.journal.validate_project(&probe.project.root)?;
            let resolved = self
                .metadata_with_observer(probe.project, probe.observer, probe.journal, owned)
                .await?;
            probe.journal.validate_project(&probe.project.root)?;
            match resolved {
                // An overshoot is pinned back first, so the step is judged once, against the lock
                // it started from.
                Ok(graph) => {
                    let pinned = self
                        .pin_overshoots_back(probe.scope(), &baseline, &[change], graph, owned)
                        .await?;
                    // A pin back can move another declaration that only this plan authorizes, so
                    // a repaired step's verdict depends on the plan, which the memo key omits.
                    stats.memo_disqualified |= pinned.ran;
                    if let Some((_, error)) = pinned.refused.first() {
                        stats.record_refusal(change, error, rejections);
                        restore_checkpoint(probe.project, probe.journal, owned, checkpoint)?;
                        return Ok(TentativeWiden::Rejected);
                    }
                    Some(pinned.graph)
                }
                Err(err) if err.is_tool_spawn_failure() || err.is_local_environment_failure() => {
                    stats.memo_disqualified = true;
                    return Err(err);
                }
                Err(err) => {
                    stats.record_refusal(change, &err, rejections);
                    restore_checkpoint(probe.project, probe.journal, owned, checkpoint)?;
                    return Ok(TentativeWiden::Rejected);
                }
            }
        } else {
            None
        };
        let lock = read_lock(probe.project)?;
        if let Some(violation) = probe.violation(&baseline, &lock) {
            return self
                .settle_widen_violation(
                    &probe, change, &violation, checkpoint, rejections, stats, owned,
                )
                .await;
        }
        let evidence = WidenEvidence {
            versions: lock.crates_io_locked_versions(),
            graph: landed_graph,
        };
        let protected_reached = probe
            .protected
            .iter()
            .all(|change| evidence.reached(change));
        if !protected_reached {
            // Displacement depends on protected obligations, not just the candidate's memo key.
            stats.memo_disqualified = true;
        }
        if evidence.reached(change) && protected_reached {
            Ok(TentativeWiden::Landed(Box::new(evidence)))
        } else {
            restore_checkpoint(probe.project, probe.journal, owned, checkpoint)?;
            Ok(TentativeWiden::Rejected)
        }
    }

    async fn pin_unwidened_protected(
        &self,
        probe: WidenProbe<'_>,
        changes: &[Change],
        rejections: &mut PinRejections,
        memo_stats: &mut MemoStats,
        owned: &mut ProjectMutationState,
    ) -> Result<Option<WidenEvidence>> {
        probe.journal.validate_project(&probe.project.root)?;
        let owners: Vec<_> = changes
            .iter()
            .chain(probe.protected.iter().copied())
            .collect();
        let checkpoint = widen_checkpoint(probe.project, owned, &owners, probe.followers)?;
        let baseline =
            ResolveBaseline::capture(&read_lock(probe.project)?, &probe.project.generated_members);
        self.pin_batch_with_memo_stats(probe.scope(), changes, rejections, memo_stats, owned)
            .await?;
        let needs_graph = owners
            .iter()
            .chain(probe.candidates)
            .any(|change| needs_member_graph(change));
        let graph = match self
            .widen_round_graph(probe.scope(), needs_graph, owned)
            .await
        {
            Ok(graph) => graph,
            Err(err) if seed_resolver_rejection(&err) => {
                restore_checkpoint(probe.project, probe.journal, owned, &checkpoint)?;
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let lock = read_lock(probe.project)?;
        let violation = probe.violation(&baseline, &lock);
        let evidence = WidenEvidence {
            versions: lock.crates_io_locked_versions(),
            graph,
        };
        if violation.is_none()
            && probe
                .protected
                .iter()
                .all(|change| evidence.reached(change))
        {
            Ok(Some(evidence))
        } else {
            restore_checkpoint(probe.project, probe.journal, owned, &checkpoint)?;
            Ok(None)
        }
    }

    /// Makes the generated projections follow the moves the pin phase landed *beyond* the plan:
    /// a planned move drags its dependents' companions to other lines (`toml 0.7 → 0.8` takes
    /// `toml_edit 0.19 → 0.22`), and following only the planned change would leave the
    /// projection demanding the companion's old line — which cargo then keeps alive as a second
    /// copy for the projection's sake alone. Every crates.io node only the generated members
    /// reach now, and did not before the mutation, is such a copy; its projection follows to
    /// the line the authored graph resolves the crate to, and one re-resolve lets cargo drop the
    /// node. A crate the authored graph no longer resolves at all is simply a stale projection
    /// line, left for the regeneration the report asks for.
    ///
    /// Both reachabilities are read from lock text, the same model on both sides: the baseline
    /// from the journal's preimage — fixed for the mutation, so a trial's rollback cannot leave a
    /// later trial judging against the state the rolled-back trial reached — and the current
    /// state from the lock on disk. Cargo is spawned only to re-resolve after a follow. Bounded
    /// because a followed companion can have companions of its own; a pass that follows nothing
    /// ends it, and so does a re-resolve that breaks the [acceptance rule](acceptance), whose
    /// follows and lock are restored.
    async fn reconcile_projections(
        &self,
        scope: PinScope<'_>,
        owned: &mut ProjectMutationState,
    ) -> Result<()> {
        let PinScope {
            project,
            plan,
            journal,
            observer,
        } = scope;
        let facts = self.generated_facts(project, observer).await?;
        if facts.members.is_empty() {
            return Ok(());
        }
        let (authored_ids, generated_ids) = (&facts.authored_identities, &facts.identities);
        let stale_before = journal_preimage_lock(journal)?
            .map(|lock| lock.reached_only_via(authored_ids, generated_ids))
            .unwrap_or_default();
        for _ in 0..4 {
            let lock = read_lock(project)?;
            let baseline = ResolveBaseline::capture(&lock, &project.generated_members);
            let snapshot = widen_checkpoint(project, owned, &[], &facts.members)?;
            let authored = lock.authored_crates_io_versions(authored_ids, generated_ids);
            let mut followed = false;
            for (name, retained) in lock.reached_only_via(authored_ids, generated_ids) {
                if stale_before.contains(&(name.clone(), retained.clone())) {
                    continue;
                }
                let Some(target) = authored
                    .get(&name)
                    .and_then(|versions| companion_target(versions, &retained))
                else {
                    continue;
                };
                journal.validate_project(&project.root)?;
                followed |= !manifest::follow_constraint_checked(
                    &project.root,
                    &facts.members,
                    &name,
                    &retained,
                    target,
                    owned_writer(project, journal, owned),
                )?
                .modified
                .is_empty();
            }
            if !followed {
                return Ok(());
            }
            // The re-resolve that lets cargo drop the node the projection no longer demands.
            journal.validate_project(&project.root)?;
            if let Some(observer) = observer {
                observer.resolver_started(None);
            }
            run_cargo(owned, self.commands(journal).resolve(project)).await??;
            journal.validate_project(&project.root)?;
            let after = read_lock(project)?;
            if let Some(violation) = baseline.violation(&after, &project.generated_members, plan) {
                tracing::debug!(
                    %violation,
                    "restoring a projection follow that broke the acceptance rule"
                );
                restore_checkpoint(project, journal, owned, &snapshot)?;
                return Ok(());
            }
        }
        Ok(())
    }

    /// Lands the co-planned changes the per-package pin passes could not: a family whose members'
    /// requirements only admit each other's *source* era (icu's `~2.3.0` tilde web between
    /// libraries and their data crates) rejects every single-package `--precise` step no matter
    /// the order — each step leaves a sibling's requirement unsatisfied. Seeding the staged lock
    /// with every still-short rejected change at its target and running one unlocked resolve
    /// reconciles the family as a unit: the resolver refills each seeded node's dependencies and
    /// checksum from its real manifest, resolves era-mates the seeds newly require, and drops
    /// nodes only the source era referenced.
    ///
    /// The attempt is strictly additive to the pin passes and all-or-nothing. It runs only over
    /// changes already rejected and still short of their target, needs at least two of them (a
    /// lone rejection was already expressed exactly by its pin), abstains rather than seed a
    /// partial group, and restores the pre-attempt lock byte-for-byte unless *every* seeded
    /// member landed at its exact target — a partially-landed reconcile left some member's
    /// unanchored slot to the live index's preference, and keeping that would be a silent
    /// drive-by move. The seed is restored, too, when the reconcile breaks the
    /// [acceptance rule](acceptance). A restored group's members keep their recorded per-pin
    /// rejections.
    async fn land_rejected_group_atomically(
        &self,
        context: PinScope<'_>,
        plan: &Plan,
        rejections: &mut PinRejections,
        memo_stats: &mut MemoStats,
        owned: &mut ProjectMutationState,
    ) -> Result<()> {
        if rejections.is_empty() {
            return Ok(());
        }
        let PinScope {
            project,
            journal,
            observer,
            ..
        } = context;
        let lock = read_lock(project)?;
        let mut moves: Vec<PlannedNodeMove> = Vec::new();
        let mut keys: Vec<(String, String, String)> = Vec::new();
        for change in &plan.changes {
            let key = rejection_key(change);
            // A stale rejection whose change a later pin pass still landed keeps its map entry;
            // membership here is decided by the lock, not the map.
            if !rejections.contains_key(&key)
                || keys.contains(&key)
                || !lock.has_crates_io_package(&change.package.name, change.from.as_str())
                || lock.has_crates_io_package(&change.package.name, change.to.as_str())
            {
                continue;
            }
            moves.push(PlannedNodeMove {
                name: change.package.name.clone(),
                from: change.from.as_str().to_string(),
                to: change.to.as_str().to_string(),
            });
            keys.push(key);
        }
        if moves.len() < 2 {
            return Ok(());
        }
        tracing::debug!(
            group = moves.len(),
            "seeding rejected co-planned changes for one atomic reconcile"
        );
        let mut stats = PinBatchStats::default();
        let obligations: Vec<_> = plan
            .changes
            .iter()
            .filter(|change| keys.contains(&rejection_key(change)))
            .collect();
        let seeded = self
            .seed_resolve(
                project,
                SeedGroup {
                    moves: &moves,
                    changes: &obligations,
                    plan,
                    release_lockstep: true,
                },
                journal,
                owned,
                observer.zip(
                    plan.changes
                        .iter()
                        .find(|change| keys.contains(&rejection_key(change))),
                ),
                &mut stats,
            )
            .await;
        memo_stats.include(&stats.memo);
        let Some(seeded) = seeded?.into_landed() else {
            return Ok(());
        };
        // All-or-nothing: the seed removed every `from` node, so a member the reconcile did NOT
        // land at its target has an unanchored slot the resolver filled from the live index —
        // possibly with a version fresher than the member started at, which later rounds cannot
        // always mature back down (the only in-range candidate may be the still-fresh original).
        // Keeping a partial landing would trade the group's progress for a silent drive-by
        // upgrade; restoring keeps the spec's "verify every planned target landed" contract, and
        // each member then still holds the per-pin rejection cargo explained.
        // A member another move superseded left no slot to fill.
        let versions = seeded.after.crates_io_locked_versions();
        if obligations.iter().all(|change| reached(&versions, change)) {
            for key in &keys {
                rejections.remove(key);
            }
        } else {
            restore_checkpoint(project, journal, owned, &seeded.snapshot)?;
        }
        Ok(())
    }

    /// Seeds one group and restores its snapshot on resolver or environment failure, or when the
    /// resolve breaks the [acceptance rule](acceptance) against the lock before the seed.
    async fn seed_resolve(
        &self,
        project: &Project,
        group: SeedGroup<'_>,
        journal: &ProjectMutationJournal,
        owned: &mut ProjectMutationState,
        notification: Option<(&dyn ApplyObserver, &Change)>,
        stats: &mut PinBatchStats,
    ) -> Result<SeedOutcome> {
        let moves = group.moves;
        let lock_text = std::fs::read_to_string(project.root.join("Cargo.lock"))?;
        let before = CargoLock::parse(&lock_text)?;
        let baseline = ResolveBaseline::capture(&before, &project.generated_members);
        let Some(seeded) = rewrite_planned_nodes(&lock_text, moves) else {
            return Ok(SeedOutcome::Refused);
        };
        // The generated projections follow the seeded moves as they follow a pin: a projection
        // still demanding a seeded node's old version would reject the joint resolve for the
        // projection's sake.
        // Captured with the lock, restored with it.
        let followers = self.pin_followers(project).await?;
        let memo_attempt = MemoAttempt {
            project,
            plan: &group.plan.changes,
            operation: group.memo_operation(),
            metadata_mode: MemoMetadataMode::Resolve,
            changes: group.changes,
            followers: &followers,
            journal,
        };
        let key = self.rejection_memo_key(&memo_attempt)?;
        if self
            .recall_rejection(&memo_attempt, key.as_ref(), &mut stats.memo)?
            .is_some()
        {
            stats.resolver_rejected = true;
            return Ok(SeedOutcome::Refused);
        }
        let snapshot = widen_checkpoint(project, owned, &[], &followers)?;
        let role = attempt_roles(&baseline, &group.plan.changes, group.changes, &[]);
        let mut released = Released::default();
        let resolved = loop {
            write_seed(project, journal, owned, moves, &followers, &seeded)?;
            stats.seeded += moves.len();
            stats.resolves += 1;
            if let Some((observer, change)) = notification {
                observer.resolver_started(Some(change));
            }
            let resolved = self
                .resolve_releasing(project, &released, journal, owned)
                .await?;
            let Err(err) = resolved else {
                break Ok(());
            };
            if !group.release_lockstep || !seed_resolver_rejection(&err) {
                break Err(err);
            }
            let parties = rejection_parties(&err);
            // Which family members may be released depends on the plan, which the memo key
            // omits, so a refusal naming a family is not remembered.
            if self.names_lockstep_family(&before, &parties) {
                stats.memo_disqualified = true;
            }
            let refused = locked_parties(&before, &parties);
            if !released.grow(self.lockstep.releases(&before, &refused, &role)) {
                break Err(err);
            }
            tracing::debug!(
                group = moves.len(),
                released = ?released.nodes(),
                "retrying a cargo seed with its lockstep family released"
            );
            restore_checkpoint(project, journal, owned, &snapshot)?;
        };
        match resolved {
            Ok(()) => {
                let after = read_lock(project)?;
                if let Some(violation) =
                    baseline.violation(&after, &project.generated_members, group.plan)
                {
                    tracing::debug!(
                        group = moves.len(),
                        %violation,
                        "restoring a cargo seed that broke the acceptance rule"
                    );
                    // The verdict depends on the plan, which the memo key omits.
                    stats.memo_disqualified = true;
                    restore_checkpoint(project, journal, owned, &snapshot)?;
                    return Ok(SeedOutcome::Violated(violation));
                }
                replay_seeded_follows(
                    project, journal, owned, &snapshot, &followers, moves, &after,
                )?;
                Ok(SeedOutcome::Landed(SeededResolve {
                    before,
                    after,
                    snapshot,
                }))
            }
            Err(err) => {
                stats.record_rejection(memoizable_resolver_rejection(&err));
                restore_checkpoint(project, journal, owned, &snapshot)?;
                if seed_resolver_rejection(&err) {
                    if stats.memoizable_rejection() {
                        self.remember_rejection(&memo_attempt, key, MemoRejection::default())?;
                    }
                    // A group rejection cannot explain any one candidate's refusal.
                    Ok(SeedOutcome::Refused)
                } else {
                    Err(err)
                }
            }
        }
    }

    /// Applies all `changes` as one logical unit, driving each to its exact target.
    ///
    /// A seed expresses all targets beside one unlocked resolve, avoiding one process per crate.
    /// Seeded slots must stay at their original or requested version; other movement is reported.
    /// Failed groups split deterministically until a single change needs the precise-pin loop.
    /// Successful seeds send only their unlanded changes to that loop.
    /// Resolver rejections remain non-fatal held candidates the final diff reports; local
    /// environment failures and interruptions abort without bisection.
    #[cfg(all(test, unix))]
    async fn pin_batch(
        &self,
        project: &Project,
        changes: &[Change],
        journal: &ProjectMutationJournal,
        observer: Option<&dyn ApplyObserver>,
        rejections: &mut PinRejections,
    ) -> Result<()> {
        // Like an apply, the batch starts from the prepared state.
        let mut owned = journal.state_for(journal)?;
        let scope = PinScope {
            project,
            plan: &Plan {
                changes: changes.to_vec(),
                ..Plan::default()
            },
            journal,
            observer,
        };
        self.pin_batch_recorded(
            scope,
            changes,
            rejections,
            &mut PinBatchStats::default(),
            &mut owned,
        )
        .await
    }

    async fn pin_batch_recorded(
        &self,
        scope: PinScope<'_>,
        changes: &[Change],
        rejections: &mut PinRejections,
        stats: &mut PinBatchStats,
        owned: &mut ProjectMutationState,
    ) -> Result<()> {
        // Direct workspace members can emit sibling changes sharing `(package, from, to)`;
        // those are one lock move and one resolver operation.
        let mut sorted = changes.to_vec();
        sorted.sort_by(|a, b| {
            a.package
                .name
                .cmp(&b.package.name)
                .then_with(|| a.package.registry.cmp(&b.package.registry))
                .then_with(|| a.from.as_str().cmp(b.from.as_str()))
                .then_with(|| a.to.as_str().cmp(b.to.as_str()))
        });
        let mut obligations: Vec<Change> = Vec::new();
        for change in sorted {
            if let Some(previous) = obligations.last_mut()
                && previous.package == change.package
                && previous.from == change.from
                && previous.to == change.to
            {
                previous.members.extend(change.members);
                previous
                    .members
                    .sort_by(|a, b| (&a.name, &a.path).cmp(&(&b.name, &b.path)));
                previous.members.dedup();
                previous.direct |= change.direct;
            } else {
                obligations.push(change);
            }
        }
        let worklist: Vec<_> = obligations.iter().collect();
        let result = self
            .pin_fixed_point(scope, &worklist, rejections, stats, owned)
            .await;
        tracing::debug!(
            resolves = stats.resolves,
            seeded = stats.seeded,
            landed = stats.landed,
            bisected = stats.bisected,
            per_crate = stats.per_crate,
            memo_hits = stats.memo.hits,
            memo_misses = stats.memo.misses,
            "cargo pin batch finished"
        );
        result
    }

    async fn pin_batch_with_memo_stats(
        &self,
        scope: PinScope<'_>,
        changes: &[Change],
        rejections: &mut PinRejections,
        memo_stats: &mut MemoStats,
        owned: &mut ProjectMutationState,
    ) -> Result<()> {
        let mut stats = PinBatchStats::default();
        let result = self
            .pin_batch_recorded(scope, changes, rejections, &mut stats, owned)
            .await;
        memo_stats.include(&stats.memo);
        result
    }

    async fn pin_fixed_point(
        &self,
        scope: PinScope<'_>,
        worklist: &[&Change],
        rejections: &mut PinRejections,
        stats: &mut PinBatchStats,
        owned: &mut ProjectMutationState,
    ) -> Result<()> {
        // A target the first pass left unlanded can land once a later pin moved what held it.
        // Revisit only targets still needing a pin, retaining the original cycle and pass bounds.
        let mut seen = BTreeSet::new();
        for _ in 0..worklist.len().saturating_add(1) {
            let before = read_lock(scope.project)?.locked_slots();
            if !seen.insert(before.clone()) {
                break;
            }
            self.pin_seeded_worklist(scope, worklist, rejections, stats, owned)
                .await?;
            if read_lock(scope.project)?.locked_slots() == before {
                break;
            }
        }
        Ok(())
    }

    async fn pin_seeded_worklist(
        &self,
        scope: PinScope<'_>,
        worklist: &[&Change],
        rejections: &mut PinRejections,
        stats: &mut PinBatchStats,
        owned: &mut ProjectMutationState,
    ) -> Result<()> {
        let PinScope {
            project,
            plan,
            journal,
            observer,
        } = scope;
        let pass = PinPass {
            scope,
            batch: worklist,
        };
        let mut groups = vec![worklist.to_vec()];
        while let Some(group) = groups.pop() {
            let text = std::fs::read_to_string(project.root.join("Cargo.lock"))?;
            let lock = CargoLock::parse(&text)?;
            let (refused, mut unlanded): (Vec<&Change>, Vec<&Change>) = group
                .iter()
                .copied()
                .filter(|change| stats.pin_selector(&lock, &text, change).is_some())
                .partition(|change| self.was_refused_alone(change));
            if !refused.is_empty() {
                self.pin_individually(pass, &refused, rejections, stats, owned)
                    .await?;
            }
            if unlanded.is_empty() {
                continue;
            }
            let moves = seed_moves(&read_lock(project)?, &unlanded);
            // Seeding an already present target would create duplicate lock blocks, and a precise
            // pin can still converge the original source copy into that target.
            // A lone change gains nothing from a seed either: the precise pin is one resolve too,
            // and only it records cargo's explanation when the change is refused.
            if let [lone] = unlanded.as_slice() {
                self.pin_alone(pass, lone, rejections, stats, owned).await?;
                continue;
            }
            if moves.is_empty() {
                self.pin_individually(pass, &unlanded, rejections, stats, owned)
                    .await?;
                continue;
            }
            let notification = observer.zip(unlanded.first().copied());
            let seeded = match self
                .seed_resolve(
                    project,
                    SeedGroup {
                        moves: &moves,
                        changes: &unlanded,
                        plan,
                        release_lockstep: false,
                    },
                    journal,
                    owned,
                    notification,
                    stats,
                )
                .await?
            {
                SeedOutcome::Landed(seeded) => Some(seeded),
                // The changes the violation names go on alone, and the rest seed again together,
                // instead of halving a large group until the culprit is alone.
                SeedOutcome::Violated(violation) => {
                    if let Some(CulpritSplit { named, rest }) = violation.split_culprits(&unlanded)
                    {
                        stats.bisected += 1;
                        groups.push(rest);
                        groups.extend(named.into_iter().map(|change| vec![change]));
                        continue;
                    }
                    None
                }
                SeedOutcome::Refused => {
                    if self
                        .undo_graph_breaking_pin(scope, rejections, stats, owned)
                        .await?
                    {
                        groups.push(unlanded);
                        continue;
                    }
                    None
                }
            };
            if let Some(seeded) = seeded {
                if seed_has_drive_by(&seeded.before, &seeded.after, &moves) {
                    tracing::debug!(group = moves.len(), "restoring cargo seed after a drive-by");
                    restore_checkpoint(project, journal, owned, &seeded.snapshot)?;
                } else {
                    stats.unproven = None;
                    let leftovers: Vec<&Change> = unlanded
                        .iter()
                        .copied()
                        .filter(|change| current_selector(&seeded.after, change).is_some())
                        .collect();
                    stats.landed += unlanded.len() - leftovers.len();
                    self.pin_individually(pass, &leftovers, rejections, stats, owned)
                        .await?;
                    continue;
                }
            }
            stats.bisected += 1;
            let right = unlanded.split_off(unlanded.len() / 2);
            groups.push(right);
            groups.push(unlanded);
        }
        Ok(())
    }

    /// Pins one change precisely and remembers it when it does not land, so later batches keep it
    /// out of their seeds.
    async fn pin_alone(
        &self,
        pass: PinPass<'_>,
        change: &Change,
        rejections: &mut PinRejections,
        stats: &mut PinBatchStats,
        owned: &mut ProjectMutationState,
    ) -> Result<()> {
        self.pin_individually(pass, &[change], rejections, stats, owned)
            .await?;
        if current_selector(&read_lock(pass.scope.project)?, change).is_some() {
            self.refused_alone.lock().insert(rejection_key(change));
        }
        Ok(())
    }

    fn was_refused_alone(&self, change: &Change) -> bool {
        self.refused_alone.lock().contains(&rejection_key(change))
    }

    /// Preserves the precise-pin fixed point for failed leaves and successful-seed leftovers.
    ///
    /// Each command can move or remove another planned node, so every pass re-reads the lock and
    /// uses [`current_selector`] to address the original or unique off-target version.
    /// A pin Cargo refuses because another locked node stands in the way is retried with that node
    /// unlocked (see [`pin_unlocking_blockers`](Self::pin_unlocking_blockers)).
    async fn pin_individually(
        &self,
        pass: PinPass<'_>,
        worklist: &[&Change],
        rejections: &mut PinRejections,
        stats: &mut PinBatchStats,
        owned: &mut ProjectMutationState,
    ) -> Result<()> {
        let PinScope {
            project,
            journal,
            observer,
            ..
        } = pass.scope;
        let mut seen = BTreeSet::new();
        for _ in 0..worklist.len().saturating_add(1) {
            let before = read_lock(project)?.locked_slots();
            if !seen.insert(before.clone()) {
                break;
            }
            let mut attempted = false;
            let mut remaining: VecDeque<&Change> = worklist.iter().copied().collect();
            while let Some(change) = remaining.pop_front() {
                let before = std::fs::read_to_string(project.root.join("Cargo.lock"))?;
                let lock = CargoLock::parse(&before)?;
                let Some(current) = stats.pin_selector(&lock, &before, change) else {
                    continue;
                };
                attempted = true;
                journal.validate_project(&project.root)?;
                let followers = self.pin_followers(project).await?;
                let changes = [change];
                let memo_attempt = MemoAttempt {
                    project,
                    plan: &pass.scope.plan.changes,
                    operation: MemoOperation::Precise,
                    metadata_mode: MemoMetadataMode::Skip,
                    changes: &changes,
                    followers: &followers,
                    journal,
                };
                let key = self.rejection_memo_key(&memo_attempt)?;
                let fingerprint = widen_fingerprint(project, journal)?;
                if let Some(rejection) =
                    self.recall_rejection(&memo_attempt, key.as_ref(), &mut stats.memo)?
                {
                    stats.record_effects(&rejection, rejections);
                    stats.resolver_rejected = true;
                    log_pin_attempt(change, fingerprint.as_ref(), true, "rejected");
                    continue;
                }
                if let Some(observer) = observer {
                    observer.resolver_started(Some(change));
                }
                stats.resolves += 1;
                stats.per_crate += 1;
                let updated = self
                    .update_precise(pass.scope, change, &current, owned, &mut stats.memo)
                    .await;
                let validated = journal.validate_project(&project.root);
                stats.memo_disqualified |= updated.is_err() || validated.is_err();
                let outcome = pin_outcome_label(&validated, &updated);
                log_pin_attempt(change, fingerprint.as_ref(), false, outcome);
                validated?;
                match updated? {
                    PrecisePinOutcome::Completed => stats.accept_pin(project, change, before)?,
                    PrecisePinOutcome::Rejected {
                        detail,
                        resolver_rejection,
                        parties,
                        split,
                    } => {
                        // A refusal counts against the candidate only in a graph that resolves
                        // without it.
                        if resolver_rejection
                            && self
                                .undo_graph_breaking_pin(pass.scope, rejections, stats, owned)
                                .await?
                        {
                            remaining.push_front(change);
                            continue;
                        }
                        let refused = RefusedPin {
                            change,
                            current: &current,
                            detail,
                            resolver_rejection,
                            parties,
                            split,
                        };
                        if let Some(rejection) = self
                            .settle_refused_pin(pass, refused, rejections, stats, owned)
                            .await?
                        {
                            self.remember_rejection(&memo_attempt, key, rejection)?;
                        }
                    }
                }
            }
            let after = read_lock(project)?.locked_slots();
            if !attempted || after == before {
                break;
            }
        }
        Ok(())
    }

    /// Undoes the batch's latest pin when the resolver refuses the lock it wrote and accepts the
    /// lock it started from, holding that pin for the refusal, and returns whether it did.
    ///
    /// Without both answers nothing shows that the pin is the cause, and its lock stays.
    async fn undo_graph_breaking_pin(
        &self,
        scope: PinScope<'_>,
        rejections: &mut PinRejections,
        stats: &mut PinBatchStats,
        owned: &mut ProjectMutationState,
    ) -> Result<bool> {
        let PinScope {
            project, journal, ..
        } = scope;
        let Some(UnprovenPin { change, before }) = stats.unproven.take() else {
            return Ok(false);
        };
        let Err(refusal) = self.read_locked(scope, stats).await? else {
            return Ok(false);
        };
        if !memoizable_resolver_rejection(&refusal) {
            return Ok(false);
        }
        let written = checkpoint(project, owned, [Utf8PathBuf::from("Cargo.lock")])?;
        journal.validate_project(&project.root)?;
        owned.write_owned(Utf8Path::new("Cargo.lock"), before.as_bytes())?;
        if self.read_locked(scope, stats).await?.is_err() {
            restore_checkpoint(project, journal, owned, &written)?;
            return Ok(false);
        }
        tracing::debug!(
            change = ?rejection_key(&change),
            "undid a cargo pin whose lock does not resolve"
        );
        stats.record_refusal(&change, &refusal, rejections);
        stats.graph_breaking.insert(rejection_key(&change), before);
        Ok(true)
    }

    /// Reads the graph of the lock as it stands and returns whether Cargo accepted the lock, with
    /// its refusal otherwise.
    ///
    /// # Errors
    ///
    /// Returns the failure of a read that a broken local environment stopped.
    async fn read_locked(
        &self,
        scope: PinScope<'_>,
        stats: &mut PinBatchStats,
    ) -> Result<Result<()>> {
        let PinScope {
            project,
            journal,
            observer,
            ..
        } = scope;
        journal.validate_project(&project.root)?;
        if let Some(observer) = observer {
            observer.resolver_started(None);
        }
        stats.resolves += 1;
        match self.locked_reader().graph(project).await {
            Err(err) if err.is_local_environment_failure() => Err(err),
            read => Ok(read.map(|_| ())),
        }
    }

    /// Lands a refused pin by releasing its blockers, or records Cargo's refusal for the candidate's
    /// held row and returns it when the outcome is reusable, for the rejection memo.
    async fn settle_refused_pin(
        &self,
        pass: PinPass<'_>,
        refused: RefusedPin<'_>,
        rejections: &mut PinRejections,
        stats: &mut PinBatchStats,
        owned: &mut ProjectMutationState,
    ) -> Result<Option<MemoRejection>> {
        let unlocking = self
            .pin_unlocking_blockers(pass, &refused, stats, owned)
            .await?;
        let (split, violation) = match unlocking {
            Unlocking::Landed => return Ok(None),
            Unlocking::Refused {
                split: Some(split),
                violation,
            } => (Some(split), violation),
            Unlocking::Refused {
                split: None,
                violation,
            } => (refused.split.clone().map(unreleased_split), violation),
            Unlocking::NothingToRelease => (refused.split.clone().map(unreleased_split), None),
        };
        let mut unhealable = None;
        if let Some(UnlockedSplit { heal, released }) = split {
            let PinScope {
                project,
                plan,
                journal,
                observer,
            } = pass.scope;
            let followers = self.pin_followers(project).await?;
            // Requirements a split can heal through are widened already under `Always`, and are
            // widened here only where they do not admit the target.
            let probe = WidenProbe {
                project,
                plan,
                rewrite: RewriteMode::Auto,
                candidates: &[],
                protected: &[],
                followers: &followers,
                journal,
                observer,
            };
            match self
                .complete_split(&probe, refused.change, heal.clone(), &released, owned)
                .await?
            {
                SplitCompletion::Landed(_) => {
                    stats.unproven = None;
                    return Ok(None);
                }
                SplitCompletion::Unhealable if released.is_empty() => unhealable = Some(heal),
                // A coalition member's refusal depends on the plan, which the memo key omits,
                // and a replay of this pin would not report it again.
                SplitCompletion::Refused(Some(short)) => {
                    short.record(rejections);
                    stats.memo_disqualified = true;
                }
                SplitCompletion::Unhealable | SplitCompletion::Refused(None) => {}
            }
        }
        let RefusedPin {
            change,
            detail,
            resolver_rejection,
            ..
        } = refused;
        // An unlocking retry that resolved but broke the acceptance rule names the hold that
        // decided the pin, which Cargo's refusal of the plain pin does not.
        let effects: Vec<_> = violation
            .map(|text| RejectionDetail::violation(text, TargetReach::Unknown))
            .or(detail)
            .into_iter()
            .map(|detail| RejectionEffect {
                key: rejection_key(change),
                detail,
            })
            .collect();
        // A split the pin's own landing caused refuses it under every plan, and only a planned
        // move can heal it, so the refusal stands wherever the plan carries none.
        let memoizable = resolver_rejection || unhealable.is_some();
        let rejection = MemoRejection {
            effects,
            heals: unhealable.into_iter().collect(),
            ..MemoRejection::default()
        };
        // The last rejection of the highest origin wins (see `MemoRejection::apply`); a candidate
        // a later pass still lands never reads its stale entry (details are consulted only for
        // unreached candidates).
        stats.record_effects(&rejection, rejections);
        stats.record_rejection(memoizable);
        Ok((stats.memoizable_rejection() && memoizable).then_some(rejection))
    }

    /// Resolves `project`'s graph, first releasing `released` by name, since a metadata resolve
    /// keeps every locked version its requirements admit, and returns the resolve's outcome once
    /// `journal` still validates the project.
    ///
    /// # Errors
    ///
    /// Returns the journal's refusal when the project changed under the commands: a coordination
    /// failure that forbids restoring files which may now belong to another writer.
    /// Returns `owned`'s refusal when a command ran over a change someone else made, or one
    /// changed a file it does not write.
    async fn resolve_releasing(
        &self,
        project: &Project,
        released: &Released,
        journal: &ProjectMutationJournal,
        owned: &mut ProjectMutationState,
    ) -> Result<Result<()>> {
        let commands = self.commands(journal);
        let released = released.nodes();
        let resolved = if released.is_empty() {
            run_cargo(owned, commands.resolve(project)).await?
        } else {
            match run_cargo(owned, commands.update_unlocking(project, released)).await? {
                Ok(()) => run_cargo(owned, commands.resolve(project)).await?,
                Err(err) => Err(err),
            }
        };
        journal.validate_project(&project.root)?;
        Ok(resolved)
    }

    /// Whether a refusal naming `parties` names a member of a lockstep family in `lock`, whatever
    /// the attempt would keep.
    fn names_lockstep_family(&self, lock: &CargoLock, parties: &[ConflictParty]) -> bool {
        !self
            .lockstep
            .releases(lock, &locked_parties(lock, parties), |_| Role::Free)
            .is_empty()
    }

    /// Starts a resolve of `root` with no refusal constraints or failed split completions
    /// recorded, since both depend on the plan.
    fn forget_resolve_state(&self, root: &Utf8Path) {
        self.refusal_constraints
            .lock()
            .retain(|(constrained, _), _| constrained != root);
        self.failed_completions
            .lock()
            .retain(|completion| completion.root != root);
    }

    /// Records the other planned crates `change`'s refusal in `root` depended on.
    fn note_refusal_constraints(
        &self,
        root: &Utf8Path,
        change: &Change,
        names: impl IntoIterator<Item = String>,
    ) {
        let mut names = names.into_iter().peekable();
        if names.peek().is_none() {
            return;
        }
        self.refusal_constraints
            .lock()
            .entry((root.to_path_buf(), rejection_key(change)))
            .or_default()
            .extend(names);
    }

    /// Retries a refused precise pin with the locked nodes Cargo blamed released beside it, so a
    /// target that needs another crate's version moved (pest 2.9.3 pins `psm = "=0.1.24"` while
    /// another dependent holds psm 0.1.32) still lands within the requirement that admits it,
    /// instead of being held or forcing a raised floor into a manifest other projects resolve.
    ///
    /// A retry Cargo also refuses names the next blockers, and a bounded number of rounds release
    /// them too.
    /// A landing is kept only when the candidate reached its exact target and the step keeps the
    /// [acceptance rule](acceptance); otherwise the lock is restored byte for byte.
    /// The released nodes may move anywhere their requirements admit: the apply reports them as
    /// collateral rows, and the executor's transitive gate matures any that floated too fresh.
    /// Returns whether the pin landed, with the violation a refused retry that resolved broke, or
    /// that the refusal named nothing to release.
    async fn pin_unlocking_blockers(
        &self,
        pass: PinPass<'_>,
        refused: &RefusedPin<'_>,
        stats: &mut PinBatchStats,
        owned: &mut ProjectMutationState,
    ) -> Result<Unlocking> {
        let PinPass { scope, batch } = pass;
        let PinScope {
            project,
            plan,
            journal,
            observer,
        } = scope;
        let RefusedPin {
            change, current, ..
        } = *refused;
        let before_text = std::fs::read_to_string(project.root.join("Cargo.lock"))?;
        let before = CargoLock::parse(&before_text)?;
        // Which conflict parties and lockstep family members may be released depends on the
        // batch, which the memo key omits, so a refusal naming any is not remembered even when
        // this batch releases none of them.
        if !conflicting_nodes(&before, change, &refused.parties).is_empty()
            || self.names_lockstep_family(&before, &refused.parties)
        {
            stats.memo_disqualified = true;
        }
        let baseline = ResolveBaseline::capture(&before, &project.generated_members);
        self.note_refusal_constraints(
            &project.root,
            change,
            withheld_planned(&before, change, batch, &refused.parties),
        );
        // A blocker that belongs to a lockstep family is released with its family, which may
        // include a planned co-requirer the pin cannot land without; the acceptance rule judges
        // where that one lands.
        let subjects = [change];
        let role = attempt_roles(&baseline, &plan.changes, &subjects, &[]);
        let blockers_of = |parties: &[ConflictParty]| {
            let mut blockers = pin_blockers(&before, &baseline, change, batch, parties);
            for node in self
                .lockstep
                .releases(&before, &locked_parties(&before, parties), &role)
            {
                if !blockers.contains(&node) {
                    blockers.push(node);
                }
            }
            blockers
        };
        let mut blockers = blockers_of(&refused.parties);
        if blockers.is_empty() {
            return Ok(Unlocking::NothingToRelease);
        }
        let mut released: Vec<PackageKey> = Vec::new();
        for _ in 0..PIN_BLOCKER_ROUNDS {
            blockers.retain(|node| !released.contains(node));
            if blockers.is_empty() {
                break;
            }
            released.append(&mut blockers);
            journal.validate_project(&project.root)?;
            if let Some(observer) = observer {
                observer.resolver_started(Some(change));
            }
            stats.resolves += 1;
            stats.per_crate += 1;
            let updated = run_cargo(
                owned,
                self.commands(journal).update_precise_crates_io_unlocking(
                    project,
                    &change.package.name,
                    current,
                    change.to.as_str(),
                    &released,
                ),
            )
            .await?;
            journal.validate_project(&project.root)?;
            match updated {
                Ok(()) => {
                    let unlocked = UnlockedPin {
                        change,
                        baseline: &baseline,
                        before_text: &before_text,
                        released: &released,
                    };
                    return self.judge_unlocked_pin(scope, &unlocked, stats, owned);
                }
                Err(err) if err.is_local_environment_failure() => return Err(err),
                Err(err) => {
                    let parties = rejection_parties(&err);
                    self.note_refusal_constraints(
                        &project.root,
                        change,
                        withheld_planned(&before, change, batch, &parties),
                    );
                    blockers = blockers_of(&parties);
                }
            }
        }
        tracing::debug!(
            change = ?rejection_key(change),
            released = ?released,
            "cargo unlocking pin refused"
        );
        Ok(Unlocking::Refused {
            split: None,
            violation: None,
        })
    }

    /// Keeps an unlocking pin that reached its target within the [acceptance rule](acceptance),
    /// and otherwise restores the lock it started from.
    ///
    /// A refusal carries the violation it was restored for, which the held row reports.
    fn judge_unlocked_pin(
        &self,
        scope: PinScope<'_>,
        unlocked: &UnlockedPin<'_>,
        stats: &mut PinBatchStats,
        owned: &mut ProjectMutationState,
    ) -> Result<Unlocking> {
        let PinScope {
            project,
            plan,
            journal,
            ..
        } = scope;
        let UnlockedPin {
            change,
            baseline,
            before_text,
            released,
        } = *unlocked;
        let after = read_lock(project)?;
        let violation = baseline.violation(&after, &project.generated_members, plan);
        let kept = reached(&after.crates_io_locked_versions(), change) && violation.is_none();
        tracing::debug!(
            change = ?rejection_key(change),
            released = ?released,
            kept,
            violation = violation.as_ref().map(ToString::to_string),
            "cargo unlocking pin attempt"
        );
        if kept {
            stats.accept_pin(project, change, before_text.to_owned())?;
            return Ok(Unlocking::Landed);
        }
        self.note_refusal_constraints(
            &project.root,
            change,
            violation
                .as_ref()
                .and_then(|violation| violation.planned_constraint(change))
                .map(str::to_owned),
        );
        journal.validate_project(&project.root)?;
        owned.write_owned(Utf8Path::new("Cargo.lock"), before_text.as_bytes())?;
        Ok(Unlocking::Refused {
            split: violation
                .as_ref()
                .and_then(Violation::heal)
                .map(|heal| UnlockedSplit {
                    heal,
                    released: released.to_vec(),
                }),
            violation: violation.as_ref().map(ToString::to_string),
        })
    }

    /// Issues one tolerant precise pin, separating resolver rejection from local breakage.
    ///
    /// A rejected precise pin is a resolver outcome the final lock diff reports as held; the
    /// returned summary of cargo's own explanation lets the skip row name the blocking requirement
    /// instead of the generic "the resolver rejected this change". Broken local state must
    /// propagate; otherwise disk-full or spawn failures would masquerade as a conflict in the
    /// candidate set.
    ///
    /// A pin that carries its own candidate past the target is re-pinned to the target at once:
    /// once a widened requirement orphans the source node, Cargo resolves the new line freshly,
    /// to its newest version.
    /// The pin, with any re-pin, is still refused, its lock restored byte for byte, when the move
    /// it made breaks the [acceptance rule](acceptance): Cargo floats a dependency of the target to
    /// the newest version its requirements admit, which can be a directly declared crate or a
    /// planned crate past its own target.
    /// A pin that [rebinds](ResolveBaseline::rebinds) other crates is first
    /// [replaced by a seed](Self::seed_instead) where that lands too.
    async fn update_precise(
        &self,
        scope: PinScope<'_>,
        change: &Change,
        current: &str,
        owned: &mut ProjectMutationState,
        memo_stats: &mut MemoStats,
    ) -> Result<PrecisePinOutcome> {
        let PinScope {
            project,
            plan,
            journal,
            ..
        } = scope;
        let lock_path = project.root.join("Cargo.lock");
        let before_text = std::fs::read_to_string(&lock_path)?;
        let generated = &project.generated_members;
        let baseline = ResolveBaseline::capture(&CargoLock::parse(&before_text)?, generated);
        let pinned = match run_cargo(
            owned,
            self.commands(journal).update_precise_crates_io(
                project,
                &change.package.name,
                current,
                change.to.as_str(),
            ),
        )
        .await?
        {
            Ok(()) => self.repin_overshoot(scope, change, owned).await,
            Err(err) => Err(err),
        };
        if pinned.is_ok() {
            journal.validate_project(&project.root)?;
            if plan.edge_policy != EdgePolicy::None
                && baseline.rebinds(&read_lock(project)?, &plan.changes)
                && self
                    .seed_instead(scope, change, &before_text, owned, memo_stats)
                    .await?
            {
                return Ok(PrecisePinOutcome::Completed);
            }
        }
        let mut restore = || -> Result<()> {
            journal.validate_project(&project.root)?;
            owned.write_owned(Utf8Path::new("Cargo.lock"), before_text.as_bytes())
        };
        match pinned {
            Ok(()) => {
                let Some(violation) = baseline.violation(&read_lock(project)?, generated, plan)
                else {
                    return Ok(PrecisePinOutcome::Completed);
                };
                tracing::debug!(
                    change = ?rejection_key(change),
                    %violation,
                    "restoring a cargo pin that broke the acceptance rule"
                );
                self.note_refusal_constraints(
                    &project.root,
                    change,
                    violation.planned_constraint(change).map(str::to_owned),
                );
                restore()?;
                Ok(PrecisePinOutcome::Rejected {
                    detail: Some(RejectionDetail::violation(
                        violation.to_string(),
                        TargetReach::Unknown,
                    )),
                    // The verdict depends on the plan, which the memo key omits: a split may land
                    // beside the planned moves that heal it.
                    resolver_rejection: false,
                    parties: Vec::new(),
                    split: violation.heal(),
                })
            }
            Err(err) if err.is_local_environment_failure() => Err(err),
            Err(err) => {
                // A refused re-pin leaves the overshoot behind; a refused first pin left nothing.
                restore()?;
                Ok(PrecisePinOutcome::Rejected {
                    resolver_rejection: memoizable_resolver_rejection(&err),
                    detail: pin_rejection_detail(&err, change),
                    parties: rejection_parties(&err),
                    split: None,
                })
            }
        }
    }

    /// Lands `change` as a seed of `before`, the lock its precise pin started from, and returns
    /// whether it did; otherwise the lock that pin left stays.
    ///
    /// A precise pin also unlocks what the crate depends on, and Cargo then binds the wide
    /// requirements of other crates anew.
    /// A seed keeps every binding that the requirements still admit, but cannot land a move that
    /// needs another locked version to give way.
    async fn seed_instead(
        &self,
        scope: PinScope<'_>,
        change: &Change,
        before: &str,
        owned: &mut ProjectMutationState,
        memo_stats: &mut MemoStats,
    ) -> Result<bool> {
        let PinScope {
            project,
            plan,
            journal,
            observer,
        } = scope;
        let changes = [change];
        let moves = seed_moves(&CargoLock::parse(before)?, &changes);
        if moves.is_empty() {
            return Ok(false);
        }
        let pinned = checkpoint(project, owned, [Utf8PathBuf::from("Cargo.lock")])?;
        owned.write_owned(Utf8Path::new("Cargo.lock"), before.as_bytes())?;
        let mut stats = PinBatchStats::default();
        let seeded = self
            .seed_resolve(
                project,
                SeedGroup {
                    moves: &moves,
                    changes: &changes,
                    plan,
                    release_lockstep: false,
                },
                journal,
                owned,
                observer.map(|observer| (observer, change)),
                &mut stats,
            )
            .await?;
        memo_stats.include(&stats.memo);
        match seeded {
            SeedOutcome::Landed(seeded) => {
                // The seed keeps copies that the pin dropped, which the end of the apply can
                // forbid, so they are judged here as they are there.
                if reached(&seeded.after.crates_io_locked_versions(), change)
                    && !seed_has_drive_by(&seeded.before, &seeded.after, &moves)
                    && guard_gated_copies(
                        run_start_lock(plan, journal)?.as_ref(),
                        &seeded.after,
                        &plan.single_copy,
                    )
                    .is_ok()
                {
                    return Ok(true);
                }
                restore_checkpoint(project, journal, owned, &seeded.snapshot)?;
            }
            SeedOutcome::Violated(violation) => self.note_refusal_constraints(
                &project.root,
                change,
                violation.planned_constraint(change).map(str::to_owned),
            ),
            SeedOutcome::Refused => {}
        }
        restore_checkpoint(project, journal, owned, &pinned)?;
        Ok(false)
    }

    /// Re-pins `change` to its target when the pin just run left it on another version of its
    /// lines, so the step lands exactly or not at all.
    async fn repin_overshoot(
        &self,
        scope: PinScope<'_>,
        change: &Change,
        owned: &mut ProjectMutationState,
    ) -> Result<()> {
        let PinScope {
            project, journal, ..
        } = scope;
        journal.validate_project(&project.root)?;
        let Some(overshoot) = current_selector(&read_lock(project)?, change)
            .filter(|version| version != change.from.as_str())
        else {
            return Ok(());
        };
        // A refused pin back is this step's refusal, while a conflict over the project state is
        // a local environment failure its caller propagates.
        self.pin_back(scope, change, &overshoot, owned).await?
    }

    /// Pins every one of `changes` whose own declaration a resolve bound past its target, on the
    /// target's compatibility line, back to that target.
    ///
    /// A widened requirement admits the newest release on the target's line, which a resolve
    /// lands where Cargo refused to pin the old version because another requirer still matches
    /// it.
    /// Each pin addresses the copy the change's declaration moved to from the `baseline` the
    /// step started from, which the old version's selector cannot reach once that version stays
    /// behind for another requirer.
    /// The declaring members are the authored workspace members `graph` names, and each selector
    /// is read from the lock the previous pin left.
    ///
    /// A refusal holds only for the lock Cargo saw: a later pin can move the refused change to its
    /// target or free it to move, so every change gets its pin in one pass, and a further pass
    /// retries the changes still past their target only while the previous one reached more
    /// changes, at most one pass per change.
    /// A refusal outlives the passes only for a change still short of its target.
    ///
    /// # Errors
    ///
    /// Returns a local environment failure of a pin, a refusal of the journal to validate the
    /// project, or the failure of the locked read of the pinned lock.
    async fn pin_overshoots_back<'c>(
        &self,
        scope: PinScope<'_>,
        baseline: &ResolveBaseline,
        changes: &[&'c Change],
        graph: ResolvedGraph,
        owned: &mut ProjectMutationState,
    ) -> Result<PinnedBack<'c>> {
        let PinScope {
            project,
            journal,
            observer,
            ..
        } = scope;
        // A dependency pin leaves the members' own packages alone.
        let members: Vec<Vec<LockPackageId>> = changes
            .iter()
            .map(|change| {
                change
                    .members
                    .iter()
                    .filter_map(|member| graph.authored_member(member))
                    .collect()
            })
            .collect();
        let mut graph = graph;
        let mut ran = false;
        let mut refused = BTreeMap::new();
        let mut reached = reached_changes(changes, &read_lock(project)?, &graph);
        for _ in 0..changes.len() {
            let mut landed = false;
            for (index, (change, members)) in changes.iter().zip(&members).enumerate() {
                journal.validate_project(&project.root)?;
                let lock = read_lock(project)?;
                let Some(overshoot) =
                    baseline.overshoot(&lock, &project.generated_members, members, change)
                else {
                    continue;
                };
                ran = true;
                let pinned = self.pin_back(scope, change, &overshoot, owned).await?;
                journal.validate_project(&project.root)?;
                match pinned {
                    Ok(()) => {
                        landed = true;
                        refused.remove(&index);
                    }
                    Err(error) if error.is_local_environment_failure() => return Err(error),
                    Err(error) => {
                        refused.insert(index, error);
                    }
                }
            }
            if !landed {
                break;
            }
            if let Some(observer) = observer {
                observer.resolver_started(None);
            }
            graph = self.locked_reader().graph(project).await?;
            let now = reached_changes(changes, &read_lock(project)?, &graph);
            refused.retain(|index, _| !now.contains(index));
            let grew = now.is_superset(&reached) && now.len() > reached.len();
            reached = now;
            if !grew {
                break;
            }
        }
        let refused = refused
            .into_iter()
            .filter_map(|(index, error)| Some((*changes.get(index)?, error)))
            .collect();
        Ok(PinnedBack {
            graph,
            ran,
            refused,
        })
    }

    /// Pins the crates.io copy of `change`'s crate at `overshoot` to the change's target.
    ///
    /// # Errors
    ///
    /// Returns `owned`'s refusal when the pin ran over a change someone else made, and Cargo's
    /// own refusal of the pin inside.
    async fn pin_back(
        &self,
        scope: PinScope<'_>,
        change: &Change,
        overshoot: &str,
        owned: &mut ProjectMutationState,
    ) -> Result<Result<()>> {
        tracing::debug!(
            change = ?rejection_key(change),
            overshoot,
            "re-pinning a cargo overshoot to its target"
        );
        if let Some(observer) = scope.observer {
            observer.resolver_started(Some(change));
        }
        run_cargo(
            owned,
            self.commands(scope.journal).update_precise_crates_io(
                scope.project,
                &change.package.name,
                overshoot,
                change.to.as_str(),
            ),
        )
        .await
    }

    /// Applies `plan` to `project`, advancing `owned` through every write, restore and Cargo
    /// command the apply makes.
    async fn apply_plan(
        &self,
        project: &Project,
        plan: &Plan,
        journal: &ProjectMutationJournal,
        owned: &mut ProjectMutationState,
        observer: Option<&dyn ApplyObserver>,
    ) -> Result<ApplyReport> {
        journal.validate_project(&project.root)?;
        let mut report = ApplyReport::default();
        if plan.changes.is_empty() {
            return Ok(report);
        }
        // The pre-apply lock, taken from the journal (`mutation_journal` captured `Cargo.lock` before
        // the re-resolve), parsed once: its slot map feeds the version diff below and its edge view
        // feeds the edge policy.
        // The batched precise pins emit one consistent lock; the report is the paired version-slot
        // diff of this snapshot against the result.
        // A missing or unparsable snapshot leaves `before` empty.
        // Planned target reporting still uses the resolved result, but collateral comparison then
        // has no baseline.
        let before_lock = journaled_lock(journal);

        // The whole graph is re-resolved as one logical batch, trying seeded targets before the
        // precise-pin fixed point for failed leaves and unlanded targets.
        // The diff below surfaces every paired version-slot move.
        let pin_phase = std::time::Instant::now();
        let WholeGraphResolve {
            rejections: pin_rejections,
            unmoved,
        } = match self
            .resolve_whole_graph(project, plan, journal, owned, observer)
            .await
        {
            Ok(resolved) => resolved,
            Err(err) if err.is_tool_spawn_failure() => return Err(err),
            // The joint resolve is unsatisfiable as a whole (a `=`-pin conflict or an unfetchable
            // version). Propagate so the caller's `apply_resilient` can isolate the offending
            // candidate(s) and apply the rest, instead of holding every candidate.
            // Local environment failures propagate through `apply_resilient` without bisection.
            // The caller restores the journal, so no partial lock is kept.
            Err(err) => return Err(err),
        };

        tracing::debug!(
            candidates = plan.changes.len(),
            elapsed_ms = pin_phase.elapsed().as_millis(),
            "cargo pin phase finished"
        );
        let resolver_lock = read_lock(project)?;

        // The resolved graph supplies declared requirements to edge enforcement, proves which
        // direct member edges reached their targets, and names the requirement blocking a target
        // absent from its lock slot.
        // Preserve needs requirements only when the before/resolver lock pair contains an
        // addressable rebind; successful lock verification returns a fresh graph after any
        // correction.
        let resolver_versions = resolver_lock.crates_io_locked_versions();
        let needs_graph = needs_apply_graph(&plan.changes, &resolver_versions);
        let preserve_needs_graph = matches!(plan.edge_policy, EdgePolicy::Preserve)
            && before_lock.as_ref().is_some_and(|before_lock| {
                edges::preserve::has_potential_restoration(
                    &edges::LockEdgeView::from_lock(before_lock),
                    &edges::LockEdgeView::from_lock(&resolver_lock),
                )
            });
        let corrective_edges =
            matches!(plan.edge_policy, EdgePolicy::Canonicalize) || preserve_needs_graph;
        let graph = if needs_graph || corrective_edges {
            let scope = PinScope {
                project,
                plan,
                journal,
                observer,
            };
            Some(self.judged_graph(scope, &resolver_lock, owned).await?)
        } else {
            None
        };

        // Enforce the plan's edge policy over the re-resolved lock and collect the moves observation
        // can pair across stable dependent identities and coexisting endpoints.
        journal.validate_project(&project.root)?;
        let edge_phase = std::time::Instant::now();
        let enforced = edges::enforce::enforce(
            self.locked_reader(),
            project,
            owned,
            plan.edge_policy,
            before_lock.as_ref(),
            graph,
            &self.generated_facts(project, observer).await?.identities,
            observer,
        )
        .await?;
        tracing::debug!(
            elapsed_ms = edge_phase.elapsed().as_millis(),
            "cargo edge phase finished"
        );
        let graph = enforced.graph;
        let edge_rebinds = enforced.rebinds;

        let after_lock = read_lock(project)?;
        journal.validate_project(&project.root)?;
        let graph = self
            .guard_after_resolve(project, journal, &after_lock, graph, plan, observer)
            .await?;
        let crates_io_after = after_lock.crates_io_locked_versions();
        classify_planned_changes(
            plan,
            &crates_io_after,
            graph.as_ref(),
            &pin_rejections,
            &mut report,
        );
        report.independent_holds =
            self.independent_holds(project, plan, journal, unmoved.as_ref(), &report);

        add_collateral_changes(
            &file_images(journal.files()),
            &file_images(owned.files()),
            &project.generated_members,
            &mut report,
        )?;
        report.edge_rebinds = edge_rebinds;
        let followers = self.generated_facts(project, observer).await?;
        report.followed_manifests = followed_manifests(project, &followers.members, journal)?;
        Ok(report)
    }

    /// The skipped changes of `report` its apply would skip again in a plan of exactly its applied
    /// planned changes plus that change (see [`ApplyReport::independent_holds`]).
    ///
    /// The resolve landed nothing beyond its warm start, so every refusal it met was met in that
    /// state, and the narrower plan starts from the same state when the landing memo returns it
    /// for that plan.
    /// Each lone step of a held change there meets the same refusal unless that refusal hinged on
    /// another planned crate the narrower plan no longer carries.
    /// A resolve without `unmoved` evidence attests nothing.
    fn independent_holds(
        &self,
        project: &Project,
        plan: &Plan,
        journal: &ProjectMutationJournal,
        unmoved: Option<&UnmovedResolve>,
        report: &ApplyReport,
    ) -> Vec<Change> {
        let Some(unmoved) = unmoved else {
            return Vec::new();
        };
        let applied: Vec<Change> = report
            .applied
            .iter()
            .filter(|change| plan.changes.contains(change))
            .cloned()
            .collect();
        let unapplied: BTreeSet<&str> = plan
            .changes
            .iter()
            .filter(|change| !applied.contains(change))
            .map(|change| change.package.name.as_str())
            .collect();
        let held: Vec<&Change> = {
            let constraints = self.refusal_constraints.lock();
            report
                .skipped
                .iter()
                .map(|skipped| &skipped.change)
                .filter(|held| plan.changes.contains(held))
                .filter(|held| {
                    constraints
                        .get(&(project.root.clone(), rejection_key(held)))
                        .is_none_or(|names| {
                            names.iter().all(|name| !unapplied.contains(name.as_str()))
                        })
                })
                .collect()
        };
        held.into_iter()
            .filter(|held| {
                let mut narrowed = plan.clone();
                narrowed.changes.clone_from(&applied);
                narrowed.changes.push((*held).clone());
                self.landings
                    .recall(
                        &unmoved.key,
                        &unmoved.lock,
                        &narrowed,
                        journal,
                        &project.generated_members,
                    )
                    .is_some_and(|warm| warm.files == unmoved.files)
            })
            .cloned()
            .collect()
    }

    /// Reads the resolved graph after the pin phase left `resolver_lock`.
    ///
    /// The read is unlocked, so it re-locks whatever the manifests no longer admit.
    /// Every pin-phase step was judged already, so a move this read makes is refused by failing the
    /// whole attempt with [`CoreError::UnacceptableResolve`], which the caller restores.
    async fn judged_graph(
        &self,
        scope: PinScope<'_>,
        resolver_lock: &CargoLock,
        owned: &mut ProjectMutationState,
    ) -> Result<ResolvedGraph> {
        let PinScope {
            project,
            plan,
            journal,
            observer,
        } = scope;
        journal.validate_project(&project.root)?;
        let graph = self
            .metadata_with_observer(project, observer, journal, owned)
            .await??;
        journal.validate_project(&project.root)?;
        let generated = &project.generated_members;
        let baseline = ResolveBaseline::capture(resolver_lock, generated);
        match baseline.violation(&read_lock(project)?, generated, plan) {
            Some(violation) => Err(CoreError::UnacceptableResolve(violation.to_string())),
            None => Ok(graph),
        }
    }

    async fn guard_after_resolve(
        &self,
        project: &Project,
        journal: &ProjectMutationJournal,
        after: &CargoLock,
        mut graph: Option<ResolvedGraph>,
        plan: &Plan,
        observer: Option<&dyn ApplyObserver>,
    ) -> Result<Option<ResolvedGraph>> {
        let start = run_start_lock(plan, journal)?;
        let before = start.as_ref();
        // Authored direct intent comes from Cargo's resolved edges, including renamed and
        // workspace-inherited declarations, after generated projections and edge policy settle.
        if !plan.allow_direct_splits
            && graph.is_none()
            && !new_direct_lines(before, after, &project.generated_members).is_empty()
        {
            if let Some(observer) = observer {
                observer.resolver_started(None);
            }
            graph = Some(self.locked_reader().graph(project).await?);
        }
        guard_resolved_copies(
            before,
            after,
            graph.as_ref().filter(|_| !plan.allow_direct_splits),
            &plan.single_copy,
            &project.generated_members,
        )?;
        Ok(graph)
    }
}

/// Rewrites the generated `followers` a seed followed before its resolve so that they follow only
/// the moves that landed exactly in `after`.
///
/// Replaying only exact landings preserves removed or renamed projection entries.
fn replay_seeded_follows(
    project: &Project,
    journal: &ProjectMutationJournal,
    owned: &mut ProjectMutationState,
    snapshot: &ProjectMutationJournal,
    followers: &[MemberRef],
    moves: &[PlannedNodeMove],
    after: &CargoLock,
) -> Result<()> {
    for file in snapshot.files() {
        if file.path() != Utf8Path::new("Cargo.lock")
            && let Some(contents) = file.contents()
        {
            journal.validate_project(&project.root)?;
            owned.write_owned(file.path(), contents)?;
        }
    }
    for planned in moves {
        if after.has_crates_io_package(&planned.name, &planned.to)
            && !after.has_crates_io_package(&planned.name, &planned.from)
        {
            manifest::follow_constraint_checked(
                &project.root,
                followers,
                &planned.name,
                &planned.from,
                &planned.to,
                owned_writer(project, journal, owned),
            )?;
        }
    }
    Ok(())
}

/// The comparison of two images of `Cargo.lock` and of the manifests captured beside it (see
/// [`moves::compare`]); a lock captured absent holds no block, and an image that did not capture
/// the lock compares to nothing.
///
/// A manifest that does not parse identifies no declaration.
///
/// # Errors
///
/// Returns [`CoreError::LockUnreadable`] when a captured lock does not parse.
fn compare_images(
    before: &FileImages,
    after: &FileImages,
    generated: &GeneratedMembers,
) -> Result<LockComparison> {
    let parse = |images: &FileImages| {
        images
            .get(Utf8Path::new("Cargo.lock"))
            .map(|captured| match captured {
                Some(bytes) => std::str::from_utf8(bytes)
                    .map_err(|err| CoreError::LockUnreadable(format!("Cargo.lock: {err}")))
                    .and_then(CargoLock::parse),
                None => Ok(CargoLock::default()),
            })
            .transpose()
    };
    let (Some(before_lock), Some(after_lock)) = (parse(before)?, parse(after)?) else {
        return Ok(LockComparison::default());
    };
    let manifests = |images: &FileImages| -> BTreeMap<Utf8PathBuf, toml_edit::DocumentMut> {
        images
            .iter()
            .filter(|(path, _)| path.file_name() == Some("Cargo.toml"))
            .filter_map(|(path, contents)| {
                let text = std::str::from_utf8(contents.as_deref()?).ok()?;
                Some((path.clone(), text.parse().ok()?))
            })
            .collect()
    };
    let (before_manifests, after_manifests) = (manifests(before), manifests(after));
    Ok(moves::compare(
        &moves::LockState {
            lock: &before_lock,
            manifests: &before_manifests,
        },
        &moves::LockState {
            lock: &after_lock,
            manifests: &after_manifests,
        },
        generated,
    ))
}

/// The images of `files`, by project-relative path.
fn file_images(files: &[ProjectMutationFile]) -> FileImages {
    files
        .iter()
        .map(|file| (file.path().to_owned(), file.contents().map(<[u8]>::to_vec)))
        .collect()
}

/// Adds every move the apply proved, from the files `before` it to the files `after` it, that
/// the applied rows do not already state, as collateral applied rows.
///
/// Each move is proven by requirements both images identify ([`moves::compare`]), a member's
/// declarations read from the manifests both captured.
/// A move with the exact package and versions of a planned change the apply held is no row:
/// the hold wins, so the batch never reads as that candidate landing, and the run-wide
/// comparison reports what the lock it leaves proves.
///
/// # Errors
///
/// Returns [`CoreError::LockUnreadable`] when either image of the lock does not parse.
fn add_collateral_changes(
    before: &FileImages,
    after: &FileImages,
    generated: &GeneratedMembers,
    report: &mut ApplyReport,
) -> Result<()> {
    let comparison = compare_images(before, after, generated)?;
    // A planned change may name crates.io by no registry at all.
    let registry =
        |package: &PackageId| package.registry.as_deref().unwrap_or(CRATES_IO).to_owned();
    let same_move = |change: &Change, moved: &LockMove| {
        change.package.name == moved.package.name
            && registry(&change.package) == registry(&moved.package)
            && change.from == moved.from
            && change.to == moved.to
    };
    let collateral: Vec<Change> = comparison
        .moves
        .into_iter()
        .filter(|moved| {
            !report.applied.iter().any(|change| same_move(change, moved))
                && !report
                    .skipped
                    .iter()
                    .any(|held| same_move(&held.change, moved))
        })
        .map(|moved| Change {
            direct: !moved.members.is_empty(),
            members: moved.members,
            package: moved.package,
            from: moved.from,
            to: moved.to,
            kind: moved.kind,
            downgrade: moved.downgrade,
        })
        .collect();
    tracing::debug!(collateral = collateral.len(), "cargo apply collateral diff");
    report.applied.extend(collateral);
    Ok(())
}

fn read_lock(project: &Project) -> Result<CargoLock> {
    let content = std::fs::read_to_string(project.root.join("Cargo.lock"))?;
    CargoLock::parse(&content)
}

/// The lock as the mutation journal captured it before anything moved, when the capture is
/// readable; the baseline every trial of the mutation starts from.
fn journal_preimage_lock(journal: &ProjectMutationJournal) -> Result<Option<CargoLock>> {
    journal
        .files()
        .iter()
        .find(|file| file.path() == Utf8Path::new("Cargo.lock"))
        .and_then(ProjectMutationFile::contents)
        .map(|bytes| {
            let text = std::str::from_utf8(bytes).map_err(|error| {
                CoreError::LockUnreadable(format!("journaled Cargo.lock: {error}"))
            })?;
            CargoLock::parse(text)
        })
        .transpose()
}

/// The `RewriteMode::Always` widen: every planned change's owning requirements, and the
/// projections of them, before any pin runs.
fn widen_all_up_front(
    project: &Project,
    journal: &ProjectMutationJournal,
    owned: &mut ProjectMutationState,
    plan: &Plan,
    followers: &[MemberRef],
) -> Result<()> {
    for change in &plan.changes {
        widen_and_follow(
            &project.root,
            change,
            followers,
            plan.rewrite,
            owned_writer(project, journal, owned),
        )?;
    }
    Ok(())
}

/// The authored line a projection-retained node should follow: the nearest authored version
/// above it, else the highest — the line the retained node's requirers moved to.
fn companion_target<'a>(authored: &'a [String], retained: &str) -> Option<&'a str> {
    authored
        .iter()
        .filter(|version| version::compare(version, retained).is_gt())
        .min_by(|a, b| version::compare(a, b))
        .or_else(|| authored.iter().max_by(|a, b| version::compare(a, b)))
        .map(String::as_str)
}

/// Widens the declaring members' requirements on `change` to its target, then makes the
/// generated `followers`' projections of the moving version follow it — one rewrite step, so a
/// tentative widen and its follow are kept or restored together. Every widen is followed into
/// the generated manifests because the projection of the moving node must admit the target too,
/// or the resolver keeps the old version alive as a second copy for the projection's sake. The
/// union of the manifests either touched is what the caller judges progress by: a candidate only
/// the projection held back has nothing to widen and still needs its re-pin.
/// Each rewritten manifest goes to `write`, as its project-relative path and new text.
fn widen_and_follow(
    root: &Utf8Path,
    change: &Change,
    followers: &[MemberRef],
    mode: RewriteMode,
    mut write: impl FnMut(&Utf8Path, &str) -> Result<()>,
) -> Result<manifest::ManifestRewrite> {
    // A generated member attributed to the change (a node only its projection still holds) is
    // not an author to widen, and with no author left the root manifest is not one either: the
    // projection follows below, and that is all.
    let authors: Vec<MemberRef> = change
        .members
        .iter()
        .filter(|member| !followers.contains(member))
        .cloned()
        .collect();
    let mut rewrite = if authors.is_empty() && !change.members.is_empty() {
        manifest::ManifestRewrite::default()
    } else {
        manifest::widen_constraint_checked(
            root,
            &authors,
            &change.package.name,
            change.from.as_str(),
            change.to.as_str(),
            mode,
            &mut write,
        )?
    };
    if !followers.is_empty() {
        let followed = manifest::follow_constraint_checked(
            root,
            followers,
            &change.package.name,
            change.from.as_str(),
            change.to.as_str(),
            &mut write,
        )?;
        rewrite.modified.extend(followed.modified);
    }
    Ok(rewrite)
}

/// An unlocking pin cargo carried out, with the state it started from.
struct UnlockedPin<'a> {
    change: &'a Change,
    baseline: &'a ResolveBaseline,
    /// The lock text before the pin, which a refused pin restores byte for byte.
    before_text: &'a str,
    released: &'a [PackageKey],
}

/// The `Cargo.lock` the journal captured, or `None` when it is missing or does not parse.
fn journaled_lock(journal: &ProjectMutationJournal) -> Option<CargoLock> {
    journal
        .files()
        .iter()
        .find(|file| file.path() == Utf8Path::new("Cargo.lock"))
        .and_then(ProjectMutationFile::contents)
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .and_then(|content| CargoLock::parse(content).ok())
}

/// The lock the run started from, which new copies and lines of a crate are counted against.
///
/// The plan carries it once earlier batches of the run changed the lock, and otherwise it is the
/// lock that `journal` captured before this apply.
/// A step that judges a lock the way the end of its apply does takes the lock from here as well.
fn run_start_lock(plan: &Plan, journal: &ProjectMutationJournal) -> Result<Option<CargoLock>> {
    let Some(bytes) = plan.initial_lock_snapshot.as_deref() else {
        return Ok(journaled_lock(journal));
    };
    let text =
        std::str::from_utf8(bytes).map_err(|err| CoreError::LockUnreadable(err.to_string()))?;
    CargoLock::parse(text).map(Some)
}

/// The generated manifests whose journaled preimage differs from what is on disk after the
/// apply: every projection a landed move was followed into, which its generator now has to
/// rewrite.
fn followed_manifests(
    project: &Project,
    followers: &[MemberRef],
    journal: &ProjectMutationJournal,
) -> Result<Vec<Utf8PathBuf>> {
    let mut followed = Vec::new();
    for member in followers {
        let rel = manifest::member_manifest_rel(&member.path);
        let before = journal
            .files()
            .iter()
            .find(|file| file.path() == rel)
            .and_then(ProjectMutationFile::contents);
        let after = match std::fs::read(project.root.join(&rel)) {
            Ok(after) => after,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(CoreError::from(error)),
        };
        if before != Some(after.as_slice()) && !followed.contains(&rel) {
            followed.push(rel);
        }
    }
    Ok(followed)
}

/// Whether `after` leaves a planned candidate nothing to move: it [landed](landed) at its target,
/// or another move [superseded](superseded) it.
fn reached(after: &LockedVersions, change: &Change) -> bool {
    landed(after, change) || superseded(after, change)
}

/// Whether a planned candidate landed at its exact target in `after`.
///
/// Cargo receives a concrete `--precise` target, so an overshoot is not success: it may be inside
/// the manifest range but still younger than cooldown permits. Keyed per `(name, major)` slot; a
/// cross-major move is checked against the target's own major slot.
/// A transitive move lands only when the copy it moves is gone: a target another consumer already
/// binds is no landing while the source copy's requirer still holds it, as a `0.0.x` copy beside
/// its successor shows.
/// A direct move with declaring members is judged on their bindings instead
/// ([`reached_after`]); one without may leave its source copy to other consumers.
fn landed(after: &LockedVersions, change: &Change) -> bool {
    after.highest(&slot(change, &change.to)) == Some(change.to.as_str())
        && (change.direct || !after.holds(&slot(change, &change.from), change.from.as_str()))
}

/// Whether another move carried an undeclared crate's planned upgrade off its lines in `after`:
/// no crates.io copy of the crate is left on its source or target compatibility line.
///
/// An undeclared crate is planned within its line against the starting graph, which its
/// requirers' own moves can replace: `clap` 4.6 needs `clap_lex` 1, leaving a planned
/// `clap_lex` 0.7 target behind.
/// Such a change lands no row of its own; the lock comparison reports where the copy went, and
/// the cooldown gate judges it there.
/// A declared crate never leaves this way, since the [acceptance rule](acceptance) keeps its
/// declarations bound.
/// A downgrade stays bound to its target: `fix` commits a batch without the upgrade's gate, which
/// is what judges a too-young copy arriving on another line.
fn superseded(after: &LockedVersions, change: &Change) -> bool {
    !change.direct
        && !change.downgrade
        && [&change.from, &change.to]
            .into_iter()
            .all(|version| !after.has_slot(&slot(change, version)))
}

/// The `(name, major)` slot of `version` of a planned candidate's crate.
fn slot(change: &Change, version: &Version) -> SlotKey {
    (
        change.package.name.clone(),
        version::major_key(version.as_str()).0,
    )
}

fn needs_member_graph(change: &Change) -> bool {
    change.direct && !change.members.is_empty()
}

fn needs_apply_graph(changes: &[Change], after: &LockedVersions) -> bool {
    changes
        .iter()
        .any(|change| needs_member_graph(change) || !reached(after, change))
}

fn resolved_copies(lock: &CargoLock) -> BTreeMap<(Option<String>, String), BTreeSet<String>> {
    let mut copies: BTreeMap<(Option<String>, String), BTreeSet<String>> = BTreeMap::new();
    for package in &lock.package {
        if let Some(version) = &package.version {
            copies
                .entry((package.source.clone(), package.name.clone()))
                .or_default()
                .insert(version.clone());
        }
    }
    copies
}

fn new_direct_lines(
    before: Option<&CargoLock>,
    after: &CargoLock,
    generated: &GeneratedMembers,
) -> BTreeSet<(Option<String>, String)> {
    let compatibility_lines = |lock: &CargoLock| {
        let mut lines: BTreeMap<(Option<String>, String), BTreeSet<String>> = BTreeMap::new();
        for (name, versions) in resolved_copies(lock) {
            lines
                .entry(name)
                .or_default()
                .extend(versions.iter().map(|version| version::major_key(version).0));
        }
        lines
    };
    let before_lines = before.map(compatibility_lines).unwrap_or_default();
    compatibility_lines(after)
        .into_iter()
        .filter(|(name, lines)| {
            lines.len() > 1
                && lines.iter().any(|line| {
                    !before_lines
                        .get(name)
                        .is_some_and(|before| before.contains(line))
                })
                && before.is_none_or(|before| splits_requirers(before, after, name, generated))
        })
        .map(|(name, _)| name)
        .collect()
}

/// Whether `after` gives the crate `identity` a split that `before` did not already have.
///
/// A requirer is one package of the lock, and binds the compatibility lines of the crate's blocks
/// its dependency entries resolve to.
/// A requirer of `after` continues the same package of `before`, or the one version of its name
/// and source that it replaced when each lock binds the crate from exactly one version of it.
/// The resolve splits the crate when an authored member and another requirer that shared a line
/// no longer share any, or when a requirer that continues none binds a line `before` did not
/// carry while a member declares the crate.
/// A line no requirer binds gives no evidence either way and counts as a split.
/// Generated members only mirror the authored ones, so they neither split nor retain.
/// A member moving off a line no other requirer kept leaves a standing split as it was, so a
/// direct dependency already apart from its dependents' lines may move to a newer one.
fn splits_requirers(
    before: &CargoLock,
    after: &CargoLock,
    identity: &(Option<String>, String),
    generated: &GeneratedMembers,
) -> bool {
    let before_bound = requirer_lines(before, identity, generated);
    let after_bound = requirer_lines(after, identity, generated);
    let carried = |lock: &CargoLock| -> BTreeSet<String> {
        resolved_copies(lock)
            .remove(identity)
            .unwrap_or_default()
            .iter()
            .map(|version| version::major_key(version).0)
            .collect()
    };
    let new_lines: BTreeSet<String> = carried(after)
        .difference(&carried(before))
        .cloned()
        .collect();
    let after_lines: BTreeSet<&String> = after_bound.values().flatten().collect();
    if new_lines.iter().any(|line| !after_lines.contains(line)) {
        return true;
    }
    let versions_of = |bound: &BTreeMap<Requirer, BTreeSet<String>>, requirer: &Requirer| {
        bound
            .keys()
            .filter(|other| other.name == requirer.name && other.source == requirer.source)
            .count()
    };
    let predecessor = |requirer: &Requirer| -> Option<&BTreeSet<String>> {
        before_bound.get(requirer).or_else(|| {
            let mut replaced = before_bound.iter().filter(|(other, _)| {
                other.name == requirer.name && other.source == requirer.source
            });
            match (replaced.next(), replaced.next()) {
                (Some((_, lines)), None) if versions_of(&after_bound, requirer) == 1 => Some(lines),
                _ => None,
            }
        })
    };
    if after_bound.keys().any(Requirer::is_authored)
        && after_bound.iter().any(|(requirer, lines)| {
            predecessor(requirer).is_none() && !lines.is_disjoint(&new_lines)
        })
    {
        return true;
    }
    after_bound
        .iter()
        .filter(|(member, _)| member.is_authored())
        .filter_map(|(member, after)| Some((member, predecessor(member)?, after)))
        .any(|(member, member_before, member_after)| {
            after_bound.iter().any(|(requirer, after)| {
                requirer != member
                    && predecessor(requirer).is_some_and(|before| {
                        !member_before.is_disjoint(before) && member_after.is_disjoint(after)
                    })
            })
        })
}

/// One package of a lock that binds a crate.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Requirer {
    name: String,
    version: Option<String>,
    source: Option<String>,
}

impl Requirer {
    /// A path package, which is a workspace member or a path dependency of one.
    fn is_authored(&self) -> bool {
        self.source.is_none()
    }
}

/// The compatibility lines of `identity` each requirer other than a generated member binds.
fn requirer_lines(
    lock: &CargoLock,
    identity: &(Option<String>, String),
    generated: &GeneratedMembers,
) -> BTreeMap<Requirer, BTreeSet<String>> {
    let (source, name) = identity;
    let mut bound: BTreeMap<Requirer, BTreeSet<String>> = BTreeMap::new();
    for edge in lock.edges() {
        if edge.endpoint.name != *name
            || edge.endpoint.source != *source
            || (edge.requirer.source.is_none() && generated.contains(&edge.requirer.name))
        {
            continue;
        }
        let Some(version) = &edge.endpoint.version else {
            continue;
        };
        bound
            .entry(Requirer {
                name: edge.requirer.name.clone(),
                version: edge.requirer.version.clone(),
                source: edge.requirer.source.clone(),
            })
            .or_default()
            .insert(version::major_key(version).0);
    }
    bound
}

/// The distinct versions that `lock` holds of each crate `single_copy` gates, by source and name.
fn gated_copies<'lock>(
    lock: &'lock CargoLock,
    single_copy: &cooldown_core::SingleCopyPolicy,
) -> BTreeMap<(Option<&'lock str>, &'lock str), BTreeSet<&'lock str>> {
    let mut copies: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for package in &lock.package {
        if let Some(version) = &package.version
            && single_copy.gate_of(&package.name).is_some()
        {
            copies
                .entry((package.source.as_deref(), package.name.as_str()))
                .or_default()
                .insert(version.as_str());
        }
    }
    copies
}

/// Refuses `after` when it holds a crate that `single_copy` gates at more versions than `start`
/// holds, and more than one.
///
/// `start` is the [lock the run started from](run_start_lock), also for a step that asks before
/// the end of its apply.
fn guard_gated_copies(
    start: Option<&CargoLock>,
    after: &CargoLock,
    single_copy: &cooldown_core::SingleCopyPolicy,
) -> Result<()> {
    let allowed = start
        .map(|start| gated_copies(start, single_copy))
        .unwrap_or_default();
    for (identity, versions) in gated_copies(after, single_copy) {
        let (_, name) = identity;
        if let Some(gate) = single_copy.gate_of(name)
            && versions.len() > allowed.get(&identity).map_or(1, BTreeSet::len)
        {
            return Err(CoreError::UnacceptableResolve(format!(
                "would resolve {name} at another version ({}), which {gate} forbids; upgrade its dependents together so the copies converge",
                versions.into_iter().collect::<Vec<_>>().join(" and ")
            )));
        }
    }
    Ok(())
}

/// Refuses new incompatible direct lines and policy-gated growth in distinct resolved versions.
fn guard_resolved_copies(
    before: Option<&CargoLock>,
    after: &CargoLock,
    graph: Option<&ResolvedGraph>,
    single_copy: &cooldown_core::SingleCopyPolicy,
    generated: &GeneratedMembers,
) -> Result<()> {
    guard_gated_copies(before, after, single_copy)?;
    let Some(graph) = graph else {
        return Ok(());
    };
    let after_copies = resolved_copies(after);
    let before_copies = before.map(resolved_copies).unwrap_or_default();
    for identity in new_direct_lines(before, after, generated) {
        let (source, name) = &identity;
        if graph
            .packages
            .iter()
            .any(|(id, info)| info.name == *name && info.source == *source && graph.is_direct(id))
        {
            let versions = versions_for_name(&after_copies, &identity).join(" and ");
            let remedy = direct_split_remedy(graph, &identity, before_copies.get(&identity));
            return Err(CoreError::UnacceptableResolve(format!(
                "would resolve direct dependency {name} at another incompatible line ({versions}); {remedy}"
            )));
        }
    }
    Ok(())
}

fn direct_split_remedy(
    graph: &ResolvedGraph,
    identity: &(Option<String>, String),
    before: Option<&BTreeSet<String>>,
) -> String {
    let (source, name) = identity;
    let retained: HashSet<&String> = graph
        .packages
        .iter()
        .filter(|(_, info)| {
            info.name == *name
                && info.source == *source
                && before.is_some_and(|versions| {
                    versions.iter().any(|version| {
                        version::major_key(version) == version::major_key(&info.version)
                    })
                })
        })
        .map(|(id, _)| id)
        .collect();
    let requirers: BTreeSet<String> = graph
        .edges
        .iter()
        .filter(|(id, dependencies)| {
            !graph.generated_roots.contains(*id)
                && dependencies
                    .iter()
                    .any(|dependency| retained.contains(dependency))
        })
        .filter_map(|(id, _)| graph.packages.get(id))
        .map(|info| format!("{} {}", info.name, info.version))
        .collect();
    let attribution = if requirers.is_empty() {
        "a dependency retains the old line".to_string()
    } else {
        format!(
            "the old line is retained by {}",
            requirers.into_iter().collect::<Vec<_>>().join(", ")
        )
    };
    format!(
        "{attribution}; align the retaining dependents' requirements and compatible releases, or keep this candidate held"
    )
}

fn versions_for_name(
    copies: &BTreeMap<(Option<String>, String), BTreeSet<String>>,
    identity: &(Option<String>, String),
) -> Vec<String> {
    copies
        .get(identity)
        .into_iter()
        .flat_map(|versions| versions.iter().cloned())
        .collect()
}

fn reached_after(after: &LockedVersions, graph: Option<&ResolvedGraph>, change: &Change) -> bool {
    if needs_member_graph(change) {
        return graph.is_some_and(|graph| {
            graph.direct_members_reach(
                &change.members,
                &change.package.name,
                change.from.as_str(),
                change.to.as_str(),
            )
        });
    }
    reached(after, change)
}

/// The indices of the `changes` that `lock` and `graph` show at their exact targets.
fn reached_changes(
    changes: &[&Change],
    lock: &CargoLock,
    graph: &ResolvedGraph,
) -> BTreeSet<usize> {
    let versions = lock.crates_io_locked_versions();
    changes
        .iter()
        .enumerate()
        .filter(|(_, change)| reached_after(&versions, Some(graph), change))
        .map(|(index, _)| index)
        .collect()
}

#[async_trait]
impl ToolWrite for CargoTool {
    fn mutation_tool(&self) -> ToolId {
        CARGO_ID
    }

    fn sync_scope(&self) -> SyncScope {
        SyncScope::Repo
    }

    /// Crates of every other registry are skipped before age evaluation.
    fn policy_registry(&self) -> Option<&'static str> {
        Some(CRATES_IO)
    }

    /// A crate name holds ASCII letters, digits, `-` and `_`.
    fn package_name_char(&self) -> fn(char) -> bool {
        |character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
    }

    async fn write_repo_native(
        &self,
        repo_root: &Utf8Path,
        policy: &ResolvedPolicy,
        dry_run: bool,
    ) -> Result<SyncReport> {
        crate::publish_age::write_repo_native(
            repo_root,
            policy,
            &CargoEnvironment::current(),
            dry_run,
        )
    }

    async fn repo_native_policy(&self, repo_root: &Utf8Path) -> Result<Option<NativePolicyLayer>> {
        native_policy_layer(
            repo_root,
            &repo_root.join(crate::CARGO_MANIFEST),
            &CargoEnvironment::current(),
        )
    }

    fn supports_transitive_advance(&self) -> bool {
        // The per-spec `update -p name@from --precise to` pin addresses any locked crate, declared
        // or not.
        true
    }

    fn widens_declared_bounds(&self) -> bool {
        // `RewriteMode::Always` widens every candidate's owning requirements up front.
        true
    }

    fn repins_exact_pins(&self) -> bool {
        // The widen rewrites a member's own requirement that excludes the target, an exact `=`
        // pin included, keeping its operator.
        true
    }

    fn guards_duplicate_copies(&self) -> bool {
        true
    }

    fn target_fallback(&self) -> TargetFallback {
        TargetFallback::LowerThenCurrentLine
    }

    fn mutation_execution(&self) -> MutationExecution<'_> {
        // Publishing an isolated trial needs recovery authority, which coordination only grants
        // where the platform can prove its namespace is private to the current user.
        // Committing to the isolated path on a platform that never grants it would fail every
        // Cargo mutation closed at publication rather than degrade, so those platforms fall
        // back to the in-place trial-and-rollback path every other ecosystem already uses.
        // A non-Git project on a supported platform still fails closed: what it lacks is an
        // authority anchor outside project content, not platform support.
        if RecoveryAuthority::platform_supported() {
            MutationExecution::Isolated(self)
        } else {
            MutationExecution::InPlace
        }
    }

    fn preview_execution(&self) -> MutationExecution<'_> {
        // A preview publishes nothing, so it runs in the staged copy on every platform.
        MutationExecution::Isolated(self)
    }

    async fn ensure_no_pending_mutation(&self, project: &Project) -> Result<()> {
        crate::staging::reject_custom_lockfile(&project.root)?;
        edges::enforce::ensure_no_pending(project)
    }

    async fn mutation_journal(
        &self,
        project: &Project,
        plan: &Plan,
    ) -> Result<ProjectMutationJournal> {
        // Capture the lock and every manifest a rewrite could touch (the root, for
        // `[workspace.dependencies]`, plus each declaring member) so a rejected trial rolls back
        // both the re-lock and any constraint edit.
        let mut relative: BTreeSet<Utf8PathBuf> = BTreeSet::new();
        relative.insert(Utf8PathBuf::from("Cargo.lock"));
        relative.insert(Utf8PathBuf::from("Cargo.toml"));
        for change in &plan.changes {
            for member in &change.members {
                relative.insert(manifest::member_manifest_rel(&member.path));
            }
        }
        // A generated member's manifest is rewritten whenever a move is followed into it, so it
        // is journaled as an output like any declaring member's — and the preimage is what the
        // apply report later compares against to say which projections followed.
        for member in &self.generated_facts(project, None).await?.members {
            relative.insert(manifest::member_manifest_rel(&member.path));
        }
        ProjectMutationJournal::capture(&project.root, relative)
    }

    async fn apply(&self, mutation: &PreparedMutation) -> Result<ApplyReport> {
        let (project, plan, journal) = mutation.parts_for(self)?;
        let mut owned = journal.state_for(journal)?;
        self.apply_plan(project, plan, journal, &mut owned, None)
            .await
    }

    async fn apply_with_observer(
        &self,
        mutation: &PreparedMutation,
        observer: &dyn ApplyObserver,
    ) -> Result<ApplyAttempt> {
        let (project, plan, journal) = mutation.parts_for(self)?;
        // The apply starts from the prepared state and hands back that state, advanced only by its
        // own writes and restores and by the lock each Cargo command wrote, never a capture of the
        // disk, on the in-place path as on a staged copy.
        // A change someone else makes to the write set while the apply runs is never taken for
        // cooldown's own, and a rollback refuses to overwrite it.
        // An edit to the lock made while a Cargo command runs cannot be told apart from Cargo's
        // write.
        let mut owned = journal.state_for(journal)?;
        let report = self
            .apply_plan(project, plan, journal, &mut owned, Some(observer))
            .await;
        let report = match report {
            Err(CoreError::PendingRecovery(detail)) => {
                return Ok(mutation.pending_recovery_attempt(detail));
            }
            report => report,
        };
        mutation.finished_attempt(report, &owned)
    }

    async fn build(&self, project: &Project) -> Result<VerifyReport> {
        self.cargo.build(&project.root).await
    }

    async fn refresh_lock(
        &self,
        project: &Project,
        state: Option<&mut ProjectMutationState>,
    ) -> Result<Option<LockVerifyReport>> {
        // The same preconditions as every other read of the lock: a custom lockfile name is not
        // ours to rewrite, and pending edge-normalization state must be settled first.
        crate::staging::reject_custom_lockfile(&project.root)?;
        edges::enforce::ensure_no_pending(project)?;
        let refresh = self.cargo.refresh_lock(&project.root);
        ProjectMutationState::run_tracked(state, &[Utf8Path::new("Cargo.lock")], refresh)
            .await
            .map(Some)
    }

    fn supports_lock_refresh(&self) -> bool {
        true
    }

    fn lock_reporting(&self) -> LockReporting {
        LockReporting::Paired { lock: "Cargo.lock" }
    }

    async fn lock_report_manifest_paths(&self, project: &Project) -> Result<Vec<Utf8PathBuf>> {
        self.cargo.workspace_manifest_paths(&project.root).await
    }

    fn compare_lock(
        &self,
        project: &Project,
        before: &FileImages,
        after: &FileImages,
    ) -> Result<LockComparison> {
        compare_images(before, after, &project.generated_members)
    }

    /// Only crates.io releases carry an advisory identity, so only a crates.io block counts.
    fn locks_advisory_release(
        &self,
        image: &FileImages,
        name: &str,
        version: &Version,
    ) -> Option<bool> {
        let bytes = image.get(Utf8Path::new("Cargo.lock"))?.as_deref()?;
        let lock = CargoLock::parse(std::str::from_utf8(bytes).ok()?).ok()?;
        Some(lock.package.iter().any(|package| {
            package.is_crates_io()
                && package.name == name
                && package.version.as_deref() == Some(version.as_str())
        }))
    }

    /// Releases the locked nodes Cargo's version-selection conflict names, round by round, until
    /// the lock resolves: `cargo update --workspace` keeps every node the manifests still admit
    /// on its own, so a raised floor that a locked dependent's requirement also binds (handlebars
    /// holding pest 2.9.2 against a path crate's new `pest = "2.9.3"`) never resolves through it.
    async fn refresh_conflicted_lock(
        &self,
        project: &Project,
        state: Option<&mut ProjectMutationState>,
    ) -> Result<Option<LockVerifyReport>> {
        crate::staging::reject_custom_lockfile(&project.root)?;
        edges::enforce::ensure_no_pending(project)?;
        resolve_conflicted_lock(&self.cargo, project, state).await
    }

    async fn recover_pending_mutation(
        &self,
        project: &Project,
        coordination: &cooldown_core::fs::ProjectCoordination,
    ) -> Result<cooldown_core::MutationRecovery> {
        // Every mutation flow calls this before touching the project, so a project that never
        // published a record must settle as unchanged rather than fail closed. Without recovery
        // authority nothing could have been published, and demanding it here would reject every
        // Cargo mutation on the in-place path such a platform selects.
        // Artifacts that are present still require authority: untrusted project bytes cannot
        // authorize restoration.
        if coordination.recovery_authority().is_none()
            && !crate::publication::has_project_recovery_artifacts(
                &project.root.join("Cargo.lock"),
            )?
        {
            return Ok(cooldown_core::MutationRecovery::settled(
                cooldown_core::RecoveryDisposition::Unchanged,
            ));
        }
        let authority = crate::publication::require_recovery_authority(project, coordination)?;
        edges::enforce::recover_pending(project, authority)
    }

    async fn lock_edge_snapshot(&self, project: &Project) -> Result<Option<Vec<u8>>> {
        std::fs::read(project.root.join("Cargo.lock"))
            .map(Some)
            .map_err(Into::into)
    }

    /// Final edge-binding enforcement and run-start-to-final audit.
    async fn normalize_lock_edges(
        &self,
        mutation: &PreparedMutation,
        owned: &mut ProjectMutationState,
        policy: EdgePolicy,
        before: Option<&[u8]>,
        committed: &[EdgeRebind],
    ) -> Result<EdgeNormalizationReport> {
        let (project, _, journal) = mutation.parts_for(self)?;
        let before_lock = before
            .map(|contents| {
                std::str::from_utf8(contents)
                    .map_err(|error| {
                        CoreError::LockUnreadable(format!("Cargo.lock snapshot: {error}"))
                    })
                    .and_then(CargoLock::parse)
            })
            .transpose()?;
        let current_lock = read_lock(project)?;
        let graph = match policy {
            EdgePolicy::None => None,
            EdgePolicy::Preserve => {
                let needs_graph = before_lock.as_ref().is_some_and(|before_lock| {
                    edges::preserve::has_potential_restoration(
                        &edges::LockEdgeView::from_lock(before_lock),
                        &edges::LockEdgeView::from_lock(&current_lock),
                    )
                });
                if needs_graph {
                    Some(run_cargo(owned, self.commands(journal).fresh_metadata(project)).await??)
                } else {
                    None
                }
            }
            // A metadata failure must remain a project error; otherwise requested canonical
            // healing would degrade to a successful no-op.
            EdgePolicy::Canonicalize => {
                Some(run_cargo(owned, self.commands(journal).fresh_metadata(project)).await??)
            }
        };
        let generated = self.generated_facts(project, None).await?;
        let mut result = edges::enforce::enforce(
            self.locked_reader(),
            project,
            owned,
            policy,
            before_lock.as_ref(),
            graph,
            &generated.identities,
            None,
        )
        .await?;
        let final_view = edges::LockEdgeView::from_lock(&read_lock(project)?);
        edges::enforce::reconcile_committed_outcomes(&final_view, &mut result.rebinds, committed);
        Ok(EdgeNormalizationReport {
            rebinds: result.rebinds,
            warnings: Vec::new(),
            incomplete: policy != EdgePolicy::None && result.unverifiable,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    mod seeded_pins;

    #[cfg(unix)]
    mod widen_probe;

    #[cfg(unix)]
    mod rejection_memo;

    #[cfg(unix)]
    mod unlocking_pins;

    #[cfg(unix)]
    mod lockstep_families;

    #[cfg(unix)]
    mod acceptance_steps;

    #[cfg(unix)]
    mod split_completion;

    fn duplicate_guard_lock(versions: &[(&str, &str)]) -> eyre::Result<CargoLock> {
        let mut content = String::new();
        for (name, version) in versions {
            let _ = writedoc! {content, r#"
                [[package]]
                name = "{name}"
                version = "{version}"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            "#};
        }
        Ok(CargoLock::parse(&content)?)
    }

    #[test]
    fn duplicate_guard_rejects_authored_direct_lines_but_not_generated_only() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = Utf8Path::from_path(tmp.path()).ok_or_else(|| eyre::eyre!("utf8 root"))?;
        let mut graph = hakari_workspace(root);
        graph.generated_roots.insert("hack".to_string());
        let before = duplicate_guard_lock(&[("dep", "1.0.0"), ("orphan", "2.0.0")])?;
        let after = duplicate_guard_lock(&[
            ("dep", "1.0.0"),
            ("dep", "2.0.0"),
            ("orphan", "2.0.0"),
            ("orphan", "3.0.0"),
        ])?;
        let error = guard_resolved_copies(
            Some(&before),
            &after,
            Some(&graph),
            &cooldown_core::SingleCopyPolicy::default(),
            &GeneratedMembers::undeclared(),
        )
        .expect_err("authored dep cannot gain an incompatible line");
        assert!(matches!(error, CoreError::UnacceptableResolve(ref detail)
            if detail.contains("direct dependency dep") && detail.contains("1.0.0 and 2.0.0")
            && detail.contains("retained by app 0.1.0")
            && detail.contains("keep this candidate held")));

        // A pre-existing split does not authorize replacing one line with a new incompatible one.
        let standing = duplicate_guard_lock(&[("dep", "1.0.0"), ("dep", "3.0.0")])?;
        assert!(matches!(
            guard_resolved_copies(
                Some(&standing),
                &after,
                Some(&graph),
                &cooldown_core::SingleCopyPolicy::default(),
                &GeneratedMembers::undeclared()
            ),
            Err(CoreError::UnacceptableResolve(_))
        ));

        // Removing the authored declaration leaves only generated projection intent.
        graph
            .edges
            .get_mut("app")
            .expect("app edges")
            .retain(|id| id != "dep");
        guard_resolved_copies(
            Some(&before),
            &after,
            Some(&graph),
            &cooldown_core::SingleCopyPolicy::default(),
            &GeneratedMembers::undeclared(),
        )?;
        Ok(())
    }

    #[test]
    fn duplicate_guard_names_retainers_when_the_direct_dependency_moves() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = Utf8Path::from_path(tmp.path()).ok_or_else(|| eyre::eyre!("utf8 root"))?;
        let mut graph = hakari_workspace(root);
        graph.generated_roots.insert("hack".to_string());
        // The authored edge moves to the new line, while two registry packages keep the old one.
        graph.packages.insert(
            "new-dep".to_string(),
            crate::cargocmd::PkgInfo {
                name: "dep".to_string(),
                version: "2.0.0".to_string(),
                source: Some(crate::cargocmd::CRATES_IO_SOURCE.to_string()),
                path: String::new(),
            },
        );
        graph
            .edges
            .insert("app".to_string(), vec!["new-dep".to_string()]);
        for name in ["retainer-z", "retainer-a"] {
            graph.packages.insert(
                name.to_string(),
                crate::cargocmd::PkgInfo {
                    name: name.to_string(),
                    version: "3.0.0".to_string(),
                    source: Some(crate::cargocmd::CRATES_IO_SOURCE.to_string()),
                    path: String::new(),
                },
            );
            graph
                .edges
                .insert(name.to_string(), vec!["dep".to_string()]);
        }
        // A source-distinct namesake must not be blamed for retaining the registry copy.
        graph.packages.insert(
            "private-dep".to_string(),
            crate::cargocmd::PkgInfo {
                name: "dep".to_string(),
                version: "1.0.0".to_string(),
                source: Some("registry+https://private.example/index".to_string()),
                path: String::new(),
            },
        );
        graph
            .edges
            .insert("orphan".to_string(), vec!["private-dep".to_string()]);
        let before = duplicate_guard_lock(&[("dep", "1.0.0")])?;
        let after = duplicate_guard_lock(&[("dep", "1.0.0"), ("dep", "2.0.0")])?;
        let error = guard_resolved_copies(
            Some(&before),
            &after,
            Some(&graph),
            &cooldown_core::SingleCopyPolicy::default(),
            &GeneratedMembers::undeclared(),
        )
        .expect_err("the direct upgrade must not add an incompatible copy");
        let CoreError::UnacceptableResolve(detail) = error else {
            eyre::bail!("unexpected rejection: {error}");
        };
        assert!(
            detail.contains("retained by retainer-a 3.0.0, retainer-z 3.0.0"),
            "{detail}"
        );
        assert!(
            detail.contains("align the retaining dependents' requirements and compatible releases")
        );
        assert!(detail.contains("keep this candidate held"));
        assert!(!detail.contains("upgrade dep with it"));
        assert!(!detail.contains("hack 0.1.0"));
        assert!(!detail.contains("orphan 2.0.0"));
        Ok(())
    }

    #[test]
    fn duplicate_guard_allows_standing_split_and_ordinary_major_move() -> eyre::Result<()> {
        let before = duplicate_guard_lock(&[("dep", "1.0.0"), ("dep", "2.0.0")])?;
        let after = duplicate_guard_lock(&[("dep", "1.1.0"), ("dep", "2.1.0")])?;
        let policy = cooldown_core::SingleCopyPolicy {
            every_name: true,
            ..Default::default()
        };
        assert!(
            new_direct_lines(Some(&before), &after, &GeneratedMembers::undeclared()).is_empty()
        );
        guard_resolved_copies(
            Some(&before),
            &after,
            None,
            &policy,
            &GeneratedMembers::undeclared(),
        )?;
        let before = duplicate_guard_lock(&[("dep", "1.0.0")])?;
        let after = duplicate_guard_lock(&[("dep", "2.0.0")])?;
        assert!(
            new_direct_lines(Some(&before), &after, &GeneratedMembers::undeclared()).is_empty()
        );
        guard_resolved_copies(
            Some(&before),
            &after,
            None,
            &policy,
            &GeneratedMembers::undeclared(),
        )?;
        Ok(())
    }

    /// A lock of `app` and registry crates, each `(name, version, dependency entries)`.
    fn requirer_lock(packages: &[(&str, &str, &[&str])]) -> eyre::Result<CargoLock> {
        let mut content = String::new();
        for (name, version, dependencies) in packages {
            let source = if *name == "app" {
                String::new()
            } else {
                "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n".to_string()
            };
            let dependencies = serde_json::to_string(dependencies)?;
            let _ = writedoc! {content, r#"
                [[package]]
                name = "{name}"
                version = "{version}"
                {source}dependencies = {dependencies}
            "#};
        }
        Ok(CargoLock::parse(&content)?)
    }

    /// A direct dependency already on its own line beside its dependents' older lines may move to
    /// a newer line: no requirer that shared a line with it is left behind.
    #[test]
    fn duplicate_guard_lets_a_direct_dependency_leave_a_standing_split() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = Utf8Path::from_path(tmp.path()).ok_or_else(|| eyre::eyre!("utf8 root"))?;
        let graph = hakari_workspace(root);
        let before = requirer_lock(&[
            ("app", "0.1.0", &["dep 0.45.0", "extract", "print"]),
            ("extract", "0.12.1", &["dep 0.42.0"]),
            ("print", "0.12.8", &["dep 0.44.0"]),
            ("dep", "0.42.0", &[]),
            ("dep", "0.44.0", &[]),
            ("dep", "0.45.0", &[]),
        ])?;
        let after = requirer_lock(&[
            ("app", "0.1.0", &["dep 0.46.0", "extract", "print"]),
            ("extract", "0.12.1", &["dep 0.42.0"]),
            ("print", "0.12.8", &["dep 0.44.0"]),
            ("dep", "0.42.0", &[]),
            ("dep", "0.44.0", &[]),
            ("dep", "0.46.0", &[]),
        ])?;
        assert!(
            new_direct_lines(Some(&before), &after, &GeneratedMembers::undeclared()).is_empty()
        );
        guard_resolved_copies(
            Some(&before),
            &after,
            Some(&graph),
            &cooldown_core::SingleCopyPolicy::default(),
            &GeneratedMembers::undeclared(),
        )?;
        Ok(())
    }

    /// Moving a direct dependency off a line another requirer keeps is a new split even when the
    /// number of lines stays the same.
    #[test]
    fn duplicate_guard_refuses_leaving_a_shared_line_behind() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = Utf8Path::from_path(tmp.path()).ok_or_else(|| eyre::eyre!("utf8 root"))?;
        let graph = hakari_workspace(root);
        let before = requirer_lock(&[
            ("app", "0.1.0", &["dep 2.0.0", "lower", "sharer"]),
            ("lower", "1.0.0", &["dep 1.0.0"]),
            ("sharer", "1.0.0", &["dep 2.0.0"]),
            ("dep", "1.0.0", &[]),
            ("dep", "2.0.0", &[]),
        ])?;
        // `lower` moves onto the new line with `app`, so 1.x disappears while `sharer` keeps 2.x.
        let after = requirer_lock(&[
            ("app", "0.1.0", &["dep 3.0.0", "lower", "sharer"]),
            ("lower", "2.0.0", &["dep 3.0.0"]),
            ("sharer", "1.0.0", &["dep 2.0.0"]),
            ("dep", "2.0.0", &[]),
            ("dep", "3.0.0", &[]),
        ])?;
        let result = guard_resolved_copies(
            Some(&before),
            &after,
            Some(&graph),
            &cooldown_core::SingleCopyPolicy::default(),
            &GeneratedMembers::undeclared(),
        );
        assert!(
            matches!(&result, Err(CoreError::UnacceptableResolve(detail)) if detail.contains("another incompatible line")),
            "{result:?}"
        );
        // A requirer that did not depend on the crate before and lands on the new line splits it
        // as well.
        let before = requirer_lock(&[
            ("app", "0.1.0", &["dep 2.0.0", "lower"]),
            ("lower", "1.0.0", &["dep 1.0.0"]),
            ("dep", "1.0.0", &[]),
            ("dep", "2.0.0", &[]),
        ])?;
        let after = requirer_lock(&[
            ("app", "0.1.0", &["dep 2.0.0", "lower", "newcomer"]),
            ("lower", "1.0.0", &["dep 1.0.0"]),
            ("newcomer", "1.0.0", &["dep 3.0.0"]),
            ("dep", "1.0.0", &[]),
            ("dep", "2.0.0", &[]),
            ("dep", "3.0.0", &[]),
        ])?;
        assert!(
            !new_direct_lines(Some(&before), &after, &GeneratedMembers::undeclared()).is_empty()
        );
        Ok(())
    }

    /// Each version of a requirer keeps its own lines: an unchanged version left on the old
    /// line splits from the member even when another version of its name moved along.
    #[test]
    fn duplicate_guard_tells_coexisting_requirer_versions_apart() -> eyre::Result<()> {
        let before = requirer_lock(&[
            ("app", "0.1.0", &["dep 1.0.0", "wrapper 1.0.0"]),
            ("wrapper", "1.0.0", &["dep 1.0.0"]),
            ("other", "1.0.0", &["wrapper 2.0.0"]),
            ("wrapper", "2.0.0", &["dep 2.0.0"]),
            ("dep", "1.0.0", &[]),
            ("dep", "2.0.0", &[]),
        ])?;
        let after = requirer_lock(&[
            ("app", "0.1.0", &["dep 3.0.0", "wrapper 1.0.0"]),
            ("wrapper", "1.0.0", &["dep 1.0.0"]),
            ("other", "1.0.0", &["wrapper 3.0.0"]),
            ("wrapper", "3.0.0", &["dep 3.0.0"]),
            ("dep", "1.0.0", &[]),
            ("dep", "3.0.0", &[]),
        ])?;
        assert!(
            !new_direct_lines(Some(&before), &after, &GeneratedMembers::undeclared()).is_empty()
        );
        Ok(())
    }

    /// A dependency moving onto the new line together with the member is the same requirer in
    /// its new version, so the pair stays together and no split is reported.
    #[test]
    fn duplicate_guard_lets_a_requirer_move_along_with_the_member() -> eyre::Result<()> {
        let before = requirer_lock(&[
            ("app", "0.1.0", &["dep 1.0.0", "follower", "holder"]),
            ("follower", "0.3.0", &["dep 1.0.0"]),
            ("holder", "1.0.0", &["dep 0.9.0"]),
            ("dep", "0.9.0", &[]),
            ("dep", "1.0.0", &[]),
        ])?;
        let after = requirer_lock(&[
            ("app", "0.1.0", &["dep 2.0.0", "follower", "holder"]),
            ("follower", "0.4.0", &["dep 2.0.0"]),
            ("holder", "1.0.0", &["dep 0.9.0"]),
            ("dep", "0.9.0", &[]),
            ("dep", "2.0.0", &[]),
        ])?;
        assert!(
            new_direct_lines(Some(&before), &after, &GeneratedMembers::undeclared()).is_empty()
        );
        Ok(())
    }

    #[test]
    fn duplicate_guard_uses_cargo_zero_major_compatibility() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = Utf8Path::from_path(tmp.path()).ok_or_else(|| eyre::eyre!("utf8 root"))?;
        let graph = hakari_workspace(root);
        for (baseline, target, incompatible) in [
            ("0.136.1", "0.136.2", false),
            ("0.136.1", "0.137.1", true),
            ("0.0.1", "0.0.2", true),
        ] {
            let before = duplicate_guard_lock(&[("dep", baseline)])?;
            let after = duplicate_guard_lock(&[("dep", baseline), ("dep", target)])?;
            let result = guard_resolved_copies(
                Some(&before),
                &after,
                Some(&graph),
                &cooldown_core::SingleCopyPolicy::default(),
                &GeneratedMembers::undeclared(),
            );
            assert_eq!(result.is_err(), incompatible, "{baseline} and {target}");
        }
        Ok(())
    }

    #[test]
    fn duplicate_guard_flag_rejects_transitive_versions_in_same_compatible_line() -> eyre::Result<()>
    {
        let before = duplicate_guard_lock(&[("dep", "1.0.0")])?;
        let after = duplicate_guard_lock(&[("dep", "1.0.0"), ("dep", "1.1.0")])?;
        assert!(
            new_direct_lines(Some(&before), &after, &GeneratedMembers::undeclared()).is_empty()
        );
        guard_resolved_copies(
            Some(&before),
            &after,
            None,
            &cooldown_core::SingleCopyPolicy::default(),
            &GeneratedMembers::undeclared(),
        )?;
        let policy = cooldown_core::SingleCopyPolicy {
            every_name: true,
            ..Default::default()
        };
        assert!(
            matches!(guard_resolved_copies(Some(&before), &after, None, &policy, &GeneratedMembers::undeclared()),
            Err(CoreError::UnacceptableResolve(detail)) if detail.contains("--fail-on-new-duplicate"))
        );
        Ok(())
    }

    #[test]
    fn duplicate_guard_covers_authored_dependencies_outside_crates_io() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = Utf8Path::from_path(tmp.path()).ok_or_else(|| eyre::eyre!("utf8 root"))?;
        // The direct-dependency invariant also covers private registries, Git and path sources.
        for source in [
            Some("registry+https://private.example/index"),
            Some("git+https://example.com/repo#abc"),
            None,
        ] {
            let mut graph = hakari_workspace(root);
            graph
                .packages
                .get_mut("dep")
                .ok_or_else(|| eyre::eyre!("missing direct crate"))?
                .source = source.map(str::to_string);
            let mut before = duplicate_guard_lock(&[("dep", "1.0.0")])?;
            let mut after = duplicate_guard_lock(&[("dep", "1.0.0"), ("dep", "2.0.0")])?;
            for package in before.package.iter_mut().chain(&mut after.package) {
                package.source = source.map(str::to_string);
            }
            assert!(matches!(
                guard_resolved_copies(
                    Some(&before),
                    &after,
                    Some(&graph),
                    &cooldown_core::SingleCopyPolicy::default(),
                    &GeneratedMembers::undeclared()
                ),
                Err(CoreError::UnacceptableResolve(_))
            ));
        }
        Ok(())
    }

    #[test]
    fn seed_rejects_a_target_slot_drive_by_while_the_original_line_survives() -> eyre::Result<()> {
        let before = duplicate_guard_lock(&[("dep", "1.0.0")])?;
        let after = duplicate_guard_lock(&[("dep", "1.0.0"), ("dep", "2.2.0")])?;
        assert!(seed_has_drive_by(
            &before,
            &after,
            &[PlannedNodeMove {
                name: "dep".to_string(),
                from: "1.0.0".to_string(),
                to: "2.1.0".to_string()
            }]
        ));
        Ok(())
    }

    #[test]
    fn duplicate_guard_keeps_source_baselines_and_direct_intent_separate() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = Utf8Path::from_path(tmp.path()).ok_or_else(|| eyre::eyre!("utf8 root"))?;
        let graph = hakari_workspace(root);
        let mut before = duplicate_guard_lock(&[("dep", "1.0.0"), ("dep", "2.0.0")])?;
        before
            .package
            .get_mut(1)
            .ok_or_else(|| eyre::eyre!("private package"))?
            .source = Some("registry+https://private.example/index".to_string());
        let mut after = duplicate_guard_lock(&[("dep", "1.0.0"), ("dep", "2.0.0")])?;
        after
            .package
            .get_mut(1)
            .ok_or_else(|| eyre::eyre!("private package"))?
            .source = Some("registry+https://private.example/index".to_string());
        after
            .package
            .extend(duplicate_guard_lock(&[("dep", "2.0.0")])?.package);
        assert!(matches!(
            guard_resolved_copies(
                Some(&before),
                &after,
                Some(&graph),
                &cooldown_core::SingleCopyPolicy::default(),
                &GeneratedMembers::undeclared()
            ),
            Err(CoreError::UnacceptableResolve(_))
        ));
        let mut private_move = duplicate_guard_lock(&[("dep", "1.0.0"), ("dep", "2.0.0")])?;
        private_move
            .package
            .get_mut(1)
            .ok_or_else(|| eyre::eyre!("private package"))?
            .source = Some("registry+https://private.example/index".to_string());
        private_move
            .package
            .get_mut(1)
            .ok_or_else(|| eyre::eyre!("private package"))?
            .version = Some("3.0.0".to_string());
        guard_resolved_copies(
            Some(&before),
            &private_move,
            Some(&graph),
            &cooldown_core::SingleCopyPolicy::default(),
            &GeneratedMembers::undeclared(),
        )?;
        // A newly split private line has no authored direct intent in the crates.io graph.
        for lock in [&mut before, &mut private_move] {
            let mut extra = duplicate_guard_lock(&[("dep", "4.0.0")])?;
            for package in &mut extra.package {
                package.source = Some("registry+https://private.example/index".to_string());
            }
            lock.package.extend(extra.package);
        }
        assert!(
            !new_direct_lines(
                Some(&before),
                &private_move,
                &GeneratedMembers::undeclared()
            )
            .is_empty()
        );
        guard_resolved_copies(
            Some(&before),
            &private_move,
            Some(&graph),
            &cooldown_core::SingleCopyPolicy::default(),
            &GeneratedMembers::undeclared(),
        )?;
        Ok(())
    }

    /// Remediation may restore a pre-existing line that an earlier batch temporarily removed.
    #[cfg(unix)]
    #[tokio::test]
    async fn duplicate_guard_uses_the_run_snapshot_across_batches() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = Utf8Path::from_path(tmp.path()).ok_or_else(|| eyre::eyre!("utf8 root"))?;
        let (project, tool) = atomic_fixture(root, "")?;
        let initial = indoc! {r#"
            version = 3
            [[package]]
            name = "dep"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"
            [[package]]
            name = "dep"
            version = "2.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"
        "#};
        // The batch starts from a lock that an earlier one left with a single copy.
        std::fs::write(
            root.join("Cargo.lock"),
            indoc! {r#"
                version = 3
                [[package]]
                name = "dep"
                version = "2.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            "#},
        )?;
        let journal = ProjectMutationJournal::capture(root, [Utf8Path::new("Cargo.lock")])?;
        let after = CargoLock::parse(initial)?;
        let mut plan = Plan {
            single_copy: cooldown_core::SingleCopyPolicy {
                every_name: true,
                ..cooldown_core::SingleCopyPolicy::default()
            },
            ..Plan::default()
        };
        let guard = async |plan: &Plan| {
            let graph = Some(hakari_workspace(root));
            tool.guard_after_resolve(&project, &journal, &after, graph, plan, None)
                .await
        };
        assert!(matches!(
            guard(&plan).await,
            Err(CoreError::UnacceptableResolve(_))
        ));
        plan.initial_lock_snapshot = Some(Arc::from(initial.as_bytes()));
        guard(&plan).await?;
        Ok(())
    }

    /// A project whose settled lock holds a `beta` 3.0.0 for `alpha` beside the 2.3.0 that `app`
    /// declares under an inherited alias.
    #[cfg(unix)]
    fn alias_split_fixture(root: &Utf8Path) -> eyre::Result<(Project, CargoTool)> {
        let (project, tool) = atomic_fixture(root, "")?;
        std::fs::write(
            root.join("Cargo.toml"),
            indoc! {r#"
                [workspace]
                [workspace.dependencies]
                runtime = { package = "beta", version = "2" }
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"
                [dependencies]
                alpha = "2"
                runtime.workspace = true
            "#},
        )?;
        std::fs::write(
            root.join("Cargo.lock.settled"),
            indoc! {r#"
                version = 4

                [[package]]
                name = "app"
                version = "0.1.0"
                dependencies = ["alpha", "beta 2.3.0"]

                [[package]]
                name = "alpha"
                version = "2.2.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"
                checksum = "cc"
                dependencies = ["beta 3.0.0"]

                [[package]]
                name = "beta"
                version = "2.3.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"
                checksum = "bb"

                [[package]]
                name = "beta"
                version = "3.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            "#},
        )?;
        std::fs::write(
            root.join("metadata.json"),
            indoc! {r#"
                {
                    "packages": [
                        {"id":"app", "name":"app", "version":"0.1.0",
                         "manifest_path":"/repo/Cargo.toml", "dependencies":[
                            {"name":"beta", "rename":"runtime", "req":"^2"},
                            {"name":"alpha", "req":"^2"}]},
                        {"id":"beta", "name":"beta", "version":"2.3.0",
                         "source":"registry+https://github.com/rust-lang/crates.io-index"},
                        {"id":"alpha", "name":"alpha", "version":"2.2.0",
                         "source":"registry+https://github.com/rust-lang/crates.io-index"},
                        {"id":"beta-new", "name":"beta", "version":"3.0.0",
                         "source":"registry+https://github.com/rust-lang/crates.io-index"}
                    ],
                    "workspace_members":["app"], "workspace_root":"/repo",
                    "resolve":{"nodes":[
                        {"id":"app", "deps":[{"name":"runtime", "pkg":"beta"},
                            {"name":"alpha", "pkg":"alpha"}]},
                        {"id":"alpha", "deps":[{"name":"beta", "pkg":"beta-new"}]},
                        {"id":"beta", "deps":[]}, {"id":"beta-new", "deps":[]}
                    ]}
                }
            "#},
        )?;
        std::fs::write(
            root.join("fake-cargo.sh"),
            indoc! {r#"
                #!/bin/sh
                case "$1" in
                  update) cp Cargo.lock.settled Cargo.lock; exit 0 ;;
                  metadata) cp Cargo.lock.settled Cargo.lock; cat metadata.json; exit 0 ;;
                esac
                exit 1
            "#},
        )?;
        Ok((project, tool))
    }

    /// The inherited alias is authored intent even when only its sibling is in the plan.
    ///
    /// The settled lock keeps the alias's own `beta` 2.3.0, so only the duplicate guard, not the
    /// acceptance rule, has a reason to refuse it.
    /// A plan that allows the split, as `fix` does, lands the same resolve.
    #[cfg(unix)]
    #[tokio::test]
    async fn duplicate_guard_apply_rejects_inherited_alias_split() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = Utf8Path::from_path(tmp.path()).ok_or_else(|| eyre::eyre!("utf8 root"))?;
        let (project, tool) = alias_split_fixture(root)?;
        let plan = Plan {
            changes: vec![Change {
                direct: false,
                ..change("alpha", "2.3.0", "2.2.0", true)
            }],
            ..Default::default()
        };
        let lock = std::fs::read(root.join("Cargo.lock"))?;
        let journal = tool.mutation_journal(&project, &plan).await?;
        let mut owned = journal.state_for(&journal)?;
        let error = tool
            .apply_plan(&project, &plan, &journal, &mut owned, None)
            .await
            .expect_err("settled authored sibling split must trigger candidate isolation");
        assert!(matches!(error, CoreError::UnacceptableResolve(detail)
            if detail.contains("direct dependency beta") && detail.contains("2.3.0 and 3.0.0")
            && detail.contains("retained by app 0.1.0")
            && detail.contains("keep this candidate held")
            && !detail.contains("keep beta held")));
        assert!(tool.guards_duplicate_copies());

        std::fs::write(root.join("Cargo.lock"), lock)?;
        let fixing = Plan {
            allow_direct_splits: true,
            ..plan
        };
        let journal = tool.mutation_journal(&project, &fixing).await?;
        let mut owned = journal.state_for(&journal)?;
        let report = tool
            .apply_plan(&project, &fixing, &journal, &mut owned, None)
            .await?;
        assert!(
            fixing
                .changes
                .iter()
                .all(|change| report.applied.contains(change)),
            "{report:?}"
        );
        Ok(())
    }
    // Only [`InPlaceCargoFamilyWriter`] implements a trait here, and it is Unix-only.
    #[cfg(unix)]
    use async_trait::async_trait;
    use camino::Utf8PathBuf;
    use color_eyre::eyre;
    use cooldown_adapter_util::skipped_on_apply_error;
    use cooldown_core::CoreError;
    use indoc::{formatdoc, indoc, writedoc};
    use std::fmt::Write as _;

    /// A two-member workspace under a temp root, as `cargo metadata` would describe it, whose
    /// `hack` member's manifest carries the hakari marker and mirrors `dep`; `app` declares `dep`
    /// too, while `orphan` is the hack's alone.
    fn hakari_workspace(root: &Utf8Path) -> ResolvedGraph {
        std::fs::create_dir_all(root.join("crates/app")).expect("app dir");
        std::fs::create_dir_all(root.join("crates/hack")).expect("hack dir");
        std::fs::write(
            root.join("crates/app/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "app"

                [dependencies]
                dep = "1"
            "#},
        )
        .expect("app manifest");
        std::fs::write(
            root.join("crates/hack/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "hack"

                ### BEGIN HAKARI SECTION
                [dependencies]
                dep = "1"
                orphan = "2"
                ### END HAKARI SECTION
            "#},
        )
        .expect("hack manifest");
        // A Windows temp root carries backslashes, which are escapes inside a JSON string.
        let root = serde_json::to_string(root.as_str()).expect("json root");
        let root = root.trim_matches('"');
        let json = formatdoc! {r#"{{
            "packages": [
                {{"id": "app", "name": "app", "version": "0.1.0",
                 "manifest_path": "{root}/crates/app/Cargo.toml",
                 "dependencies": [{{"name": "dep", "req": "^1"}}, {{"name": "hack", "req": "^0.1"}}]}},
                {{"id": "hack", "name": "hack", "version": "0.1.0",
                 "manifest_path": "{root}/crates/hack/Cargo.toml",
                 "dependencies": [{{"name": "dep", "req": "^1"}}, {{"name": "orphan", "req": "^2"}}]}},
                {{"id": "dep", "name": "dep", "version": "1.0.0",
                 "source": "registry+https://github.com/rust-lang/crates.io-index"}},
                {{"id": "orphan", "name": "orphan", "version": "2.0.0",
                 "source": "registry+https://github.com/rust-lang/crates.io-index"}}
            ],
            "workspace_members": ["app", "hack"],
            "workspace_root": "{root}",
            "resolve": {{"nodes": [
                {{"id": "app", "deps": [{{"name": "dep", "pkg": "dep"}}, {{"name": "hack", "pkg": "hack"}}]}},
                {{"id": "hack", "deps": [{{"name": "dep", "pkg": "dep"}}, {{"name": "orphan", "pkg": "orphan"}}]}},
                {{"id": "dep", "deps": []}},
                {{"id": "orphan", "deps": []}}
            ]}}
        }}"#};
        crate::cargocmd::Cargo::build_graph_from_json(&json)
    }

    fn hakari_project(root: &Utf8Path, generated: cooldown_core::GeneratedMembers) -> Project {
        Project {
            root: root.to_owned(),
            kind: CARGO_ID,
            manifest: root.join("Cargo.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: generated,
        }
    }

    /// Without a declaration the marker earns a hint that names the member, counts the
    /// declarations about to be proposed as upgrades, and spells the declaration to make.
    #[test]
    fn undeclared_hakari_member_earns_a_hint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let graph = hakari_workspace(root);
        let project = hakari_project(root, cooldown_core::GeneratedMembers::undeclared());

        let facts = generated_facts(&project, &graph);

        assert_eq!(facts.members, []);
        let [hint] = facts.notices.as_slice() else {
            panic!("one hint: {:?}", facts.notices);
        };
        assert_eq!(hint.kind, DiagnosticKind::Config);
        assert_eq!(hint.path.as_deref(), Some("crates/hack/Cargo.toml"));
        assert!(hint.message.contains("member `hack`"), "{}", hint.message);
        assert!(
            hint.message.contains("2 dependency declarations"),
            "{}",
            hint.message
        );
        assert!(
            hint.message.contains(r#"generated-members = ["hack"]"#),
            "{}",
            hint.message
        );
    }

    /// An explicit empty declaration is the user's decision that every member is authored: no
    /// hint, no followers.
    #[test]
    fn explicit_empty_declaration_silences_the_hint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let graph = hakari_workspace(root);
        let project = hakari_project(root, cooldown_core::GeneratedMembers::declared(Vec::new()));

        let facts = generated_facts(&project, &graph);

        assert_eq!(facts.members, []);
        assert!(facts.notices.is_empty(), "{:?}", facts.notices);
    }

    /// Declared, the member resolves to its manifest for the follower rewrite and the projection's
    /// stale line — a crate nothing authored reaches — is reported for regeneration.
    #[test]
    fn declared_hakari_member_reports_its_stale_projection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let generated = cooldown_core::GeneratedMembers::declared(vec!["hack".to_string()]);
        // The fixture graph is built undeclared; mark the member generated the way the adapter's
        // read does under the declaration.
        let graph = {
            let mut raw_graph = hakari_workspace(root);
            let manifest = std::fs::read_to_string(root.join("crates/hack/Cargo.toml"))
                .expect("hack manifest");
            assert!(manifest.contains(HAKARI_SECTION_MARKER));
            raw_graph.generated_roots.insert("hack".to_string());
            raw_graph
        };
        let project = hakari_project(root, generated);

        let facts = generated_facts(&project, &graph);

        assert_eq!(
            facts.members,
            vec![MemberRef {
                name: "hack".to_string(),
                path: "crates/hack".to_string()
            }]
        );
        let [stale] = facts.notices.as_slice() else {
            panic!("one staleness notice: {:?}", facts.notices);
        };
        assert_eq!(stale.kind, DiagnosticKind::StaleLock);
        assert_eq!(stale.path.as_deref(), Some("crates/hack/Cargo.toml"));
        assert!(stale.message.contains("`hack`"), "{}", stale.message);
        assert!(stale.message.contains("orphan 2.0.0"), "{}", stale.message);
        assert!(
            !stale.message.contains("dep 1.0.0"),
            "a line an authored member reaches is not stale: {}",
            stale.message
        );
        assert!(stale.message.contains("regenerate"), "{}", stale.message);
    }

    /// A change attributed only to a generated member (a node its projection alone holds) has
    /// no author to widen, so nothing but the projection's own crates.io line follows it.
    #[test]
    fn widen_and_follow_never_widens_a_generated_member_as_an_author() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::create_dir_all(root.join("hack")).expect("mkdir");
        std::fs::write(
            root.join("Cargo.toml"),
            indoc! {r#"
                [workspace]
                members = ["hack"]

                [workspace.dependencies]
                foo = "1"
            "#},
        )
        .expect("root");
        std::fs::write(
            root.join("hack/Cargo.toml"),
            indoc! {r#"
                [dependencies]
                foo = { git = "https://example.com/foo", rev = "abc", version = "1" }
                foo-crates = { package = "foo", version = "1" }
            "#},
        )
        .expect("hack");
        let hack = MemberRef {
            name: "hack".to_string(),
            path: "hack".to_string(),
        };
        let mut planned = change("foo", "1.0.0", "2.0.0", false);
        planned.members = vec![hack.clone()];

        let rewrite = widen_and_follow(
            root,
            &planned,
            std::slice::from_ref(&hack),
            RewriteMode::Auto,
            manifest::write_to(root),
        )
        .expect("rewrite");

        assert_eq!(rewrite.modified, vec![Utf8PathBuf::from("hack/Cargo.toml")]);
        let hack_after = std::fs::read_to_string(root.join("hack/Cargo.toml")).expect("read");
        assert!(
            hack_after.contains(r#"rev = "abc", version = "1""#),
            "{hack_after}"
        );
        assert!(
            hack_after.contains(r#"foo-crates = { package = "foo", version = "2.0.0" }"#),
            "{hack_after}"
        );
        let root_after = std::fs::read_to_string(root.join("Cargo.toml")).expect("read");
        assert!(
            root_after.contains(r#"foo = "1""#),
            "no member inherits it: {root_after}"
        );
    }

    /// A projection-retained node follows to the nearest authored line above it — the line its
    /// requirers moved to — and to the highest when every authored line is below it.
    #[test]
    fn companion_target_picks_the_nearest_authored_line_above() {
        let authored = [
            "0.22.1".to_string(),
            "0.20.0".to_string(),
            "0.19.3".to_string(),
        ];
        assert_eq!(companion_target(&authored, "0.19.15"), Some("0.20.0"));
        assert_eq!(companion_target(&authored, "0.21.0"), Some("0.22.1"));
        assert_eq!(companion_target(&authored, "0.23.0"), Some("0.22.1"));
        assert_eq!(companion_target(&[], "0.19.15"), None);
    }

    #[test]
    fn advisory_ecosystem_matches_osv() {
        let cache = tempfile::tempdir().expect("cache");
        let tool = CargoTool::from_http(
            SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default()).expect("http"),
        );
        assert_eq!(tool.capabilities().advisory_ecosystem, Some("crates.io"));
    }

    fn lock_with(packages: &[(&str, &str)]) -> CargoLock {
        let sourced: Vec<(&str, &str, &str)> = packages
            .iter()
            .map(|(name, version)| {
                (
                    *name,
                    *version,
                    "registry+https://github.com/rust-lang/crates.io-index",
                )
            })
            .collect();
        lock_with_sources(&sourced)
    }

    fn lock_with_sources(packages: &[(&str, &str, &str)]) -> CargoLock {
        let mut content = String::from("version = 4\n");
        for (name, version, source) in packages {
            let _ = writedoc! {content, r#"

                [[package]]
                name = "{name}"
                version = "{version}"
                source = "{source}"
            "#};
        }
        CargoLock::parse(&content).expect("lock parses")
    }

    /// A per-change widen that bound the change's own declaration past its target on the
    /// target's line overshot; any other violation, or a move short of or beside the target, did
    /// not.
    #[test]
    fn only_a_move_of_the_own_declaration_past_the_target_overshoots() {
        let zip = change("zip", "8.6.0", "9.5.0", false);
        let moved = |name: &str, from: &str, to: Option<&str>| Violation::DeclaredMoved {
            name: name.to_string(),
            from: from.to_string(),
            to: to.map(str::to_string),
        };

        assert!(moved("zip", "8.6.0", Some("9.7.3")).overshoots(&zip));
        // Another crate, another starting version, the target itself, another line, and leaving
        // the lock are no overshoot of this change.
        assert!(!moved("flate2", "8.6.0", Some("9.7.3")).overshoots(&zip));
        assert!(!moved("zip", "7.0.0", Some("9.7.3")).overshoots(&zip));
        assert!(!moved("zip", "8.6.0", Some("9.5.0")).overshoots(&zip));
        assert!(!moved("zip", "8.6.0", Some("10.0.0")).overshoots(&zip));
        assert!(!moved("zip", "8.6.0", None).overshoots(&zip));
        let split = Violation::DirectSplit {
            name: "zip".to_string(),
            versions: vec!["8.6.0".to_string(), "9.5.0".to_string()],
            retainers: Vec::new(),
            movers: Vec::new(),
        };
        assert!(!split.overshoots(&zip));
    }

    /// A plan of `changes` under the default policies.
    #[cfg(unix)]
    fn plan_of(changes: &[Change]) -> Plan {
        Plan {
            changes: changes.to_vec(),
            ..Plan::default()
        }
    }

    fn change(name: &str, from: &str, to: &str, downgrade: bool) -> Change {
        Change {
            package: PackageId::new(CARGO_ID, name, Some(CRATES_IO.to_string())),
            from: Version::new(from),
            to: Version::new(to),
            kind: cooldown_core::UpdateKind::Minor,
            downgrade,
            direct: true,
            members: Vec::new(),
        }
    }

    /// A widen checkpoint is restored only while its files hold what the apply expects there: a
    /// lock someone edited after the widen keeps the edit, and the widen stays rather than being
    /// restored around it, until the lock holds the expected bytes again.
    #[test]
    fn a_widen_checkpoint_restore_refuses_a_file_edited_since() -> eyre::Result<()> {
        const MANIFEST: &str = indoc! {r#"
            [package]
            name = "app"

            [dependencies]
            dep = "1"
        "#};
        const WIDENED: &str = indoc! {r#"
            [package]
            name = "app"

            [dependencies]
            dep = "2"
        "#};
        const LOCK: &str = "version = 4\n";
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 root"))?;
        std::fs::write(root.join("Cargo.toml"), MANIFEST)?;
        std::fs::write(root.join("Cargo.lock"), LOCK)?;
        let project = Project {
            root: root.to_owned(),
            kind: CARGO_ID,
            manifest: root.join("Cargo.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let journal = ProjectMutationJournal::capture(
            root,
            [Utf8Path::new("Cargo.toml"), Utf8Path::new("Cargo.lock")],
        )?;
        let mut owned = journal.state_for(&journal)?;
        let checkpoint = widen_checkpoint(&project, &owned, &[], &[])?;
        owned.write_owned(Utf8Path::new("Cargo.toml"), WIDENED.as_bytes())?;

        // Someone edits the lock after the widen: the restore refuses before writing anything.
        std::fs::write(root.join("Cargo.lock"), "# edited\n")?;
        let error = restore_checkpoint(&project, &journal, &mut owned, &checkpoint)
            .err()
            .ok_or_else(|| eyre::eyre!("a drifted checkpoint file must refuse the restore"))?;
        assert!(matches!(error, CoreError::LockConflict(_)), "{error:?}");
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.lock"))?,
            "# edited\n"
        );
        assert_eq!(std::fs::read_to_string(root.join("Cargo.toml"))?, WIDENED);

        // With the expected lock back, the same checkpoint restores the widened manifest.
        std::fs::write(root.join("Cargo.lock"), LOCK)?;
        restore_checkpoint(&project, &journal, &mut owned, &checkpoint)?;
        assert_eq!(std::fs::read_to_string(root.join("Cargo.toml"))?, MANIFEST);
        Ok(())
    }

    /// The project of an isolated mutation that never publishes, so a test can run an apply
    /// through [`ToolWrite::apply_with_observer`], which takes only isolated mutations on Unix.
    #[cfg(unix)]
    struct UnpublishedStage(Project);

    #[cfg(unix)]
    #[async_trait]
    impl cooldown_core::IsolatedMutation for UnpublishedStage {
        fn project(&self) -> &Project {
            &self.0
        }

        fn accepted_state(&self) -> Result<cooldown_core::AcceptedProjectState> {
            Err(CoreError::System(
                "the test stage never publishes".to_string(),
            ))
        }

        async fn publish(
            &self,
            _accepted: &cooldown_core::AcceptedProjectState,
        ) -> Result<cooldown_core::AcceptedPublication> {
            Err(CoreError::System(
                "the test stage never publishes".to_string(),
            ))
        }
    }

    /// An observer of an apply that reports nothing.
    #[cfg(unix)]
    struct Unobserved;

    #[cfg(unix)]
    impl ApplyObserver for Unobserved {}

    /// A finished apply attempt with the mutation it was prepared as.
    #[cfg(unix)]
    struct FinishedApply {
        mutation: PreparedMutation,
        report: Result<ApplyReport>,
        /// The state the apply handed back, which a rollback is judged against.
        postimage: ProjectMutationState,
    }

    /// Applies `plan` to `project` as a run does, through [`ToolWrite::apply_with_observer`].
    #[cfg(unix)]
    async fn apply_attempt(
        tool: &CargoTool,
        project: &Project,
        plan: &Plan,
        observer: &dyn ApplyObserver,
    ) -> eyre::Result<FinishedApply> {
        let stage: Box<dyn cooldown_core::IsolatedMutation> =
            Box::new(UnpublishedStage(project.clone()));
        let mutation =
            PreparedMutation::prepare_isolated(tool, &stage.mutation_project(), plan).await?;
        let attempt = tool.apply_with_observer(&mutation, observer).await?;
        match attempt.into_outcome_for(&mutation)? {
            cooldown_core::ApplyAttemptOutcome::Finished { report, postimage } => {
                Ok(FinishedApply {
                    mutation,
                    report,
                    postimage: *postimage,
                })
            }
            cooldown_core::ApplyAttemptOutcome::PendingRecovery { detail } => {
                Err(eyre::eyre!("the apply kept recovery evidence: {detail}"))
            }
        }
    }

    /// A same-family writer that prepares mutations in place, standing in for a rogue adapter.
    ///
    /// Only the isolated execution mode rejects a mutation this produced, so the tests using it
    /// are Unix-only.
    #[cfg(unix)]
    struct InPlaceCargoFamilyWriter;

    #[cfg(unix)]
    #[async_trait]
    impl ToolWrite for InPlaceCargoFamilyWriter {
        fn mutation_tool(&self) -> ToolId {
            CARGO_ID
        }

        async fn mutation_journal(
            &self,
            project: &Project,
            _plan: &Plan,
        ) -> Result<ProjectMutationJournal> {
            ProjectMutationJournal::capture(
                &project.root,
                [Utf8Path::new("Cargo.toml"), Utf8Path::new("Cargo.lock")],
            )
        }

        async fn apply(&self, mutation: &PreparedMutation) -> Result<ApplyReport> {
            mutation.parts_for(self)?;
            Ok(ApplyReport::default())
        }

        async fn apply_with_observer(
            &self,
            mutation: &PreparedMutation,
            _observer: &dyn ApplyObserver,
        ) -> Result<ApplyAttempt> {
            // The apply writes nothing, so the prepared state is the state it leaves.
            let journal = mutation.journal();
            let prepared = journal.state_for(journal)?;
            mutation.finished_attempt(self.apply(mutation).await, &prepared)
        }

        async fn build(&self, _project: &Project) -> Result<VerifyReport> {
            Ok(VerifyReport {
                ok: true,
                detail: String::new(),
            })
        }
    }

    #[test]
    fn candidate_metadata_derives_the_same_locked_release_shape() {
        let published_at = "2026-01-02T03:04:05Z".parse().expect("valid timestamp");
        let dep = Dependency {
            package: PackageId::new(CARGO_ID, "serde", Some(CRATES_IO.to_string())),
            advisory_identity: Some("serde".to_string()),
            current: Version::new("1.0.200"),
            current_quality: ReleaseQuality::Stable,
            direct: true,
            artifacts: Vec::new(),
            graph_floor: None,
            graph_ceiling: None,
            declared_bound: None,
            members: Vec::new(),
            pinned: false,
            hold_edges: Vec::new(),
        };
        let releases = [Release {
            version: dep.current.clone(),
            order: ReleaseOrder(vec![42]),
            major: version::major_key(dep.current.as_str()),
            major_number: version::major_number(dep.current.as_str()),
            kind_from_current: Some(UpdateKind::Patch),
            beyond_declared_bound: false,
            beyond_latest_tag: false,
            needs_rust: None,
            published_at: Some(published_at),
            yanked: true,
            quality: ReleaseQuality::Prerelease,
        }];

        let locked = derive_locked_release(&dep, &releases).expect("current release is present");

        assert_eq!(locked.version, dep.current);
        assert_eq!(locked.order, ReleaseOrder(Vec::new()));
        assert_eq!(locked.major, version::major_key(dep.current.as_str()));
        assert_eq!(locked.kind_from_current, None);
        assert_eq!(locked.published_at, Some(published_at));
        assert!(!locked.yanked);
        assert_eq!(locked.quality, dep.current_quality);
    }

    #[test]
    fn reached_requires_the_exact_target_in_its_major_slot() {
        let after =
            lock_with(&[("serde", "1.0.200"), ("syn", "2.0.50")]).crates_io_locked_versions();
        // A concrete Cargo `--precise` target must land exactly; an overshoot remains off-policy.
        assert!(reached(
            &after,
            &change("serde", "1.0.100", "1.0.200", false)
        ));
        assert!(!reached(
            &after,
            &change("serde", "1.0.100", "1.0.150", false)
        ));
        // The same exactness applies to downgrades; undershooting the matured target is not success.
        assert!(reached(&after, &change("syn", "2.0.60", "2.0.50", true)));
        assert!(!reached(&after, &change("syn", "2.0.70", "2.0.60", true)));
        // A candidate absent from the lock did not reach its target.
        assert!(!reached(&after, &change("tokio", "1.0.0", "1.5.0", false)));

        let private_target = CargoLock::parse(indoc! {r#"
            version = 4

            [[package]]
            name = "serde"
            version = "1.0.100"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "serde"
            version = "1.0.200"
            source = "registry+https://packages.example.invalid/index"
        "#})
        .expect("mixed-registry lock parses");
        assert!(
            !reached(
                &private_target.crates_io_locked_versions(),
                &change("serde", "1.0.100", "1.0.200", false),
            ),
            "an alternate-registry target does not satisfy a crates.io plan"
        );
    }

    /// The issue #347 shape: `clap` 4.6 needs `clap_lex` 1, and the planned `clap_lex` 0.7
    /// target is left behind. An undeclared upgrade with no copy left on its line was superseded:
    /// it has nothing left to reach, but it never landed, and its report lists it as superseded
    /// rather than applied or skipped.
    #[test]
    fn an_undeclared_upgrade_off_its_line_is_superseded() {
        let undeclared = |name, from, to, downgrade| Change {
            direct: false,
            ..change(name, from, to, downgrade)
        };
        let after = lock_with(&[("clap_lex", "1.1.2"), ("redox_syscall", "0.5.18")])
            .crates_io_locked_versions();
        let carried = undeclared("clap_lex", "0.7.6", "0.7.7", false);
        let dropped = undeclared("pin-utils", "0.1.0", "0.1.1", false);
        // A copy on another line, kept by another requirer, does not hold the planned line.
        let other_line = undeclared("redox_syscall", "0.7.0", "0.7.5", false);
        for change in [&carried, &dropped, &other_line] {
            assert!(reached(&after, change), "{}", change.package.name);
            assert!(!landed(&after, change), "{}", change.package.name);
        }
        // A copy still on its line has to sit at the target, and neither a declared crate nor a
        // downgrade is superseded by leaving the lock.
        for held in [
            undeclared("redox_syscall", "0.5.17", "0.5.20", false),
            change("clap_lex", "0.7.6", "0.7.7", false),
            undeclared("clap_lex", "0.7.8", "0.7.7", true),
        ] {
            assert!(!reached(&after, &held), "{held:?}");
        }

        let superseded = vec![carried, dropped, other_line];
        let plan = Plan {
            changes: superseded.clone(),
            ..Plan::default()
        };
        let mut report = ApplyReport::default();
        classify_planned_changes(&plan, &after, None, &PinRejections::new(), &mut report);
        assert_eq!(report.superseded, superseded);
        assert_eq!(report.applied, Vec::<Change>::new());
        assert!(report.skipped.is_empty());
    }

    /// A transitive move whose source copy survives is held, even when another consumer already
    /// binds its target: Cargo keeps each `0.0.x` release on its own line, so both copies stand
    /// side by side, and only the source copy's disappearance shows that the move landed.
    #[test]
    fn a_target_another_consumer_binds_credits_no_move_while_the_source_survives() {
        let mut transitive = change("vello-common", "0.0.8", "0.0.9", false);
        transitive.direct = false;
        let plan = Plan {
            changes: vec![transitive.clone()],
            ..Plan::default()
        };

        let both = lock_with(&[("vello-common", "0.0.8"), ("vello-common", "0.0.9")])
            .crates_io_locked_versions();
        let mut report = ApplyReport::default();
        classify_planned_changes(&plan, &both, None, &PinRejections::new(), &mut report);
        assert_eq!(report.applied, Vec::<Change>::new());
        assert_eq!(
            report
                .skipped
                .iter()
                .map(|skipped| &skipped.change)
                .collect::<Vec<_>>(),
            [&transitive]
        );

        let moved = lock_with(&[("vello-common", "0.0.9")]).crates_io_locked_versions();
        let mut report = ApplyReport::default();
        classify_planned_changes(&plan, &moved, None, &PinRejections::new(), &mut report);
        assert_eq!(report.applied, [transitive]);
    }

    /// Either order Cargo prints a conflict in names the same locked copy: the side it could not
    /// select carries no version unless its requirement is locked, so its requirer's lock entry
    /// names the copy, which another copy of the crate on another line does not obscure.
    #[test]
    fn both_orders_of_a_conflict_name_the_locked_copy() -> eyre::Result<()> {
        let lock = CargoLock::parse(indoc! {r#"
            version = 4

            [[package]]
            name = "app"
            version = "0.1.0"
            dependencies = ["format", "macro-crate", "other"]

            [[package]]
            name = "datetime"
            version = "0.6.3"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "datetime"
            version = "1.1.3"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "format"
            version = "0.8.2"
            source = "registry+https://github.com/rust-lang/crates.io-index"
            dependencies = ["datetime 0.6.3"]

            [[package]]
            name = "macro-crate"
            version = "2.0.2"
            source = "registry+https://github.com/rust-lang/crates.io-index"
            dependencies = ["datetime 0.6.3"]

            [[package]]
            name = "other"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"
            dependencies = ["datetime 1.1.3"]
        "#})?;
        let locked_first = indoc! {r#"
            error: failed to select a version for `datetime`.
                ... required by package `macro-crate v2.0.2`
                ... which satisfies dependency `macro-crate = "^2.0"` (locked to 2.0.2) of package `app v0.1.0 (/repo/app)`
            versions that meet the requirements `=0.6.3` are: 0.6.3

            all possible versions conflict with previously selected packages

              previously selected package `datetime v0.6.11`
                ... which satisfies dependency `datetime = "^0.6.11"` of package `format v0.8.23`

            failed to select a version for `datetime` which could resolve this conflict
        "#};
        let locked_last = indoc! {r#"
            error: failed to select a version for `datetime`.
                ... required by package `format v0.8.22`
            versions that meet the requirements `^0.6.9` are: 0.6.11, 0.6.10, 0.6.9

            all possible versions conflict with previously selected packages

              previously selected package `datetime v0.6.3`
                ... which satisfies dependency `datetime = "=0.6.3"` of package `macro-crate v2.0.2`

            failed to select a version for `datetime` which could resolve this conflict
        "#};

        for stderr in [locked_first, locked_last] {
            assert_eq!(
                locked_parties(&lock, &conflict_parties(stderr)),
                [PackageKey::new("datetime".to_string(), "0.6.3".to_string())],
                "{stderr}"
            );
        }

        // The requirer's locked edge names the copy only when it meets the reported requirement,
        // and a bare requirer is the crates.io package, not a path namesake.
        let unmet = locked_first.replace("`=0.6.3` are", "`=0.6.4` are");
        assert_eq!(locked_parties(&lock, &conflict_parties(&unmet)), []);
        let mut namesake = lock.clone();
        let mut path_row = namesake
            .package
            .iter()
            .find(|package| package.name == "macro-crate")
            .cloned()
            .ok_or_else(|| eyre::eyre!("fixture holds macro-crate"))?;
        path_row.source = None;
        path_row.dependencies = vec!["datetime 1.1.3".to_string()];
        namesake.package.push(path_row);
        assert_eq!(
            locked_parties(&namesake, &conflict_parties(locked_first)),
            [PackageKey::new("datetime".to_string(), "0.6.3".to_string())]
        );
        let qualified = locked_first.replace(
            "required by package `macro-crate v2.0.2`",
            "required by package `macro-crate v2.0.2 (/repo/macro-crate)`",
        );
        assert_eq!(locked_parties(&namesake, &conflict_parties(&qualified)), []);
        Ok(())
    }

    #[test]
    fn apply_graph_is_loaded_to_attribute_a_held_transitive_candidate() {
        let landed = lock_with(&[("shared", "1.1.0")]).crates_io_locked_versions();
        let mut transitive = change("shared", "1.0.0", "1.1.0", false);
        transitive.direct = false;

        assert!(!needs_apply_graph(
            std::slice::from_ref(&transitive),
            &landed
        ));

        let held = lock_with(&[("shared", "1.0.0")]).crates_io_locked_versions();
        assert!(needs_apply_graph(&[transitive], &held));
    }

    #[test]
    fn current_selector_tracks_a_unique_node_moved_by_an_earlier_pin() {
        let planned = change("referencing", "0.46.5", "0.46.6", false);

        let floated = lock_with(&[("referencing", "0.46.10")]);
        assert_eq!(
            current_selector(&floated, &planned).as_deref(),
            Some("0.46.10")
        );

        let landed = lock_with(&[("referencing", "0.46.6")]);
        assert_eq!(current_selector(&landed, &planned), None);
    }

    #[test]
    fn current_selector_keeps_the_original_line_and_rejects_ambiguity() {
        let planned = change("referencing", "0.46.5", "0.46.6", false);
        let original_and_target =
            lock_with(&[("referencing", "0.46.5"), ("referencing", "0.46.6")]);
        assert_eq!(
            current_selector(&original_and_target, &planned).as_deref(),
            Some("0.46.5"),
            "a sibling target must not mask the original planned line"
        );

        let ambiguous = lock_with(&[("referencing", "0.46.7"), ("referencing", "0.46.10")]);
        assert_eq!(
            current_selector(&ambiguous, &planned),
            None,
            "the adapter must not guess between coexisting off-target lines"
        );

        let alternate_registry = CargoLock::parse(indoc! {r#"
            version = 4

            [[package]]
            name = "referencing"
            version = "0.46.10"
            source = "registry+https://packages.example.invalid/index"
        "#})
        .expect("alternate-registry lock parses");
        assert_eq!(
            current_selector(&alternate_registry, &planned),
            None,
            "a private-registry namesake is not the moved crates.io node"
        );
    }

    #[test]
    fn target_gated_workspace_duplicate_requires_member_aware_rewrite() {
        let after = lock_with(&[("nix", "0.28.0"), ("nix", "0.31.3")]).crates_io_locked_versions();
        let graph = crate::cargocmd::Cargo::build_graph_from_json(indoc! {r#"
                {
                    "packages": [
                        {"id": "mcp", "name": "micromux-mcp", "version": "0.1.0",
                         "manifest_path": "/repo/crates/micromux-mcp/Cargo.toml",
                         "dependencies": [{"name": "nix", "req": "^0.28", "target": "cfg(unix)"}]},
                        {"id": "core", "name": "micromux", "version": "0.1.0",
                         "manifest_path": "/repo/crates/micromux/Cargo.toml",
                         "dependencies": [{"name": "nix", "req": "^0.31"}]},
                        {"id": "nix-old", "name": "nix", "version": "0.28.0",
                         "source": "registry+https://github.com/rust-lang/crates.io-index",
                         "dependencies": []},
                        {"id": "nix-new", "name": "nix", "version": "0.31.3",
                         "source": "registry+https://github.com/rust-lang/crates.io-index",
                         "dependencies": []}
                    ],
                    "workspace_members": ["mcp", "core"],
                    "workspace_root": "/repo",
                    "resolve": {"nodes": [
                        {"id": "mcp", "deps": [{"pkg": "nix-old"}]},
                        {"id": "core", "deps": [{"pkg": "nix-new"}]},
                        {"id": "nix-old", "deps": []},
                        {"id": "nix-new", "deps": []}
                    ]}
                }"#});
        let mcp_member = cooldown_core::MemberRef {
            name: "micromux-mcp".to_string(),
            path: "crates/micromux-mcp".to_string(),
        };
        let mut change = change("nix", "0.28.0", "0.31.3", false);
        change.members = vec![mcp_member.clone()];

        assert!(
            reached(&after, &change),
            "the lock has nix 0.31.3 for a different workspace member"
        );
        assert!(
            !reached_after(&after, None, &change),
            "a direct member change must not fall back to the member-blind lock slot"
        );
        assert!(
            !reached_after(&after, Some(&graph), &change),
            "micromux-mcp still resolves nix 0.28.0, so Auto mode must widen its manifest"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
        std::fs::create_dir_all(root.join("crates/micromux-mcp")).expect("mkdir");
        std::fs::write(
            root.join("crates/micromux-mcp/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "micromux-mcp"

                [target.'cfg(unix)'.dependencies]
                nix = { version = "0.28", features = ["signal"] }
            "#},
        )
        .expect("write manifest");

        let rewrite = manifest::widen_constraint(
            &root,
            std::slice::from_ref(&mcp_member),
            "nix",
            "0.28.0",
            "0.31.3",
            RewriteMode::Always,
        )
        .expect("rewrite target-gated dep");

        assert_eq!(
            rewrite.modified,
            vec![Utf8PathBuf::from("crates/micromux-mcp/Cargo.toml")]
        );
        let manifest =
            std::fs::read_to_string(root.join("crates/micromux-mcp/Cargo.toml")).expect("read");
        assert!(manifest.contains(r#"version = "0.31.3""#), "{manifest}");
        assert!(manifest.contains(r#"features = ["signal"]"#), "{manifest}");
    }

    /// A corrective edge rewrite can be the operation that makes a direct member reach its planned
    /// target.
    /// Success classification must therefore consume the graph returned by verification, not the
    /// metadata snapshot taken before enforcement.
    #[test]
    fn member_reach_classification_changes_with_the_verified_edge_graph() {
        let graph = |app_target: &str| {
            let json = formatdoc!(
                r#"{{
                    "packages": [
                        {{"id": "app", "name": "app", "version": "0.1.0",
                         "manifest_path": "/repo/Cargo.toml",
                         "dependencies": [{{"name": "dep", "req": ">=1.0, <2"}}]}},
                        {{"id": "keeper", "name": "keeper", "version": "1.0.0",
                         "dependencies": [{{"name": "dep", "req": "=1.0.0"}}]}},
                        {{"id": "consumer", "name": "consumer", "version": "1.0.0",
                         "dependencies": [{{"name": "dep", "req": "=1.1.0"}}]}},
                        {{"id": "dep-old", "name": "dep", "version": "1.0.0",
                         "source": "registry+https://github.com/rust-lang/crates.io-index",
                         "dependencies": []}},
                        {{"id": "dep-target", "name": "dep", "version": "1.1.0",
                         "source": "registry+https://github.com/rust-lang/crates.io-index",
                         "dependencies": []}}
                    ],
                    "workspace_members": ["app"],
                    "workspace_root": "/repo",
                    "resolve": {{"nodes": [
                        {{"id": "app", "deps": [{{"pkg": "{app_target}"}}, {{"pkg": "keeper"}}, {{"pkg": "consumer"}}]}},
                        {{"id": "keeper", "deps": [{{"pkg": "dep-old"}}]}},
                        {{"id": "consumer", "deps": [{{"pkg": "dep-target"}}]}},
                        {{"id": "dep-old", "deps": []}},
                        {{"id": "dep-target", "deps": []}}
                    ]}}
                }}"#,
            );
            crate::cargocmd::Cargo::build_graph_from_json(&json)
        };
        let stale = graph("dep-old");
        let verified = graph("dep-target");
        let after = lock_with(&[("dep", "1.0.0"), ("dep", "1.1.0")]).crates_io_locked_versions();
        let mut change = change("dep", "1.0.0", "1.1.0", false);
        change.members = vec![cooldown_core::MemberRef {
            name: "app".to_string(),
            path: ".".to_string(),
        }];

        assert!(!reached_after(&after, Some(&stale), &change));
        assert!(reached_after(&after, Some(&verified), &change));
    }

    /// The `cargo metadata` of a workspace whose member `app` declares `gpui-pre` (renamed `gpui`)
    /// under `requirement`, beside the transitive `gpui-base` that requires it.
    fn gpui_graph(requirement: &str) -> ResolvedGraph {
        let metadata = serde_json::json!({
            "packages": [
                {"id": "app", "name": "app", "version": "0.1.0",
                 "manifest_path": "/repo/app/Cargo.toml",
                 "dependencies": [
                    {"name": "gpui-pre", "rename": "gpui", "req": requirement},
                    {"name": "gpui-base", "req": "^0.8"}
                 ]},
                {"id": "base", "name": "gpui-base", "version": "0.8.0",
                 "source": crate::lockfile::CRATES_IO_SOURCE,
                 "dependencies": [{"name": "gpui-pre", "req": "^0.3.9"}]},
                {"id": "pre", "name": "gpui-pre", "version": "0.3.9",
                 "source": crate::lockfile::CRATES_IO_SOURCE, "dependencies": []}
            ],
            "workspace_members": ["app"],
            "workspace_root": "/repo",
            "resolve": {"nodes": [
                {"id": "app", "deps": [{"pkg": "pre"}, {"pkg": "base"}]},
                {"id": "base", "deps": [{"pkg": "pre"}]},
                {"id": "pre", "deps": []}
            ]}
        });
        crate::cargocmd::Cargo::build_graph_from_json(&metadata.to_string())
    }

    /// A transitive move Cargo refuses over a node a workspace member pins exactly names that pin
    /// before Cargo's summary, which names only the requirer that wanted the node to move.
    /// The reason stays a resolver conflict, so a strict run's verdict does not change.
    #[test]
    fn a_refusal_over_a_member_exact_pin_names_the_pin() -> eyre::Result<()> {
        // Cargo visits the new `gpui-pre` requirement of `gpui-base` 0.8.1 after the member's
        // exact pin selected 0.3.9, so the pinned node is the previously selected party.
        let error = cooldown_core::CoreError::Tool {
            tool: "cargo".into(),
            termination: cooldown_core::ToolTermination::ExitCode(101),
            stderr: indoc! {r#"
                error: failed to select a version for `gpui-pre`.
                    ... required by package `gpui-base v0.8.1`
                versions that meet the requirements `^0.3.11` are: 0.3.11

                all possible versions conflict with previously selected packages

                  previously selected package `gpui-pre v0.3.9`
                    ... which satisfies dependency `gpui = "=0.3.9"` of package `app v0.1.0 (/repo/app)`

                failed to select a version for `gpui-pre` which could resolve this conflict
            "#}
            .into(),
        };
        let summary = summarize_pin_rejection(&error)
            .ok_or_else(|| eyre::eyre!("cargo's refusal has a summary"))?;
        let rejection = RejectionDetail::resolver(summary.clone(), rejection_parties(&error));
        let planned = Change {
            direct: false,
            ..change("gpui-base", "0.8.0", "0.8.1", false)
        };
        let plan = Plan {
            changes: vec![planned.clone()],
            ..Plan::default()
        };
        let after =
            lock_with(&[("gpui-base", "0.8.0"), ("gpui-pre", "0.3.9")]).crates_io_locked_versions();
        let rejections = PinRejections::from([(rejection_key(&planned), rejection.clone())]);

        // The member's `=0.3.9` pin is the node Cargo set the move against.
        let pinned = gpui_graph("=0.3.9");
        let mut report = ApplyReport::default();
        classify_planned_changes(&plan, &after, Some(&pinned), &rejections, &mut report);
        let [skipped] = report.skipped.as_slice() else {
            eyre::bail!("one held change: {:?}", report.skipped);
        };
        assert_eq!(skipped.reason, SkipReason::ResolverConflict);
        assert_eq!(
            skipped.detail.as_deref(),
            Some(
                format!(
                    "held by the exact pin of gpui-pre = 0.3.9 in a workspace member; {summary}"
                )
                .as_str()
            )
        );

        // Without a member pin on that node, without a graph, at a version the conflict does not
        // state, or for a violation, nothing identifies a pin and Cargo's summary stands alone.
        assert_eq!(
            reported_rejection(&rejection, Some(&gpui_graph("^0.3.9"))),
            summary
        );
        assert_eq!(reported_rejection(&rejection, None), summary);
        let elsewhere = RejectionDetail::resolver(
            summary.clone(),
            vec![ConflictParty {
                name: "gpui-pre".to_string(),
                version: Some("0.3.8".to_string()),
                requirer: None,
            }],
        );
        assert_eq!(reported_rejection(&elsewhere, Some(&pinned)), summary);
        let violation = RejectionDetail {
            parties: rejection.parties.clone(),
            ..RejectionDetail::violation(summary.clone(), TargetReach::Unknown)
        };
        assert_eq!(reported_rejection(&violation, Some(&pinned)), summary);
        Ok(())
    }

    /// Cargo's refusal of a precise pin a dependency's `^0.0.z` requirement excludes, verbatim
    /// from `cargo update -p unty --precise 0.0.5` under `bincode = "=2.0.1"`, with the source the
    /// search used.
    fn excluded_target_stderr(location: &str) -> String {
        formatdoc! {r#"
            error: failed to select a version for the requirement `unty = "^0.0.4"`
            candidate versions found which didn't match: 0.0.5
            location searched: {location}
            required by package `bincode v2.0.1`
                ... which satisfies dependency `bincode = "=2.0.1"` (locked to 2.0.1) of package `app v0.1.0 (/repo/app)`
        "#}
    }

    fn tool_error(stderr: String) -> CoreError {
        CoreError::Tool {
            tool: "cargo".to_string(),
            termination: cooldown_core::ToolTermination::ExitCode(101),
            stderr,
        }
    }

    /// #198: a dependency's requirement that admits the current version but not the target holds
    /// the change, and the held row names that dependency instead of quoting Cargo.
    #[test]
    fn a_requirement_excluding_the_target_names_its_requirer_as_the_holder() {
        let change = change("unty", "0.0.4", "0.0.5", false);
        let error = tool_error(excluded_target_stderr("crates.io index"));
        let detail = pin_rejection_detail(&error, &change).expect("a detail");
        assert_eq!(detail.holder.as_deref(), Some("bincode"));
        assert_eq!(detail.text, "held: bincode requires unty ^0.0.4");
        assert!(
            detail.parties.is_empty(),
            "the holder is not a releasable party"
        );
    }

    /// Only a refusal Cargo reached on crates.io, for the copy the change moves, whose requirement
    /// admits the current version, names a holder; every other shape keeps Cargo's summary.
    #[test]
    fn a_requirement_for_another_copy_or_none_names_no_holder() {
        let excluded = change("unty", "0.0.4", "0.0.5", false);
        let git = excluded_target_stderr("git repository `https://example.com/unty`");
        assert_eq!(requirement_holder(&git, &excluded), None, "another source");
        let crates_io = excluded_target_stderr("crates.io index");
        let locked_elsewhere =
            crates_io.replacen(r#"^0.0.4"`"#, r#"^0.0.4"` (locked to 0.0.3)"#, 1);
        assert_eq!(
            requirement_holder(&locked_elsewhere, &excluded),
            None,
            "another locked copy"
        );
        let other_crate = change("virtue", "0.0.18", "0.0.19", false);
        assert_eq!(requirement_holder(&crates_io, &other_crate), None);
        let below = change("unty", "0.0.3", "0.0.5", false);
        assert_eq!(
            requirement_holder(&crates_io, &below),
            None,
            "a requirement excluding the current version too is no hold"
        );
        let unsatisfiable = indoc! {r#"
            error: failed to select a version for the requirement `serde = "^9"`
            candidate versions found which didn't match: 1.0.228
            location searched: crates.io index
            required by package `app v0.1.0 (/repo/app)`
        "#};
        let serde = change("serde", "1.0.200", "1.0.228", false);
        assert_eq!(requirement_holder(unsatisfiable, &serde), None);
    }

    /// Every fact comes from the first error: a second one's source or requirer never lends a
    /// holder to the first.
    #[test]
    fn a_second_error_lends_no_evidence_to_the_first() {
        let stderr = indoc! {r#"
            error: failed to select a version for the requirement `unty = "^0.0.4"`
            candidate versions found which didn't match: 0.0.5
            location searched: git repository `https://example.com/unty`
            error: failed to select a version for the requirement `other = "^1"`
            candidate versions found which didn't match: 2.0.0
            location searched: crates.io index
            required by package `bincode v2.0.1`
        "#};
        let unty = change("unty", "0.0.4", "0.0.5", false);
        assert_eq!(requirement_holder(stderr, &unty), None);
        let detail =
            pin_rejection_detail(&tool_error(stderr.to_string()), &unty).expect("a detail");
        assert_eq!(detail.holder, None);
        assert!(
            detail
                .text
                .starts_with("failed to select a version for the requirement")
        );
    }

    /// A target Cargo refused for its age, not because the requirement excludes it, has no holder,
    /// even when the plain semver matcher would reject it, as with a precise prerelease.
    #[test]
    fn a_target_cargo_refused_for_its_age_names_no_holder() {
        let stderr = indoc! {r#"
            error: failed to select a version for the requirement `beta = "^1.2.3-alpha.1"`
            version 1.2.4-beta.1 is too new
            location searched: crates.io index
            required by package `app v0.1.0 (/repo/app)`
        "#};
        let beta = change("beta", "1.2.3-alpha.1", "1.2.4-beta.1", false);
        let detail =
            pin_rejection_detail(&tool_error(stderr.to_string()), &beta).expect("a detail");
        assert_eq!(detail.holder, None);
        assert!(
            detail
                .text
                .starts_with("failed to select a version for the requirement")
        );
    }

    /// A workspace member's requirement names the member, without its version or path.
    #[test]
    fn a_workspace_member_requirer_is_named_by_package() {
        let stderr = indoc! {r#"
            error: failed to select a version for the requirement `log = "~0.4.20"`
            candidate versions found which didn't match: 0.5.0
            location searched: crates.io index
            required by package `app v0.1.0 (/repo/app)`
        "#};
        let held = requirement_holder(stderr, &change("log", "0.4.21", "0.5.0", false));
        assert_eq!(held.map(|held| held.requirer).as_deref(), Some("app"));
    }

    #[test]
    fn summarize_pin_rejection_names_the_requirement_and_requirer() {
        // Verbatim (trimmed) stderr shape from a live `cargo update -p regex --precise 1.13.1`
        // rejection: the blocking requirement plus the first requirer make the report row
        // actionable where "the resolver rejected this change" was not.
        let stderr = indoc::indoc! {r#"
            error: failed to select a version for the requirement `regex = ">=1.0, <1.13"`
            candidate versions found which didn't match: 1.13.1
            location searched: crates.io index
            required by package `serde-saphyr v0.0.16`
                ... which satisfies dependency `serde-saphyr = "^0.0.16"` (locked to 0.0.16) of package `mistralrs-core v0.9.0 (https://github.com/EricLBuehler/mistral.rs.git?tag=v0.9.0#54957525)`
        "#};
        let error = cooldown_core::CoreError::Tool {
            tool: "cargo".into(),
            termination: cooldown_core::ToolTermination::ExitCode(101),
            stderr: stderr.into(),
        };
        assert_eq!(
            summarize_pin_rejection(&error).as_deref(),
            Some(
                "failed to select a version for the requirement `regex = \">=1.0, <1.13\"` \
                 (required by serde-saphyr v0.0.16)"
            ),
        );
    }

    #[test]
    fn summarize_pin_rejection_drops_workspace_path_noise_from_the_requirer() {
        // A workspace member requirer carries its path suffix; the report only needs the name.
        let stderr = indoc::indoc! {r#"
            error: failed to select a version for the requirement `bincode = "^2"`
            candidate versions found which didn't match: 3.0.0
            required by package `y-acme-core v0.0.20 (/home/user/repo/services/sync/y-acme-core)`
        "#};
        let error = cooldown_core::CoreError::Tool {
            tool: "cargo".into(),
            termination: cooldown_core::ToolTermination::ExitCode(101),
            stderr: stderr.into(),
        };
        assert_eq!(
            summarize_pin_rejection(&error).as_deref(),
            Some(
                "failed to select a version for the requirement `bincode = \"^2\"` \
                 (required by y-acme-core v0.0.20)"
            ),
        );
    }

    #[test]
    fn summarize_pin_rejection_reads_the_chain_form_attribution() {
        // The unsatisfiable-fork shape: no `the requirement` clause, and the attribution arrives as
        // a `... required by package` chain continuation rather than the bare form.
        let stderr = indoc::indoc! {r"
            Updating crates.io index
            error: failed to select a version for `bincode`.
                ... required by package `y-acme-core v0.0.20 (/tmp/tree/services/sync/y-acme-core)`
                ... which satisfies path dependency `y-acme-core` (locked to 0.0.20) of package `y-acme v0.0.20 (/tmp/tree/services/sync/y-acme)`
            versions that meet the requirements `^3.0.0` are: 3.0.0
        "};
        let error = cooldown_core::CoreError::Tool {
            tool: "cargo".into(),
            termination: cooldown_core::ToolTermination::ExitCode(101),
            stderr: stderr.into(),
        };
        assert_eq!(
            summarize_pin_rejection(&error).as_deref(),
            Some("failed to select a version for `bincode` (required by y-acme-core v0.0.20)"),
        );
    }

    /// A target that lacks a feature the workspace enables is summarized with Cargo's own sentence
    /// naming the feature and who enables it, in either form Cargo prints.
    #[test]
    fn summarize_pin_rejection_names_a_missing_feature() {
        let stderr = indoc! {"
            error: failed to select a version for `async-openai`.
                ... required by package `member-a v0.1.0 (/repo/member-a)`
            versions that meet the requirements `^0.43.0` are: 0.43.0

            package `member-a` depends on `async-openai` with feature `assistant` but `async-openai` does not have that feature.
            help: available features: _api, administration


            failed to select a version for `async-openai` which could resolve this conflict
        "};
        assert_eq!(
            summarize_pin_rejection(&tool_error(stderr.to_string())).as_deref(),
            Some(
                "package `member-a` depends on `async-openai` with feature `assistant` but \
                 `async-openai` does not have that feature"
            )
        );
        let plural = stderr.replace(
            "package `member-a` depends on `async-openai` with feature `assistant` but `async-openai` does not have that feature.",
            "the package `member-a` depends on `async-openai`, with features: `assistant` but `async-openai` does not have these features.",
        );
        assert!(
            summarize_pin_rejection(&tool_error(plural))
                .is_some_and(|summary| summary.ends_with("does not have these features")),
        );
    }

    /// A target that brings a second package linking a native library is summarized with both
    /// packages and the library, without the workspace path noise.
    #[test]
    fn summarize_pin_rejection_names_two_native_library_providers() {
        let stderr = indoc! {r#"
            error: failed to select a version for `gtk-sys`.
                ... required by package `gtk v0.19.0`
            versions that meet the requirements `^0.19` (locked to 0.19.0) are: 0.19.0

            package `gtk-sys` links to the native library `gtk-3`, but it conflicts with a previous package which links to `gtk-3` as well:
            package `gtk-sys v0.18.2`
                ... which satisfies dependency `gtk-sys = "^0.18"` of package `gtk v0.18.2`
            note: only one package in the dependency graph may specify the same links value to ensure that only one copy of a native library is linked in the final binary
            help: try to adjust your dependencies so that only one package uses the `links = "gtk-3"` value

            failed to select a version for `gtk-sys` which could resolve this conflict
        "#};
        assert_eq!(
            summarize_pin_rejection(&tool_error(stderr.to_string())).as_deref(),
            Some(
                "gtk-sys v0.19.0 and gtk-sys v0.18.2 both link the native library `gtk-3`, which \
                 only one package may"
            )
        );
    }

    /// Only the first error is summarized: an explanation belonging to a later error is not
    /// attributed to the first one.
    #[test]
    fn summarize_pin_rejection_reads_only_the_first_error() {
        let stderr = indoc! {r#"
            error: failed to select a version for the requirement `serde = "^9"`
            candidate versions found which didn't match: 1.0.0
            required by package `app v0.1.0 (/repo/app)`
            error: failed to select a version for `c`.
            package `app` depends on `c` with feature `x` but `c` does not have that feature.
        "#};
        assert_eq!(
            summarize_pin_rejection(&tool_error(stderr.to_string())).as_deref(),
            Some(
                r#"failed to select a version for the requirement `serde = "^9"` (required by app v0.1.0)"#
            )
        );
    }

    #[test]
    fn summarize_pin_rejection_without_stderr_stays_generic() {
        assert_eq!(
            summarize_pin_rejection(&cooldown_core::CoreError::StaleLock("x".into())),
            None,
        );
    }

    #[test]
    fn blocking_requirer_names_the_exact_pin_holder() {
        // `a` pins `shared =1.0.0` and resolves an edge to it; raising `shared` past 1.0.0 is held by
        // `a`. The graph names `a` as the structural blocker so the held skip can say "conflicts with a".
        let json = indoc! {r#"
            {
                "packages": [
                    {"id": "root", "name": "root", "version": "0.1.0", "dependencies": []},
                    {"id": "a", "name": "a", "version": "1.0.0",
                     "dependencies": [{"name": "shared", "req": "=1.0.0"}]},
                    {"id": "shared", "name": "shared", "version": "1.0.0", "dependencies": []}
                ],
                "workspace_members": ["root"],
                "workspace_root": "",
                "resolve": {"nodes": [
                    {"id": "root", "deps": [{"pkg": "a"}]},
                    {"id": "a", "deps": [{"pkg": "shared"}]},
                    {"id": "shared", "deps": []}
                ]}
            }"#};
        let graph = crate::cargocmd::Cargo::build_graph_from_json(json);
        assert_eq!(
            blocking_requirer(&graph, "shared", "1.1.0"),
            Some("a".to_string())
        );
        // A target within the pin (1.0.0) is not held: no blocker.
        assert_eq!(blocking_requirer(&graph, "shared", "1.0.0"), None);
        // A crate no requirer caps yields no blocker.
        assert_eq!(blocking_requirer(&graph, "unrelated", "9.9.9"), None);
    }

    #[test]
    fn apply_spawn_failure_is_not_downgraded_to_skip() {
        let change = Change {
            package: PackageId::new(CARGO_ID, "serde", Some(CRATES_IO.to_string())),
            from: Version::new("1.0.0"),
            to: Version::new("1.0.1"),
            kind: cooldown_core::UpdateKind::Patch,
            downgrade: false,
            direct: true,
            members: Vec::new(),
        };
        let err = CoreError::ToolSpawn {
            tool: "cargo".into(),
            detail: "spawn failed".into(),
        };

        let result = skipped_on_apply_error(&change, err);
        std::assert_matches!(result, Err(CoreError::ToolSpawn { .. }));
    }

    /// The family the adapter declares is `CARGO_MANIFEST`, the one recovery names when it
    /// re-takes the lease a run held (`publication.rs` tests recovery itself), and cargo's apply
    /// rewrites files only, so it never takes the environment turn.
    #[test]
    fn the_lease_family_is_the_declared_manifest() -> eyre::Result<()> {
        let cache = tempfile::tempdir()?;
        let tool = CargoTool::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        let project = Project {
            root: "/repo".into(),
            kind: CARGO_ID,
            manifest: "/repo/Cargo.toml".into(),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        assert_eq!(
            tool.lease_family(&project),
            cooldown_core::fs::ManifestFamily::named(crate::CARGO_MANIFEST)
        );
        assert!(!tool.mutation_installs());
        Ok(())
    }

    /// Only a crates.io block counts as a locked advisory release, so another registry's
    /// namesake at the same version cannot stand in for it.
    #[test]
    fn a_crates_io_release_is_locked_only_from_crates_io() -> eyre::Result<()> {
        let cache = tempfile::tempdir()?;
        let tool = CargoTool::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        let image = |source: &str, version: &str| {
            let lock = formatdoc! {r#"
                version = 4

                [[package]]
                name = "itoa"
                version = "{version}"
                source = "{source}"
            "#};
            FileImages::from([(Utf8PathBuf::from("Cargo.lock"), Some(lock.into_bytes()))])
        };
        let crates_io = "registry+https://github.com/rust-lang/crates.io-index";
        let private = "sparse+https://registry.example.com/index/";
        let held = |image: &FileImages| {
            tool.locks_advisory_release(image, "itoa", &Version::new("1.0.15"))
        };

        assert_eq!(held(&image(crates_io, "1.0.15")), Some(true));
        assert_eq!(held(&image(private, "1.0.15")), Some(false));
        assert_eq!(held(&image(crates_io, "1.0.14")), Some(false));
        Ok(())
    }

    /// Two images of a lock, each with the root manifest beside it.
    struct LockImages {
        before: FileImages,
        after: FileImages,
    }

    /// The images of a run that moves `itoa` onto its next major, drops `foo` and adds `ryu`.
    fn itoa_images() -> LockImages {
        let lock = |member: &str, packages: &str| {
            formatdoc! {r#"
                version = 4

                [[package]]
                name = "member"
                version = "0.1.0"
                dependencies = [{member}]
                {packages}"#}
        };
        let before = lock(
            r#""foo", "itoa""#,
            indoc::indoc! {r#"

                [[package]]
                name = "foo"
                version = "1.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"

                [[package]]
                name = "itoa"
                version = "0.4.8"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            "#},
        );
        let after = lock(
            r#""itoa", "ryu""#,
            indoc::indoc! {r#"

                [[package]]
                name = "itoa"
                version = "1.0.15"
                source = "registry+https://github.com/rust-lang/crates.io-index"

                [[package]]
                name = "ryu"
                version = "1.0.20"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            "#},
        );
        let manifest = |itoa: &str, other: &str| {
            formatdoc! {r#"
                [package]
                name = "member"
                version = "0.1.0"

                [dependencies]
                itoa = "{itoa}"
                {other}
            "#}
        };
        let image = |lock: &str, manifest: &str| {
            FileImages::from([
                (
                    Utf8PathBuf::from("Cargo.lock"),
                    Some(lock.as_bytes().to_vec()),
                ),
                (
                    Utf8PathBuf::from("Cargo.toml"),
                    Some(manifest.as_bytes().to_vec()),
                ),
            ])
        };
        LockImages {
            before: image(&before, &manifest("0.4", r#"foo = "1""#)),
            after: image(&after, &manifest("1", r#"ryu = "1""#)),
        }
    }

    /// Each release as its name and version, its registry label, and the index of every move that
    /// ends at it.
    fn listed(releases: &[cooldown_core::LockRelease]) -> Vec<String> {
        releases
            .iter()
            .map(|release| {
                let label = release.package.registry.as_deref().unwrap_or("-");
                let moves = release
                    .moves
                    .iter()
                    .map(|index| format!(" by #{index}"))
                    .collect::<Vec<_>>()
                    .concat();
                format!(
                    "{} {} {label}{moves}",
                    release.package.name, release.version
                )
            })
            .collect()
    }

    /// Two images of a lock with the root manifest beside each pair a declaration's move across
    /// a major and name the moved crate as a crates.io row names it; a crate that joined or left
    /// the lock moves nothing and is a release of its own.
    #[test]
    fn compare_images_pairs_a_declared_crate_and_lists_added_and_dropped_ones() -> eyre::Result<()>
    {
        let LockImages { before, after } = itoa_images();

        let compared = compare_images(&before, &after, &GeneratedMembers::undeclared())?;

        let [moved] = compared.moves.as_slice() else {
            eyre::bail!("one move expected: {compared:?}");
        };
        assert_eq!(moved.package.name, "itoa");
        assert_eq!(moved.package.registry.as_deref(), Some("crates.io"));
        assert_eq!(
            (moved.from.as_str(), moved.to.as_str()),
            ("0.4.8", "1.0.15")
        );
        assert_eq!(moved.kind, UpdateKind::Major);
        assert!(!moved.members.is_empty() && !moved.downgrade);
        // Both ends of the move are releases the move ends at; `foo` left and `ryu` arrived with
        // no move to report them.
        assert_eq!(
            listed(&compared.departed),
            ["foo 1.0.0 crates.io", "itoa 0.4.8 crates.io by #0"]
        );
        assert_eq!(
            listed(&compared.arrived),
            ["itoa 1.0.15 crates.io by #0", "ryu 1.0.20 crates.io"]
        );
        Ok(())
    }

    /// A lock captured absent holds no release, so every block of the other image, the source-less
    /// member's included, arrived or departed, and no requirement continues; an image that did not
    /// capture the lock compares to nothing.
    #[test]
    fn a_lock_captured_absent_holds_no_release() -> eyre::Result<()> {
        let LockImages { before, after } = itoa_images();
        let absent = FileImages::from([(Utf8PathBuf::from("Cargo.lock"), None)]);
        let undeclared = GeneratedMembers::undeclared();

        let created = compare_images(&absent, &after, &undeclared)?;
        assert!(created.moves.is_empty() && created.departed.is_empty());
        assert_eq!(
            listed(&created.arrived),
            [
                "itoa 1.0.15 crates.io",
                "member 0.1.0 -",
                "ryu 1.0.20 crates.io"
            ]
        );

        let deleted = compare_images(&before, &absent, &undeclared)?;
        assert!(deleted.moves.is_empty() && deleted.arrived.is_empty());
        assert_eq!(
            listed(&deleted.departed),
            [
                "foo 1.0.0 crates.io",
                "itoa 0.4.8 crates.io",
                "member 0.1.0 -"
            ]
        );

        assert_eq!(
            compare_images(&FileImages::new(), &after, &undeclared)?,
            LockComparison::default()
        );
        Ok(())
    }

    /// A project Cargo did not stage itself cannot be prepared for mutation.
    ///
    /// The enforcement lives in the isolated execution mode, which Cargo only selects where the
    /// platform grants recovery authority — hence `#[cfg(unix)]`.
    /// Elsewhere Cargo runs the same in-place trial every other ecosystem uses, and a
    /// directly-prepared mutation is exactly what that mode expects.
    #[cfg(unix)]
    #[tokio::test]
    async fn direct_cargo_preparation_requires_an_isolated_project() -> eyre::Result<()> {
        let other = tempfile::tempdir()?;
        let other_root = Utf8PathBuf::from_path_buf(other.path().to_owned())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        std::fs::write(other_root.join("Cargo.toml"), "[workspace]\n")?;
        let other_project = Project {
            root: other_root.clone(),
            kind: CARGO_ID,
            manifest: other_root.join("Cargo.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let cache = tempfile::tempdir()?;
        let tool = CargoTool::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        let result = PreparedMutation::prepare(&tool, &other_project, &Plan::default()).await;

        std::assert_matches!(result, Err(CoreError::LockConflict(_)));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn direct_edge_normalization_requires_an_isolated_project() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n")?;
        let project = Project {
            root: root.clone(),
            kind: CARGO_ID,
            manifest: root.join("Cargo.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let cache = tempfile::tempdir()?;
        let tool = CargoTool::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        let mutation =
            PreparedMutation::prepare(&InPlaceCargoFamilyWriter, &project, &Plan::default())
                .await?;

        let result = tool
            .normalize_lock_edges(
                &mutation,
                &mut mutation.journal().capture_state()?,
                EdgePolicy::None,
                None,
                &[],
            )
            .await;

        std::assert_matches!(result, Err(CoreError::LockConflict(_)));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn direct_cargo_apply_rejects_an_in_place_tool_family_capability() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        std::fs::write(
            root.join("Cargo.toml"),
            indoc! {r#"
                [package]
                name = "demo"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                serde = "1"
            "#},
        )?;
        let project = Project {
            root: root.clone(),
            kind: CARGO_ID,
            manifest: root.join("Cargo.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let cache = tempfile::tempdir()?;
        let tool = CargoTool::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        let plan = Plan {
            changes: vec![change("serde", "1.0.0", "1.0.1", false)],
            ..Plan::default()
        };
        let mutation =
            PreparedMutation::prepare(&InPlaceCargoFamilyWriter, &project, &plan).await?;

        let result = tool.apply(&mutation).await;

        std::assert_matches!(result, Err(CoreError::LockConflict(_)));
        Ok(())
    }

    #[tokio::test]
    async fn mutation_journal_restore_removes_lock_created_after_capture() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        let manifest = root.join("Cargo.toml");
        std::fs::write(
            &manifest,
            indoc! {r#"
                [package]
                name = "demo"
                version = "0.1.0"
                edition = "2024"
            "#},
        )?;
        let cache_dir = tempfile::tempdir()?;
        let eco = CargoTool::from_http(cooldown_registry::SharedHttp::new(
            cache_dir.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        let project = Project {
            root: root.clone(),
            kind: CARGO_ID,
            manifest,
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let journal = eco.mutation_journal(&project, &Plan::default()).await?;
        let lock = root.join("Cargo.lock");
        std::fs::write(&lock, "generated")?;

        journal.restore()?;
        assert!(!lock.exists());
        Ok(())
    }

    /// The manifest the tentative-Auto fixture starts from: `dep = "1"` caps the planned
    /// cross-major target, so the pin batch must fail first and the Auto loop must widen.
    #[cfg(unix)]
    const WIDEN_MANIFEST: &str = indoc! {r#"
        [package]
        name = "app"
        version = "0.1.0"
        edition = "2024"

        [dependencies]
        dep = "1"
    "#};

    #[cfg(unix)]
    const WIDEN_LOCK: &str = indoc! {r#"
        version = 4

        [[package]]
        name = "app"
        version = "0.1.0"
        dependencies = ["dep", "holder"]

        [[package]]
        name = "dep"
        version = "1.0.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"

        [[package]]
        name = "holder"
        version = "1.0.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"
        dependencies = ["dep"]
    "#};

    /// A tentative-Auto fixture project driven by a scripted `cargo` stand-in. The script rejects
    /// every `update --precise` while the manifest still declares `dep = "1"` (a real pin cannot
    /// land outside the requirement); with `accept_when_widened` it models the third-party-held
    /// old major staying put by rewriting the lock to *fork* dep 2.0.0 beside the 1.0.0 line once
    /// the widen removed the cap — without it, the pin stays rejected even after widening.
    #[cfg(unix)]
    fn widen_fixture(
        root: &camino::Utf8Path,
        accept_when_widened: bool,
    ) -> eyre::Result<(Project, CargoTool)> {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::write(root.join("Cargo.toml"), WIDEN_MANIFEST)?;
        std::fs::write(root.join("Cargo.lock"), WIDEN_LOCK)?;
        let accept = if accept_when_widened {
            // The widened `app` binds the forked 2.0.0, so its entry names the version.
            std::fs::write(
                root.join("Cargo.lock.forked"),
                indoc! {r#"
                    version = 4

                    [[package]]
                    name = "app"
                    version = "0.1.0"
                    dependencies = ["dep 2.0.0", "holder"]

                    [[package]]
                    name = "dep"
                    version = "1.0.0"
                    source = "registry+https://github.com/rust-lang/crates.io-index"

                    [[package]]
                    name = "dep"
                    version = "2.0.0"
                    source = "registry+https://github.com/rust-lang/crates.io-index"

                    [[package]]
                    name = "holder"
                    version = "1.0.0"
                    source = "registry+https://github.com/rust-lang/crates.io-index"
                    dependencies = ["dep 1.0.0"]
                "#},
            )?;
            indoc! {r#"
                if ! grep -q 'dep = "1"' Cargo.toml; then
                  cp Cargo.lock.forked Cargo.lock
                  if [ "$1" = metadata ]; then
                    printf '%s\n' '{"packages": [], "workspace_members": [], "workspace_root": "", "resolve": null}'
                  fi
                  exit 0
                fi
            "#}
        } else {
            ""
        };
        let script = root.join("fake-cargo.sh");
        std::fs::write(
            &script,
            formatdoc! {r#"
                #!/bin/sh
                {accept}
                echo 'error: failed to select a version for the requirement `dep = "^1"`' >&2
                echo 'required by package `app v0.1.0 (/repo/app)`' >&2
                exit 1
            "#},
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let cache = tempfile::tempdir()?;
        let mut tool = CargoTool::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        tool.cargo = Cargo::with_bin(script.as_str());
        let project = Project {
            root: root.to_owned(),
            kind: CARGO_ID,
            manifest: root.join("Cargo.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        Ok((project, tool))
    }

    #[cfg(unix)]
    const ATOMIC_MANIFEST: &str = indoc! {r#"
        [package]
        name = "app"
        version = "0.1.0"
        edition = "2024"

        [dependencies]
        alpha = "2"
        beta = "2"
    "#};

    /// A two-member tilde family at its fresh era: the shape whose per-package pins all reject.
    #[cfg(unix)]
    const ATOMIC_LOCK: &str = indoc! {r#"
        version = 4

        [[package]]
        name = "app"
        version = "0.1.0"
        dependencies = ["alpha", "beta"]

        [[package]]
        name = "alpha"
        version = "2.3.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"
        checksum = "aa"

        [[package]]
        name = "beta"
        version = "2.3.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"
        checksum = "bb"
    "#};

    /// The reconciled lock the scripted `cargo metadata` writes when the atomic seed satisfies it:
    /// both family members at their matured targets.
    #[cfg(unix)]
    const ATOMIC_LOCK_RECONCILED: &str = indoc! {r#"
        version = 4

        [[package]]
        name = "app"
        version = "0.1.0"
        dependencies = ["alpha", "beta"]

        [[package]]
        name = "alpha"
        version = "2.2.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"
        checksum = "cc"

        [[package]]
        name = "beta"
        version = "2.2.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"
        checksum = "dd"
    "#};

    /// An atomic-fallback fixture driven by a scripted `cargo` stand-in: every `update --precise`
    /// is rejected (the mutually-held tilde family), and `metadata` — the fallback's reconcile —
    /// behaves per `metadata_behavior`, a shell fragment run with the project root as cwd (it
    /// must write `Cargo.lock` and print metadata JSON on success). The script drops a
    /// `metadata-ran` marker so tests can assert whether the reconcile was reached.
    #[cfg(unix)]
    fn atomic_fixture(
        root: &Utf8Path,
        metadata_behavior: &str,
    ) -> eyre::Result<(Project, CargoTool)> {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::write(root.join("Cargo.toml"), ATOMIC_MANIFEST)?;
        std::fs::write(root.join("Cargo.lock"), ATOMIC_LOCK)?;
        std::fs::write(root.join("Cargo.lock.reconciled"), ATOMIC_LOCK_RECONCILED)?;
        std::fs::write(
            root.join("metadata.json"),
            r#"{"packages": [], "workspace_members": [], "workspace_root": "", "resolve": null}"#,
        )?;
        let script = root.join("fake-cargo.sh");
        std::fs::write(
            &script,
            formatdoc! {r#"
                #!/bin/sh
                case "$1" in
                  metadata)
                    touch metadata-ran
                    {metadata_behavior}
                    ;;
                esac
                echo 'error: failed to select a version for the requirement `beta = "~2.3.0"`' >&2
                echo 'required by package `alpha v2.3.0`' >&2
                exit 1
            "#},
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let cache = tempfile::tempdir()?;
        let mut tool = CargoTool::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        tool.cargo = Cargo::with_bin(script.as_str());
        let project = Project {
            root: root.to_owned(),
            kind: CARGO_ID,
            manifest: root.join("Cargo.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        Ok((project, tool))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_audit_follows_two_dependents_on_their_own_lines() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = Utf8Path::from_path(directory.path()).unwrap();
        let (project, tool) = atomic_fixture(root, "cat metadata.json; exit 0")?;
        let source = crate::cargocmd::CRATES_IO_SOURCE;
        let lock = |minor, first, second| {
            formatdoc! {r#"
            version = 4
            [[package]]
            name = "app"
            version = "0.1.0"
            dependencies = ["driver"]
            [[package]]
            name = "driver"
            version = "1.0.0"
            source = "{source}"
            dependencies = ["gear 1.{minor}.0", "gear 2.{minor}.0"]
            [[package]]
            name = "gear"
            version = "1.{minor}.0"
            source = "{source}"
            dependencies = ["hub {first}.0.0"]
            [[package]]
            name = "gear"
            version = "2.{minor}.0"
            source = "{source}"
            dependencies = ["hub {second}.0.0"]
            [[package]]
            name = "hub"
            version = "1.0.0"
            source = "{source}"
            [[package]]
            name = "hub"
            version = "2.0.0"
            source = "{source}"
        "#}
        };
        std::fs::write(root.join("Cargo.lock"), lock(0, 1, 2))?;
        let before = tool.lock_edge_snapshot(&project).await?;
        std::fs::write(root.join("Cargo.lock"), lock(1, 2, 1))?;
        let stage: Box<dyn cooldown_core::IsolatedMutation> = Box::new(UnpublishedStage(project));
        let mutation =
            PreparedMutation::prepare_isolated(&tool, &stage.mutation_project(), &Plan::default())
                .await?;
        let report = tool
            .normalize_lock_edges(
                &mutation,
                &mut mutation.journal().capture_state()?,
                EdgePolicy::None,
                before.as_deref(),
                &[],
            )
            .await?;
        let moves: Vec<_> = report
            .rebinds
            .iter()
            .map(|edge| {
                (
                    edge.dependent_version.as_str(),
                    edge.from.as_str(),
                    edge.to.as_str(),
                )
            })
            .collect();
        assert_eq!(
            moves,
            [("1.1.0", "1.0.0", "2.0.0"), ("2.1.0", "2.0.0", "1.0.0")]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn release_companions_follow_pins_through_an_undeclared_crate() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = Utf8Path::from_path(directory.path()).unwrap();
        let (project, tool) = atomic_fixture(root, "cat metadata.json; exit 0")?;
        let source = crate::cargocmd::CRATES_IO_SOURCE;
        std::fs::write(
            root.join("metadata.json"),
            formatdoc! {r#"
            {{
                "packages":[
                    {{"id":"app","name":"app","version":"0.1.0","manifest_path":"/repo/Cargo.toml"}},
                    {{"id":"kit","name":"kit","version":"1.0.0","source":"{source}","dependencies":[{{"name":"bridge","req":"=1.0.0"}}]}},
                    {{"id":"bridge","name":"bridge","version":"1.0.0","source":"{source}","dependencies":[{{"name":"core","req":"=1.0.0"}}]}},
                    {{"id":"core","name":"core","version":"1.0.0","source":"{source}"}}
                ],
                "workspace_members":["app"], "workspace_root":"/repo",
                "resolve":{{"nodes":[
                    {{"id":"app","deps":[{{"pkg":"core"}},{{"pkg":"kit"}}]}},
                    {{"id":"kit","deps":[{{"pkg":"bridge"}}]}},
                    {{"id":"bridge","deps":[{{"pkg":"core"}}]}},
                    {{"id":"core","deps":[]}}
                ]}}
            }}
        "#},
        )?;
        let deps = tool.dependencies(&project, DepScope::Graph).await?;
        let companions = tool.release_companions(&change("core", "1.0.0", "1.1.0", false), &deps);
        assert_eq!(
            companions
                .iter()
                .map(|pkg| pkg.name.as_str())
                .collect::<Vec<_>>(),
            ["bridge", "kit"]
        );
        Ok(())
    }

    #[cfg(unix)]
    fn atomic_plan() -> Plan {
        Plan {
            changes: vec![
                change("alpha", "2.3.0", "2.2.0", true),
                change("beta", "2.3.0", "2.2.0", true),
            ],
            ..Plan::default()
        }
    }

    /// The icu shape end-to-end in miniature: every pin rejected, then the atomic seed lands both
    /// members through one reconcile — rejections cleared, reconciled lock kept.
    #[cfg(unix)]
    #[tokio::test]
    async fn atomic_fallback_lands_a_mutually_held_group() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 root"))?;
        let (project, tool) = atomic_fixture(
            root,
            indoc! {"
                cp Cargo.lock.reconciled Cargo.lock
                cat metadata.json
                exit 0
            "},
        )?;
        let plan = atomic_plan();
        let journal = tool.mutation_journal(&project, &plan).await?;

        let rejections = tool
            .whole_graph_resolve(&project, &plan, &journal, None)
            .await?;

        assert!(
            rejections.is_empty(),
            "landed members must not keep stale rejections: {rejections:?}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.lock"))?,
            ATOMIC_LOCK_RECONCILED,
            "the reconciled lock is kept"
        );
        Ok(())
    }

    /// A tracked file someone edits while a Cargo command runs is never taken for Cargo's: the
    /// apply stops with a conflict and keeps the edit, and the state it hands back owns only the
    /// lock Cargo wrote, so the rollback refuses to write over the edit.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_edit_made_while_cargo_runs_is_never_taken_for_cargos_own() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 root"))?;
        // The reconcile writes its lock while someone appends to the manifest.
        let (project, tool) = atomic_fixture(
            root,
            indoc! {"
                cp Cargo.lock.reconciled Cargo.lock
                echo '# edited' >> Cargo.toml
                cat metadata.json
                exit 0
            "},
        )?;

        let applied = apply_attempt(&tool, &project, &atomic_plan(), &Unobserved).await?;

        // The edit stops the apply and stays as it was made.
        assert!(
            matches!(&applied.report, Err(CoreError::LockConflict(detail))
                if detail.contains("Cargo.toml")),
            "{:?}",
            applied.report
        );
        let edited = format!("{ATOMIC_MANIFEST}# edited\n");
        assert_eq!(std::fs::read_to_string(root.join("Cargo.toml"))?, edited);
        // The state handed back owns Cargo's lock but not the edit, so the rollback against it
        // leaves both alone.
        assert_eq!(
            applied
                .postimage
                .file(Utf8Path::new("Cargo.lock"))
                .and_then(ProjectMutationFile::contents),
            Some(ATOMIC_LOCK_RECONCILED.as_bytes())
        );
        assert!(matches!(
            applied
                .mutation
                .journal()
                .restore_if_unchanged(&applied.postimage),
            Err(CoreError::LockConflict(_))
        ));
        assert_eq!(std::fs::read_to_string(root.join("Cargo.toml"))?, edited);
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.lock"))?,
            ATOMIC_LOCK_RECONCILED
        );
        Ok(())
    }

    /// Edits the lock the first time a resolver starts after Cargo wrote `written` there, as an
    /// editor saving the file while the apply still runs would.
    #[cfg(unix)]
    struct EditAfterCargoWrote {
        lock: Utf8PathBuf,
        written: &'static str,
        edited: std::sync::atomic::AtomicBool,
    }

    #[cfg(unix)]
    impl ApplyObserver for EditAfterCargoWrote {
        fn resolver_started(&self, _change: Option<&Change>) {
            let written =
                std::fs::read_to_string(&self.lock).expect("read the lock") == self.written;
            if written && !self.edited.swap(true, std::sync::atomic::Ordering::Relaxed) {
                std::fs::write(&self.lock, "# edited\n").expect("edit the lock");
            }
        }
    }

    /// The lock a Cargo command wrote is the apply's own, and an edit made to it afterwards, while
    /// the apply still runs, is not: the apply stops before its next command, and the rollback
    /// against the state it hands back keeps the edit.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_edit_to_the_lock_after_cargo_wrote_it_is_kept_by_the_rollback() -> eyre::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 root"))?;
        let (project, tool) = atomic_fixture(
            root,
            indoc! {"
                cp Cargo.lock.reconciled Cargo.lock
                cat metadata.json
                exit 0
            "},
        )?;
        // Canonical edges read the resolved graph again once the pins landed, so a resolver
        // starts after the reconcile wrote its lock.
        let plan = Plan {
            edge_policy: EdgePolicy::Canonicalize,
            ..atomic_plan()
        };
        let observer = EditAfterCargoWrote {
            lock: root.join("Cargo.lock"),
            written: ATOMIC_LOCK_RECONCILED,
            edited: std::sync::atomic::AtomicBool::new(false),
        };

        let applied = apply_attempt(&tool, &project, &plan, &observer).await?;

        // The edit stops the apply, and the state handed back owns the reconciled lock Cargo
        // wrote and the manifest it left alone.
        assert!(
            matches!(&applied.report, Err(CoreError::LockConflict(detail))
                if detail.contains("Cargo.lock")),
            "{:?}",
            applied.report
        );
        assert_eq!(
            applied
                .postimage
                .file(Utf8Path::new("Cargo.lock"))
                .and_then(ProjectMutationFile::contents),
            Some(ATOMIC_LOCK_RECONCILED.as_bytes())
        );
        assert_eq!(
            applied
                .postimage
                .file(Utf8Path::new("Cargo.toml"))
                .and_then(ProjectMutationFile::contents),
            Some(ATOMIC_MANIFEST.as_bytes())
        );
        // The rollback refuses to write over the edit.
        assert!(matches!(
            applied
                .mutation
                .journal()
                .restore_if_unchanged(&applied.postimage),
            Err(CoreError::LockConflict(_))
        ));
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.lock"))?,
            "# edited\n"
        );
        Ok(())
    }

    /// A reconcile the seed cannot satisfy restores the lock byte-for-byte and keeps every
    /// member's recorded per-pin rejection.
    #[cfg(unix)]
    #[tokio::test]
    async fn atomic_fallback_restores_the_lock_when_the_reconcile_fails() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 root"))?;
        // The metadata case falls through to the script's rejection tail (resolver-style error).
        let (project, tool) = atomic_fixture(root, "")?;
        let plan = atomic_plan();
        let journal = tool.mutation_journal(&project, &plan).await?;

        let rejections = tool
            .whole_graph_resolve(&project, &plan, &journal, None)
            .await?;

        assert!(
            root.join("metadata-ran").exists(),
            "the reconcile was attempted"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.lock"))?,
            ATOMIC_LOCK,
            "a failed reconcile restores the pre-attempt lock byte-for-byte"
        );
        assert_eq!(rejections.len(), 2, "both members keep their rejections");
        Ok(())
    }

    /// All-or-nothing: a reconcile that lands one member while the other's slot ends somewhere
    /// else entirely is restored whole — keeping it would commit an unplanned version for the
    /// missed member.
    #[cfg(unix)]
    #[tokio::test]
    async fn atomic_fallback_restores_a_partial_landing() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 root"))?;
        let (project, tool) = atomic_fixture(
            root,
            indoc! {"
                cp Cargo.lock.partial Cargo.lock
                cat metadata.json
                exit 0
            "},
        )?;
        // alpha lands at its 2.2.0 target, but beta's slot ends at an unplanned 9.9.9 — the
        // live-index preference a real unanchored reconcile can produce.
        let partial = ATOMIC_LOCK_RECONCILED.replace(
            indoc! {r#"
                name = "beta"
                version = "2.2.0""#},
            indoc! {r#"
                name = "beta"
                version = "9.9.9""#},
        );
        assert_ne!(
            partial, ATOMIC_LOCK_RECONCILED,
            "the partial fixture must differ"
        );
        std::fs::write(root.join("Cargo.lock.partial"), partial)?;
        let plan = atomic_plan();
        let journal = tool.mutation_journal(&project, &plan).await?;

        let mut rejections: PinRejections = plan
            .changes
            .iter()
            .map(|change| {
                (
                    rejection_key(change),
                    RejectionDetail::resolver("held".to_string(), Vec::new()),
                )
            })
            .collect();
        let mut owned = journal.state_for(&journal)?;
        tool.land_rejected_group_atomically(
            PinScope {
                project: &project,
                plan: &plan,
                journal: &journal,
                observer: None,
            },
            &plan,
            &mut rejections,
            &mut MemoStats::default(),
            &mut owned,
        )
        .await?;

        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.lock"))?,
            ATOMIC_LOCK,
            "a partial landing is restored whole"
        );
        assert_eq!(rejections.len(), 2, "both members keep their rejections");
        Ok(())
    }

    /// A lone rejection never triggers the fallback: its pin already expressed exactly this move,
    /// so there is no atomicity to gain and no reconcile to risk.
    #[cfg(unix)]
    #[tokio::test]
    async fn atomic_fallback_abstains_for_a_single_rejection() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 root"))?;
        let (project, tool) = atomic_fixture(
            root,
            indoc! {"
                cp Cargo.lock.reconciled Cargo.lock
                cat metadata.json
                exit 0
            "},
        )?;
        let plan = Plan {
            changes: vec![change("alpha", "2.3.0", "2.2.0", true)],
            ..Plan::default()
        };
        let journal = tool.mutation_journal(&project, &plan).await?;

        let mut rejections = PinRejections::from([(
            rejection_key(&plan.changes[0]),
            RejectionDetail::resolver("the precise pin was rejected".to_string(), Vec::new()),
        )]);
        let mut owned = journal.state_for(&journal)?;
        tool.land_rejected_group_atomically(
            PinScope {
                project: &project,
                plan: &plan,
                journal: &journal,
                observer: None,
            },
            &plan,
            &mut rejections,
            &mut MemoStats::default(),
            &mut owned,
        )
        .await?;

        assert!(
            !root.join("metadata-ran").exists(),
            "atomic rejection recovery abstains for a single rejection"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.lock"))?,
            ATOMIC_LOCK,
            "the lock stays untouched"
        );
        assert_eq!(rejections.len(), 1, "the rejection is kept");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tentative_auto_widen_is_restored_when_the_pin_still_cannot_land() -> eyre::Result<()> {
        // The widen-poison regression: a third-party crate holds the old major, so the
        // widened requirement can never re-lock. The widen must be rolled back byte-identically —
        // a manifest demanding a version the lock does not carry poisons the whole batch at
        // `--locked` verification — and the candidate must keep cargo's own rejection sentence.
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 root"))?;
        let (project, tool) = widen_fixture(root, false)?;
        let plan = Plan {
            changes: vec![change("dep", "1.0.0", "2.0.0", false)],
            rewrite: RewriteMode::Auto,
            ..Plan::default()
        };
        let journal = tool.mutation_journal(&project, &plan).await?;

        let rejections = tool
            .whole_graph_resolve(&project, &plan, &journal, None)
            .await?;

        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.toml"))?,
            WIDEN_MANIFEST,
            "the unlandable widen is restored byte-identically"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.lock"))?,
            WIDEN_LOCK,
            "a rejected pin leaves the lock untouched"
        );
        let detail = rejections
            .get(&("dep".to_string(), "1.0.0".to_string(), "2.0.0".to_string()))
            .map(|detail| &detail.text)
            .expect("the held candidate keeps its planned-change-keyed rejection");
        assert!(
            detail.contains("failed to select a version") && detail.contains("required by app"),
            "cargo's own sentence and requirer survive: {detail}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tentative_auto_widen_is_restored_when_the_pin_splits_the_declared_line()
    -> eyre::Result<()> {
        // Once the widen lifts the declared cap, the re-pin forks the new major beside the
        // third-party-held old line.
        // The fork splits a crate the workspace declares, which the final guard refuses for the
        // whole apply, so the step itself is refused and only this candidate is held.
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 root"))?;
        let (project, tool) = widen_fixture(root, true)?;
        let plan = Plan {
            changes: vec![change("dep", "1.0.0", "2.0.0", false)],
            rewrite: RewriteMode::Auto,
            ..Plan::default()
        };
        let journal = tool.mutation_journal(&project, &plan).await?;

        let rejections = tool
            .whole_graph_resolve(&project, &plan, &journal, None)
            .await?;

        // The widen and the forked lock are restored byte for byte.
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.toml"))?,
            WIDEN_MANIFEST
        );
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.lock"))?,
            WIDEN_LOCK
        );
        // The held candidate names the split it would have caused.
        let detail = rejections
            .get(&("dep".to_string(), "1.0.0".to_string(), "2.0.0".to_string()))
            .map(|detail| &detail.text)
            .ok_or_else(|| eyre::eyre!("the held candidate keeps its rejection"))?;
        assert!(
            detail.contains("would resolve direct dependency dep at another incompatible line"),
            "{detail}"
        );
        Ok(())
    }

    /// The split a widened resolve would cause decides the held row, not Cargo's refusal of the
    /// precise pin the widen tried first, which can never land a cross-line move.
    /// A replay of the remembered refusal reports the same split.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_widen_split_outranks_the_refused_precise_pin_cold_and_replayed() -> eyre::Result<()>
    {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 root"))?;
        let (project, tool) = widen_fixture(root, true)?;
        // Cargo refuses every precise pin, and only the widened metadata resolve lands, forking
        // dep 2.0.0 beside the 1.0.0 line `holder` retains.
        let script = root.join("fake-cargo.sh");
        std::fs::write(
            &script,
            indoc! {r#"
                #!/bin/sh
                printf '%s\n' "$*" >> invocations
                if [ "$1" = metadata ] && ! grep -q 'dep = "1"' Cargo.toml; then
                  cp Cargo.lock.forked Cargo.lock
                  printf '%s\n' '{"packages": [], "workspace_members": [], "workspace_root": "", "resolve": null}'
                  exit 0
                fi
                echo 'error: failed to select a version for the requirement `dep = "^1"`' >&2
                echo 'required by package `holder v1.0.0`' >&2
                exit 101
            "#},
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        // A declaring member makes the widen resolve the member graph.
        let planned = Change {
            members: vec![MemberRef {
                name: "app".to_string(),
                path: ".".to_string(),
            }],
            ..change("dep", "1.0.0", "2.0.0", false)
        };
        let plan = Plan {
            changes: vec![planned.clone()],
            rewrite: RewriteMode::Auto,
            ..Plan::default()
        };
        let journal = tool.mutation_journal(&project, &plan).await?;
        let mut owned = journal.state_for(&journal)?;
        let candidates = [&planned];
        let probe = WidenProbe {
            project: &project,
            plan: &plan,
            rewrite: RewriteMode::Auto,
            candidates: &candidates,
            protected: &[],
            followers: &[],
            journal: &journal,
            observer: None,
        };

        // Cold: the precise pin is refused first, then the widened resolve splits dep.
        let mut cold = PinRejections::new();
        let mut cold_memo = MemoStats::default();
        assert!(matches!(
            tool.tentative_widen_logged(probe, &planned, &mut cold, &mut cold_memo, &mut owned)
                .await?,
            TentativeWiden::Rejected
        ));
        let invocations = std::fs::read_to_string(root.join("invocations"))?;
        assert!(invocations.contains("--precise"), "{invocations}");
        let detail = cold
            .get(&rejection_key(&planned))
            .ok_or_else(|| eyre::eyre!("the held candidate keeps its rejection: {cold:?}"))?;
        assert_eq!(detail.origin, DiagnosticOrigin::Acceptance, "{detail:?}");
        assert!(
            detail
                .text
                .contains("would resolve direct dependency dep at another incompatible line"),
            "{detail:?}"
        );

        // Replayed: the remembered refusal reports the same split without running Cargo.
        let mut replayed = PinRejections::new();
        let mut replay_memo = MemoStats::default();
        assert!(matches!(
            tool.tentative_widen_logged(
                probe,
                &planned,
                &mut replayed,
                &mut replay_memo,
                &mut owned
            )
            .await?,
            TentativeWiden::Rejected
        ));
        assert_eq!(replay_memo.hits, 1);
        assert_eq!(replayed, cold);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn auto_widen_repins_a_noop_widen_sibling_after_another_widen_lands() -> eyre::Result<()>
    {
        // A lock-step pair: `lock-a` needs a cross-major widen, while `lock-b`'s target is a
        // transitive move nothing in the manifest declares, so its widen is a no-op. The fake
        // cargo rejects every pin while `lock-a` is unwidened (the shared blocker) and accepts
        // both once the widen landed. `lock-b` must be re-pinned after its sibling's widen+pin
        // progresses — not left held on the stale rejection recorded before the widen.
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 root"))?;
        let manifest = indoc! {r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2024"

            [dependencies]
            lock-a = "1"
        "#};
        std::fs::write(root.join("Cargo.toml"), manifest)?;
        let lock = |a: &str, b: &str| {
            formatdoc! {r#"
                version = 4

                [[package]]
                name = "app"
                version = "0.1.0"
                dependencies = ["lock-a", "lock-b"]

                [[package]]
                name = "lock-a"
                version = "{a}"
                source = "registry+https://github.com/rust-lang/crates.io-index"

                [[package]]
                name = "lock-b"
                version = "{b}"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            "#}
        };
        std::fs::write(root.join("Cargo.lock"), lock("1.0.0", "1.0.0"))?;
        std::fs::write(root.join("Cargo.lock.a-landed"), lock("2.0.0", "1.0.0"))?;
        std::fs::write(root.join("Cargo.lock.b-landed"), lock("2.0.0", "1.2.0"))?;
        let script = root.join("fake-cargo.sh");
        std::fs::write(
            &script,
            indoc! {r##"
                #!/bin/sh
                if ! grep -q 'lock-a = "1"' Cargo.toml; then
                  case "$*" in
                    *"#lock-a@"*) cp Cargo.lock.a-landed Cargo.lock; exit 0 ;;
                    *"#lock-b@"*) cp Cargo.lock.b-landed Cargo.lock; exit 0 ;;
                  esac
                fi
                echo 'error: failed to select a version for the requirement `lock-a = "^1"`' >&2
                echo 'required by package `app v0.1.0 (/repo/app)`' >&2
                exit 1
            "##},
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let cache = tempfile::tempdir()?;
        let mut tool = CargoTool::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        tool.cargo = Cargo::with_bin(script.as_str());
        let project = Project {
            root: root.to_owned(),
            kind: CARGO_ID,
            manifest: root.join("Cargo.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let plan = Plan {
            changes: vec![
                Change {
                    direct: false,
                    ..change("lock-b", "1.0.0", "1.2.0", false)
                },
                change("lock-a", "1.0.0", "2.0.0", false),
            ],
            rewrite: RewriteMode::Auto,
            ..Plan::default()
        };
        let journal = tool.mutation_journal(&project, &plan).await?;

        tool.whole_graph_resolve(&project, &plan, &journal, None)
            .await?;

        let landed = read_lock(&project)?.crates_io_locked_versions();
        assert_eq!(
            landed.highest(&("lock-a".into(), "2".into())),
            Some("2.0.0"),
            "the widened sibling landed at its cross-major target"
        );
        assert_eq!(
            landed.highest(&("lock-b".into(), "1".into())),
            Some("1.2.0"),
            "the no-op-widen candidate is re-pinned once the sibling's widen removed the blocker"
        );
        Ok(())
    }

    /// The manifest the member-candidate fixture starts from: the workspace member `app` itself
    /// declares `dep = "1"`, capping the planned cross-major target so the Auto loop must widen.
    #[cfg(unix)]
    const MEMBER_WIDEN_MANIFEST: &str = indoc! {r#"
        [package]
        name = "app"
        version = "0.1.0"
        edition = "2024"

        [dependencies]
        dep = "1"
        holder = "1"
    "#};

    #[cfg(unix)]
    const MEMBER_WIDEN_LOCK: &str = indoc! {r#"
        version = 4

        [[package]]
        name = "app"
        version = "0.1.0"
        dependencies = ["dep", "holder"]

        [[package]]
        name = "dep"
        version = "1.0.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"

        [[package]]
        name = "holder"
        version = "1.0.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"
    "#};

    /// What the fixture's `metadata` probe reports while the manifest still declares `dep = "1"`:
    /// the member `app` resolves the old major, so the reach check sends the candidate into the
    /// widen. The member paths only need to be mutually consistent (`/repo` + `/repo/Cargo.toml`
    /// relativize to the `.` member): `metadata` parsing never touches the real filesystem.
    #[cfg(unix)]
    const MEMBER_WIDEN_METADATA_UNWIDENED: &str = indoc! {r#"
        {
            "packages": [
                {"id": "app", "name": "app", "version": "0.1.0",
                 "manifest_path": "/repo/Cargo.toml",
                 "dependencies": [
                    {"name": "dep", "req": "^1"},
                    {"name": "holder", "req": "^1"}
                 ]},
                {"id": "holder", "name": "holder", "version": "1.0.0",
                 "source": "registry+https://github.com/rust-lang/crates.io-index",
                 "dependencies": [{"name": "dep", "req": "^1"}]},
                {"id": "dep-old", "name": "dep", "version": "1.0.0",
                 "source": "registry+https://github.com/rust-lang/crates.io-index",
                 "dependencies": []}
            ],
            "workspace_members": ["app"],
            "workspace_root": "/repo",
            "resolve": {"nodes": [
                {"id": "app", "deps": [
                    {"name": "dep", "pkg": "dep-old"},
                    {"name": "holder", "pkg": "holder"}
                ]},
                {"id": "holder", "deps": [{"name": "dep", "pkg": "dep-old"}]},
                {"id": "dep-old", "deps": []}
            ]}
        }
    "#};

    /// What the probe reports after its own fork: `app` resolves dep 2.1.0 — past the 2.0.0
    /// target, so the member-aware reach check must fail — while `holder` keeps the 1.0.0 line.
    #[cfg(unix)]
    const MEMBER_WIDEN_METADATA_WIDENED: &str = indoc! {r#"
        {
            "packages": [
                {"id": "app", "name": "app", "version": "0.1.0",
                 "manifest_path": "/repo/Cargo.toml",
                 "dependencies": [
                    {"name": "dep", "req": "^2.0.0"},
                    {"name": "holder", "req": "^1"}
                 ]},
                {"id": "holder", "name": "holder", "version": "1.0.0",
                 "source": "registry+https://github.com/rust-lang/crates.io-index",
                 "dependencies": [{"name": "dep", "req": "^1"}]},
                {"id": "dep-old", "name": "dep", "version": "1.0.0",
                 "source": "registry+https://github.com/rust-lang/crates.io-index",
                 "dependencies": []},
                {"id": "dep-new", "name": "dep", "version": "2.1.0",
                 "source": "registry+https://github.com/rust-lang/crates.io-index",
                 "dependencies": []}
            ],
            "workspace_members": ["app"],
            "workspace_root": "/repo",
            "resolve": {"nodes": [
                {"id": "app", "deps": [
                    {"name": "dep", "pkg": "dep-new"},
                    {"name": "holder", "pkg": "holder"}
                ]},
                {"id": "holder", "deps": [{"name": "dep", "pkg": "dep-old"}]},
                {"id": "dep-old", "deps": []},
                {"id": "dep-new", "deps": []}
            ]}
        }
    "#};

    /// A member-candidate tentative-Auto fixture (`needs_member_graph`, unlike [`widen_fixture`]'s
    /// member-less candidates): workspace member `app` directly declares `dep = "1"` while
    /// third-party `holder` keeps the old major locked. The scripted cargo rejects every
    /// `update --precise`; its *unlocked* `metadata` probe, once the widen removed the manifest
    /// cap, re-locks the widened requirement by forking dep 2.1.0 — the newest version the widened
    /// caret admits, past the 2.0.0 cooldown target — beside the held 1.0.0 line. With
    /// `probe_errs` the same forking probe then exits nonzero, exercising the probe-error rollback
    /// branch instead of the reach-check one.
    #[cfg(unix)]
    fn member_widen_fixture(
        root: &camino::Utf8Path,
        probe_errs: bool,
    ) -> eyre::Result<(Project, CargoTool)> {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::write(root.join("Cargo.toml"), MEMBER_WIDEN_MANIFEST)?;
        std::fs::write(root.join("Cargo.lock"), MEMBER_WIDEN_LOCK)?;
        std::fs::write(root.join("Cargo.lock.unwidened"), MEMBER_WIDEN_LOCK)?;
        std::fs::write(
            root.join("Cargo.lock.forked"),
            formatdoc! {r#"
                {MEMBER_WIDEN_LOCK}
                [[package]]
                name = "dep"
                version = "2.1.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            "#},
        )?;
        std::fs::write(
            root.join("metadata.unwidened.json"),
            MEMBER_WIDEN_METADATA_UNWIDENED,
        )?;
        std::fs::write(
            root.join("metadata.widened.json"),
            MEMBER_WIDEN_METADATA_WIDENED,
        )?;
        // The forking probe either reports the graph its own fork produced or, in the
        // probe-error variant, leaves the forked lock behind and fails like a resolver conflict.
        let widened_probe = if probe_errs {
            ""
        } else {
            indoc! {"
                cat metadata.widened.json
                exit 0
            "}
        };
        let script = root.join("fake-cargo.sh");
        std::fs::write(
            &script,
            formatdoc! {r#"
                #!/bin/sh
                if [ "$1" = metadata ]; then
                  if grep -q 'dep = "1"' Cargo.toml; then
                    cp Cargo.lock.unwidened Cargo.lock
                    cat metadata.unwidened.json
                    exit 0
                  fi
                  cp Cargo.lock.forked Cargo.lock
                {widened_probe}fi
                echo 'error: failed to select a version for the requirement `dep = "^1"`' >&2
                echo 'required by package `holder v1.0.0`' >&2
                exit 1
            "#},
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let cache = tempfile::tempdir()?;
        let mut tool = CargoTool::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        tool.cargo = Cargo::with_bin(script.as_str());
        let project = Project {
            root: root.to_owned(),
            kind: CARGO_ID,
            manifest: root.join("Cargo.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        Ok((project, tool))
    }

    #[cfg(unix)]
    fn member_widen_change() -> Change {
        let mut planned = change("dep", "1.0.0", "2.0.0", false);
        planned.members = vec![cooldown_core::MemberRef {
            name: "app".to_string(),
            path: ".".to_string(),
        }];
        planned
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tentative_member_widen_rollback_restores_the_probe_forked_lock() -> eyre::Result<()> {
        // The member-candidate rollback defect: the precise pin is rejected, but the *unlocked*
        // metadata probe between pin and rollback re-locks the widened requirement, forking dep
        // at 2.1.0 — newer than the 2.0.0 target, so the member-aware reach check fails. The
        // rollback must restore the staged lock beside the manifests: restoring the manifests
        // alone would keep a fork no surviving requirement admits, visible to `resolver_lock` and
        // the preserve preflight until a later unlocked resolve incidentally healed it.
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 root"))?;
        let (project, tool) = member_widen_fixture(root, false)?;
        let plan = Plan {
            changes: vec![member_widen_change()],
            rewrite: RewriteMode::Auto,
            ..Plan::default()
        };
        let journal = tool.mutation_journal(&project, &plan).await?;

        tool.whole_graph_resolve(&project, &plan, &journal, None)
            .await?;

        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.toml"))?,
            MEMBER_WIDEN_MANIFEST,
            "the unlandable widen is restored byte-identically"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.lock"))?,
            MEMBER_WIDEN_LOCK,
            "the staged lock the probe forked is restored with the manifests, \
             not left for a later resolve to heal"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tentative_member_widen_rollback_restores_the_lock_when_the_probe_errs()
    -> eyre::Result<()> {
        // The sibling rollback branch: the widened-manifest probe forks the lock *and then* fails
        // as a resolver rejection. That branch must likewise restore the staged lock with the
        // manifests, and the candidate keeps a rejection detail for its skip row.
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 root"))?;
        let (project, tool) = member_widen_fixture(root, true)?;
        let plan = Plan {
            changes: vec![member_widen_change()],
            rewrite: RewriteMode::Auto,
            ..Plan::default()
        };
        let journal = tool.mutation_journal(&project, &plan).await?;

        let rejections = tool
            .whole_graph_resolve(&project, &plan, &journal, None)
            .await?;

        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.toml"))?,
            MEMBER_WIDEN_MANIFEST,
            "the unlandable widen is restored byte-identically"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.lock"))?,
            MEMBER_WIDEN_LOCK,
            "the probe-error rollback restores the staged lock the probe forked"
        );
        assert!(
            rejections.contains_key(&("dep".to_string(), "1.0.0".to_string(), "2.0.0".to_string())),
            "the held candidate keeps its rejection detail"
        );
        Ok(())
    }
}
