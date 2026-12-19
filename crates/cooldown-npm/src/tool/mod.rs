//! The generic JavaScript/TypeScript [`Tool`](cooldown_core::Tool):
//! detection, the resolved graph from a lockfile, npm registry
//! publish times, and driver-backed re-resolution/apply.
//! The lockfile format and driver binary are supplied by a [`NodeLock`] type
//! parameter, so npm, pnpm, yarn, and bun are all the same adapter specialised
//! over their lock format — they share the npm registry and version model and
//! differ only in how their lock is parsed and how their CLI re-pins a dependency.

use crate::admissions::Listed;
use crate::apply::landing::{
    CandidateRunner, LandingPlan, absolute_cutoff_from_project, candidate_landing,
    holds_exact_pins, target_in_declared_range, window_minutes_from_cutoff,
};
use crate::exclusions::{MatchSemantics, exact_exclusion};
use crate::lock::{
    AliasOnlyVersions, CopyLanding, CopyLedger, EffectiveRegistryQuery, ExactLanding, FixedBinding,
    FixedOwner, LockBinding, MemberAttribution, MemberIndex, MemberResolution, MinimumAgeRefusal,
    NameVersion, NodeLock, SplitHold, SplitVerdict, UnattributedName, Unproven,
    UnprovenDeclaration, UpdateScope, WorkspaceDialect, WorkspaceManifests, YarnBindings,
};
use crate::manifest;
use crate::native::{
    ConfigStringList, EmptyList, Minutes, NativeAge, NativeSelectors, prune_exclusions,
    render_yaml_block_list, render_yaml_scalar, render_yaml_string_map, window_minutes,
};
use crate::nodecmd::NodeCmd;
use crate::peers::{
    JointResolve, PeerBaseline, PeerEvidence, PeerPartition, PeerViolations, WorkspacePeer,
    journaled_lock, partition_peer_held, peer_conflict_blocker, peer_held_skip,
    plan_peer_rejections, proven_peer_violations, settle_landed_candidate,
};
use crate::pins::{AuthorizedPins, EditStates, ManifestEdits, ProtectedPins};
use crate::registry::{NPM, NpmRegistry};
use crate::version;
use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_adapter_util::{
    RegistryVersionClassifier, build_registry_releases, skipped_on_apply_error,
    verify_current_unknown,
};
use cooldown_core::{
    ApplyAttempt, ApplyObserver, ApplyReport, CandidateScope, Capabilities, Change, CoreError,
    Declaration, DepScope, Dependency, Diagnostic, DiagnosticKind, FetchContext, FileImages,
    LockComparison, LockReporting, LockStatus, LockVerifyReport, MemberRef, MutationBaseline,
    NativeAdmissionQuery, NativeAssessment, NativeGateQuery, NativeGateRefusal, NativePolicyLayer,
    PackageId, Plan, PreparedMutation, Project, ProjectMarker, ProjectMutationJournal,
    ProjectMutationState, RawRelease, Release, ReleaseFetcher, ReleaseOrder, ReleaseQuality,
    ResolvedPolicy, Result, RewriteMode, SingleCopyPolicy, SkipReason, Skipped, SyncReport,
    SyncScope, TargetFallback, ToolId, ToolRead, ToolWrite, UpdateKind, VerifyReport, Version,
    redact,
};
use cooldown_registry::SharedHttp;
use serde::de::DeserializeOwned;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::marker::PhantomData;

mod edges;
mod pnpm_copy;

use edges::CopyEdges;

struct WholeGraphInputs {
    exact_pins: Vec<(String, String)>,
    scope: UpdateScope,
    /// The exact pins the widen rewrote with the user's authority.
    authorized: AuthorizedPins,
}

/// The accepted lock of a verified joint resolve, with the pin rewrites its final round authorized.
struct SettledResolve {
    content: String,
    authorized: AuthorizedPins,
}

/// One importer-filtered exact-pin update, as [`NodeLock::whole_graph_args`] renders it.
struct JointUpdate<'a> {
    pins: &'a [(String, String)],
    scope: &'a UpdateScope,
    window_minutes: Option<i64>,
    minimum_age_excludes: &'a [String],
}

/// The resolved lock's `name -> version` map: the snapshot the per-package apply diffs before and
/// after its relocks for collateral rows ([`collateral_changes`]), and the newest copy the
/// whole-graph apply judges a member's landing by ([`reached`]).
/// A name that resolves to several versions (a duplicated graph copy) keeps its newest, so a moved
/// direct declaration is never masked by a stale transitive copy of the same name.
///
/// The strict parse failure propagates instead of defaulting to an empty map: an empty default
/// would diff a present-but-corrupted lock as "nothing resolved", silently reporting every
/// candidate unmoved/unreached — the healthy-looking failure the fail-closed [`NodeLock::parse`]
/// contract exists to prevent.
/// A caller with legitimately absent content decides fail-open at its own call site.
fn locked_versions<L: NodeLock>(content: &str) -> Result<HashMap<String, String>> {
    Ok(newest_versions(L::parse(content)?))
}

/// The newest version of each name among `entries`.
fn newest_versions(entries: impl IntoIterator<Item = NameVersion>) -> HashMap<String, String> {
    let mut versions: HashMap<String, String> = HashMap::new();
    for NameVersion { name, version, .. } in entries {
        match versions.entry(name) {
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                if version::compare(&version, slot.get()).is_gt() {
                    *slot.get_mut() = version;
                }
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(version);
            }
        }
    }
    versions
}

/// The root manifest's declared names, the direct set of a lock without per-member attribution
/// (an unsupported `bun.lock`, or a yarn classic lock whose workspace members cannot all be
/// discovered).
struct ManifestDirect<'a> {
    /// Every name the root manifest declares.
    names: HashSet<String>,
    /// The releases only npm aliases install ([`NodeLock::alias_only_versions`]).
    alias_only: &'a AliasOnlyVersions,
}

impl ManifestDirect<'_> {
    /// Whether the root's declaration of `name` claims the copy at `version`.
    ///
    /// The names are read without versions, so a version only an npm alias installs
    /// (`"foo": "npm:other@2.0.0"`) must be held out explicitly: crediting it to the root's own
    /// declaration of `other` would let a move of the alias target rewrite that unrelated range,
    /// and its declared bound would fall back to the root manifest too.
    /// A registry copy of the same version at `other`'s own key gives the release back that claim,
    /// while a local or workspace source of the same name and version is another package.
    fn claims(&self, name: &str, version: &str) -> bool {
        self.names.contains(name) && !self.alias_only.contains(name, version)
    }
}

/// The declared bound of `name` from the manifests of those `members` that `index` lets an edit
/// move the copy at `version` through ([`MemberIndex::editable_members_for`]).
///
/// A row whose every owner binds it through a source of its own, such as a git dependency, has no
/// registry declaration to bound it, so it has no bound rather than the root manifest's, which
/// only a row without members falls back to.
fn editable_declared_bound(
    root: &Utf8Path,
    index: &MemberIndex,
    members: &[MemberRef],
    name: &str,
    version: &str,
) -> Result<Option<String>> {
    let editable = index.editable_members_for(name, version);
    let bounding: Vec<MemberRef> = members
        .iter()
        .filter(|member| editable.contains(&member.path))
        .cloned()
        .collect();
    if bounding.is_empty() && !members.is_empty() {
        return Ok(None);
    }
    manifest::declared_bound(root, &bounding, name)
}

/// Resolve each member path to its `package.json` "name", read once per `dependencies()` call. A
/// path with no readable name is omitted, so the caller falls back to showing the path itself.
fn member_names(root: &Utf8Path, paths: &HashSet<String>) -> HashMap<String, String> {
    let mut names = HashMap::new();
    for path in paths {
        let manifest = if path == "." {
            root.join("package.json")
        } else {
            root.join(path).join("package.json")
        };
        let name = std::fs::read_to_string(&manifest)
            .ok()
            .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
            .and_then(|doc| {
                doc.get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            });
        if let Some(name) = name {
            names.insert(path.clone(), name);
        }
    }
    names
}

/// Renders pnpm's location selector for a lockfile importer ID.
///
/// Importer IDs are pnpm-owned portable strings, not host paths. Keeping the ID opaque avoids
/// platform-dependent parsing; the `./` prefix forces location selection. Direct process arguments
/// need no shell escaping.
fn pnpm_location_filter(path: &str) -> String {
    if path == "." {
        ".".to_string()
    } else {
        format!("./{path}")
    }
}

/// The JavaScript/TypeScript implementation of the
/// [`Tool`](cooldown_core::Tool) port, generic over a [`NodeLock`].
///
/// It detects projects by their lockfile, reads the resolved graph from that lock, recovers
/// direct/transitive classification from lock importer data or the root `package.json`, and resolves
/// publish times from the shared [`NpmRegistry`]. npm has no native cooldown config, so
/// [`native_policy`] is always empty.
///
/// An apply never commits a lock that newly moves a dependency off an exact pin some manifest
/// declares in an install field, whether or not the plan names that package, unless the pin is the
/// active change's own and `--rewrite` or `fix --downgrade-pinned` authorized rewriting it.
/// The guarantee needs per-member resolution evidence: pnpm's importers, npm's v2/v3 install tree,
/// a supported `bun.lock`'s package keys, or a yarn classic lock's selector keys read through its
/// workspace manifests.
///
/// [`native_policy`]: ToolRead::native_policy
pub struct NpmTool<L> {
    registry: NpmRegistry,
    cmd: NodeCmd,
    /// The effective configuration listing per project root, queried from the manager binary
    /// once per run when advisory identities need confirming or a native gate may be skipped
    /// (`None` cached for a failed query, so a broken binary is asked once, not once per gate
    /// pass).
    effective_config: tokio::sync::Mutex<HashMap<Utf8PathBuf, Option<String>>>,
    /// The manager's version per project root, queried once for the release-age window it applies
    /// when nothing configures one.
    manager_version: tokio::sync::Mutex<HashMap<Utf8PathBuf, String>>,
    /// The cache directory the native backstop verifies under, one per canonical project root,
    /// created on first use and kept for the run, so the registry metadata a project's probes
    /// fetch stays warm across its trials and never serves a project with other credentials.
    ///
    /// A project's probes run one after another, so no probe's verification record outlives the
    /// removal that precedes the next one there (see [`clear_verification_records`]).
    verification_caches: tokio::sync::Mutex<HashMap<Utf8PathBuf, tempfile::TempDir>>,
    _lock: PhantomData<fn() -> L>,
}

impl<L: NodeLock> NpmTool<L> {
    /// Creates the adapter from a configured [`NpmRegistry`].
    #[must_use]
    pub fn new(registry: NpmRegistry) -> Self {
        NpmTool {
            registry,
            cmd: NodeCmd::new(L::BIN),
            effective_config: tokio::sync::Mutex::new(HashMap::new()),
            manager_version: tokio::sync::Mutex::new(HashMap::new()),
            verification_caches: tokio::sync::Mutex::new(HashMap::new()),
            _lock: PhantomData,
        }
    }

    /// Creates the adapter from a shared HTTP client, building the [`NpmRegistry`].
    #[must_use]
    pub fn from_http(http: SharedHttp) -> Self {
        NpmTool::new(NpmRegistry::new(http))
    }

    /// The manager's effective registry overrides for `root`, asked of the binary once and memoized
    /// — including a failed query, which yields `None` (withhold everything) rather than a retry
    /// per gate pass.
    /// A manager with no such query ([`EffectiveRegistryQuery::Unavailable`]) is never spawned and
    /// confirms nothing.
    async fn effective_overrides(
        &self,
        root: &Utf8Path,
    ) -> Option<crate::npmrc::RegistryOverrides> {
        if L::EFFECTIVE_REGISTRY == EffectiveRegistryQuery::Unavailable {
            return None;
        }
        let listing = self.effective_config(root).await?;
        crate::npmrc::overrides_from_effective_config(&listing, L::EFFECTIVE_REGISTRY)
    }

    /// The manager's effective configuration for `root` as `config list --json` prints it, asked
    /// of the binary once and memoized, a failed query as `None`.
    async fn effective_config(&self, root: &Utf8Path) -> Option<String> {
        let mut cache = self.effective_config.lock().await;
        if let Some(cached) = cache.get(root) {
            return cached.clone();
        }
        let queried = self.probe_effective_config(root).await;
        cache.insert(root.to_owned(), queried.clone());
        queried
    }

    /// [`Self::effective_config`] for a speculative probe, which reads the manager afresh and
    /// records nothing: the routing the writer proves origins by is read when the writer needs it,
    /// as without the probe, so neither a failed nor an outdated probe can stand in for it.
    ///
    /// npm runs with the settings that keep its cache and logs out of the project, as the lock
    /// probe does, so a project `.npmrc` cannot make the query write there.
    /// They leave the registry routing the listing reports alone.
    ///
    /// The trace records the listing by its length and digest alone, since pnpm prints a
    /// registry's `_authToken` in it.
    async fn probe_effective_config(&self, root: &Utf8Path) -> Option<String> {
        let args = ["config", "list", "--json"];
        if L::ID == crate::lock::Npm::ID {
            let scratch = self.verify_scratch("npm-verify").ok()?;
            let npm =
                crate::npm_ci::Isolated::new(&self.cmd, root, &scratch, self.registry.offline());
            return npm.confidential_stdout(&args).await.ok();
        }
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        self.cmd.confidential_stdout(root, &args, &[]).await.ok()
    }

    /// The directory `name` under cooldown's cache that a lock probe keeps the manager's cache,
    /// logs, and temporary files in.
    fn verify_scratch(&self, name: &str) -> Result<Utf8PathBuf> {
        Utf8PathBuf::from_path_buf(self.registry.cache_dir().join(name)).map_err(|path| {
            CoreError::PathEncoding(format!(
                "cache directory is not valid UTF-8: {}",
                path.display()
            ))
        })
    }

    /// Enables package-document revalidation for version-adopting runs, so the mutable `latest`
    /// dist-tag ceiling is judged against the registry's current state rather than a cached copy
    /// up to a listing-TTL stale (see [`NpmRegistry::with_listing_revalidation`]).
    #[must_use]
    pub fn with_listing_revalidation(mut self, revalidate: bool) -> Self {
        self.registry = self.registry.with_listing_revalidation(revalidate);
        self
    }

    /// Drives the package manager through `cmd` instead of the default driver, so an adapter can
    /// set its environment and a test can substitute a scripted fake.
    #[must_use]
    pub(crate) fn with_driver(mut self, cmd: NodeCmd) -> Self {
        self.cmd = cmd;
        self
    }

    /// Whether the run stays off the network.
    pub(crate) fn offline(&self) -> bool {
        self.registry.offline()
    }
}

pub(crate) fn classify_quality(v: &str) -> ReleaseQuality {
    if version::is_prerelease(v) {
        ReleaseQuality::Prerelease
    } else {
        ReleaseQuality::Stable
    }
}

/// Builds the sorted, deduplicated [`Release`] list the core consumes from the registry's raw
/// releases. npm and JSR both serve one artifact per version with no per-artifact split, so (unlike
/// PyPI) there is no artifact-scope handling here.
///
/// `latest_tag` is the version the registry's `latest` dist-tag names, when known: every release
/// ordered above it is marked [`beyond_latest_tag`](Release::beyond_latest_tag) so the core can cap
/// adoption at the maintainer's own "this is current" pointer. JSR and Deno pass `None` (no
/// dist-tags there), leaving every release unmarked.
pub(crate) fn build_releases(
    current: &str,
    raw: Vec<RawRelease>,
    latest_tag: Option<&str>,
) -> Vec<Release> {
    let mut releases = build_registry_releases(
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
    );
    if let Some(tag) = latest_tag {
        mark_beyond_latest_tag(&mut releases, tag);
    }
    releases
}

/// Marks every release ordered above the `latest`-tagged version as
/// [`beyond_latest_tag`](Release::beyond_latest_tag).
///
/// Fails open when the tag names a version absent from the sorted release list (a registry
/// inconsistency): nothing is marked, so no ceiling applies — the conservative direction for a
/// signal that only ever *restricts* adoption.
fn mark_beyond_latest_tag(releases: &mut [Release], tag: &str) {
    let Some(tag_order) = releases
        .iter()
        .find(|release| version::compare(release.version.as_str(), tag).is_eq())
        .map(|release| release.order.clone())
    else {
        return;
    };
    for release in releases {
        release.beyond_latest_tag = release.order > tag_order;
    }
}

/// Captures the lockfile and every package manifest this plan could rewrite.
fn journal<L: NodeLock>(project: &Project, plan: &Plan) -> Result<ProjectMutationJournal> {
    let mut seen = BTreeSet::new();
    let mut rels = Vec::new();
    push_journal_rel(&mut rels, &mut seen, Utf8PathBuf::from(L::LOCKFILE));
    if let Some(native) = L::NATIVE_MIN_AGE_FILE {
        push_journal_rel(&mut rels, &mut seen, Utf8PathBuf::from(native));
    }
    for change in &plan.changes {
        for rel in manifest::manifest_rels(&change.members) {
            push_journal_rel(&mut rels, &mut seen, rel);
        }
    }
    ProjectMutationJournal::capture(&project.root, rels)
}

/// Reads the root manifest, every manifest this plan could rewrite, and every other manifest the
/// lock names, the baseline exact pins the settled resolve must leave in place
/// ([`ProtectedPins`]) whatever the plan names.
/// A manager whose member evidence reads the workspace manifests
/// ([`NodeLock::WORKSPACE_MANIFESTS`]) adds every member manifest its discovery names, whether or
/// not a lock exists yet, and records which members discovery found, and for Yarn Berry the
/// configuration their bindings depend on, so no trial re-derives them from a project it may have
/// changed.
///
/// The manifests are read, not journaled: cooldown writes none of the extra ones, so a member
/// manifest that is a symbolic or hard link must not block the mutation the way it blocks a
/// journaled write.
fn baseline<L: NodeLock>(project: &Project, plan: &Plan) -> Result<MutationBaseline> {
    let mut rels: Vec<Utf8PathBuf> = vec![Utf8PathBuf::from("package.json")];
    for change in &plan.changes {
        rels.extend(manifest::manifest_rels(&change.members));
    }
    let members: Vec<MemberRef> = locked_member_paths::<L>(project)?
        .into_iter()
        .map(|path| MemberRef {
            name: path.clone(),
            path,
        })
        .collect();
    rels.extend(manifest::manifest_rels(&members));
    let discovery = L::WORKSPACE_MANIFESTS
        .map(|dialect| manifest::workspaces::BaselineDiscovery::run(&project.root, dialect));
    if let Some(discovery) = &discovery {
        rels.extend(discovery.manifests.iter().cloned());
    }
    let mut baseline = MutationBaseline::read(&project.root, rels)?;
    if let Some(discovery) = discovery {
        discovery.record(&mut baseline);
    }
    Ok(baseline)
}

/// The workspace manifests `L`'s member evidence reads, from disk, or `None` for a manager whose
/// lock records its members' declarations itself ([`NodeLock::WORKSPACE_MANIFESTS`]).
fn workspace_manifests<L: NodeLock>(project: &Project) -> Option<WorkspaceManifests> {
    L::WORKSPACE_MANIFESTS.map(|dialect| WorkspaceManifests::read(&project.root, dialect))
}

/// Every workspace member path the on-disk lock names, sorted; empty without a lock.
///
/// A present lock that cannot be read is an error.
/// One that does not parse names no member, and the apply's strict parse reports it.
fn locked_member_paths<L: NodeLock>(project: &Project) -> Result<BTreeSet<String>> {
    let path = project.root.join(L::LOCKFILE);
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(err) => return Err(CoreError::Filesystem(format!("{path}: {err}"))),
    };
    let mut paths: BTreeSet<String> = L::member_paths(&content).into_iter().collect();
    paths.extend(L::member_sources(&content).all_paths());
    Ok(paths)
}

fn push_journal_rel(
    rels: &mut Vec<Utf8PathBuf>,
    seen: &mut BTreeSet<Utf8PathBuf>,
    rel: Utf8PathBuf,
) {
    if seen.insert(rel.clone()) {
        rels.push(rel);
    }
}

/// The lock's content, with the file named in a read failure: the bare `io::Error` says only
/// "No such file or directory", which a report row cannot act on.
fn read_lock<L: NodeLock>(project: &Project) -> Result<String> {
    let path = project.root.join(L::LOCKFILE);
    std::fs::read_to_string(&path)
        .map_err(|error| CoreError::Filesystem(format!("{path}: {error}")))
}

#[async_trait]
impl<L: NodeLock> ToolRead for NpmTool<L> {
    fn evidence(&self, project: &Project) -> Result<cooldown_core::trace::Evidence> {
        use cooldown_core::trace::{EvidenceInput, GraphCoverage, InputRole};
        let mut evidence = cooldown_adapter_util::evidence::native(
            project,
            L::LOCKFILE,
            GraphCoverage::Resolved,
            &[
                ".npmrc",
                ".pnpmfile.cjs",
                "pnpm-workspace.yaml",
                ".yarnrc",
                ".yarnrc.yml",
                "npm-shrinkwrap.json",
            ],
        );
        cooldown_adapter_util::evidence::ancestors(
            &mut evidence,
            &project.root,
            &[".npmrc", ".yarnrc", ".yarnrc.yml"],
        );
        let mut members = locked_member_paths::<L>(project).unwrap_or_else(|err| {
            evidence.limitations.push(err.to_string());
            BTreeSet::new()
        });
        if let Some(workspace) = workspace_manifests::<L>(project) {
            members.extend(workspace.members().map(|(path, _)| path.to_string()));
            if let Some(reason) = workspace.unavailable_reason() {
                evidence.limitations.push(reason.to_string());
            }
        }
        for member in members {
            evidence.inputs.push(EvidenceInput {
                path: project.root.join(member).join("package.json"),
                role: InputRole::Manifest,
            });
        }
        evidence.limitations.push(
            "lifecycle scripts and ambient runtime environment can read additional inputs".into(),
        );
        cooldown_adapter_util::evidence::environment(
            &mut evidence,
            &[
                "NPM_CONFIG_USERCONFIG",
                "npm_config_userconfig",
                "NPM_CONFIG_REGISTRY",
                "npm_config_registry",
                "NODE_OPTIONS",
                "COREPACK_HOME",
                "PNPM_HOME",
            ],
        );
        // An rc file may hold registry credentials, which a trace never records.
        for input in &mut evidence.inputs {
            if matches!(
                input.path.file_name(),
                Some(".npmrc" | ".yarnrc" | ".yarnrc.yml")
            ) {
                input.role = InputRole::Credentials;
            }
        }
        Ok(evidence)
    }

    fn version_command(&self) -> Option<cooldown_core::trace::ToolVersionCommand> {
        Some(cooldown_core::trace::ToolVersionCommand {
            program: self.cmd.program().to_string(),
            arguments: vec!["--version".into()],
        })
    }

    fn id(&self) -> ToolId {
        L::ID
    }

    async fn declarations(&self, project: &Project, name: &str) -> Result<Vec<Declaration>> {
        let content = read_lock::<L>(project)?;
        let workspace = workspace_manifests::<L>(project);
        let index = L::member_sources_in(&content, workspace.as_ref(), &HashSet::new());
        // Yarn classic records no importer entry, so a member's resolved copy is the one its
        // selector identifies, fixed in place or not; every other lock's declarations keep their
        // importer entries alone.
        let selectors = match L::member_attribution_in(&content, workspace.as_ref()) {
            MemberAttribution::Selectors(bindings) => Some(bindings),
            _ => None,
        };
        // Every importer the lock lists, or for yarn classic every workspace member, whatever it
        // declares, so a manifest-only declaration (a peer pnpm did not auto-install) is still
        // found; a single-package lock lists no importers, and its one manifest is the root's.
        let mut paths: BTreeSet<String> = L::member_paths_in(&content, workspace.as_ref())
            .into_iter()
            .collect();
        paths.extend(index.all_paths());
        if paths.is_empty() {
            paths.insert(".".to_string());
        }
        let names = member_names(&project.root, &paths.iter().cloned().collect());
        let mut declarations = Vec::new();
        for path in paths {
            let entry = index
                .entries_of(&path)
                .get(name)
                .map(|entry| (*entry).clone());
            let declared = manifest::member_declaration(&project.root, &path, name)?;
            let member = MemberRef {
                name: names.get(&path).cloned().unwrap_or_else(|| path.clone()),
                path,
            };
            match (declared, entry) {
                (None, None) => {}
                // The manifest says how the member declares the name, one row per distinct range:
                // the lock records a single specifier per importer, so a caret in `dependencies`
                // beside an exact pin in `devDependencies` would otherwise show as the caret alone.
                (Some(declared), entry) => {
                    let resolved = entry.map(|entry| entry.version).or_else(|| {
                        selectors
                            .as_ref()?
                            .bound_version(&member.path, name)
                            .map(str::to_string)
                    });
                    for manifest::RangeFields { range, fields } in declared.by_range() {
                        declarations.push(Declaration {
                            member: member.clone(),
                            range: Some(range),
                            resolved: resolved.clone(),
                            fields: fields.iter().map(ToString::to_string).collect(),
                        });
                    }
                }
                // Only the lock records the declaration.
                (None, Some(entry)) => declarations.push(Declaration {
                    member,
                    range: entry.specifier,
                    resolved: Some(entry.version),
                    fields: Vec::new(),
                }),
            }
        }
        Ok(declarations)
    }

    async fn rescope_members(
        &self,
        project: &Project,
        deps: &mut [Dependency],
        excluded: &[MemberRef],
    ) -> Result<()> {
        // The same per-importer records `dependencies` derived these facts from, minus the excluded
        // importers: an excluded importer's exact pin or range must neither hold nor loosen a row
        // the run manages.
        let content = read_lock::<L>(project)?;
        let excluded: HashSet<String> = excluded.iter().map(|member| member.path.clone()).collect();
        let workspace = workspace_manifests::<L>(project);
        let index = L::member_sources_in(&content, workspace.as_ref(), &excluded);
        for dep in deps
            .iter_mut()
            .filter(|dep| dep.direct && !dep.members.is_empty())
        {
            let name = dep.package.name.as_str();
            let version = dep.current.as_str();
            dep.pinned = index.is_exact_pinned(name, version);
            dep.declared_bound =
                editable_declared_bound(&project.root, &index, &dep.members, name, version)?;
        }
        Ok(())
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            has_pseudo: false,
            has_incompatible: false,
            // npm, pnpm, yarn, and bun all resolve from the npm registry, whose mutable `latest`
            // dist-tag caps candidate adoption (Release::beyond_latest_tag).
            has_dist_tags: true,
            can_sync: true,
            artifact_granular: false,
            advisory_ecosystem: Some("npm"),
            honors_generated_members: false,
        }
    }

    fn project_marker(&self) -> cooldown_core::ProjectMarker {
        // The lockfile sits at the workspace root; nested `package.json`s share it (no nested lock).
        ProjectMarker {
            marker: L::LOCKFILE,
            manifest: "package.json",
            alternate_manifests: &[],
            workspace_root: true,
        }
    }

    fn classify_update_kind(&self, from: &str, to: &str) -> Option<UpdateKind> {
        version::classify_kind(from, to)
    }

    /// The lock's origin evidence says where the *locked* artifact came from; adopting a shortened
    /// window fetches a *future* target under the manager's effective registry routing, whose
    /// global and builtin layers no file walk can locate.
    /// So at feed time the binary itself is asked (`<bin> config list --json`, memoized per root)
    /// and every identity it reroutes — or, when the query fails or the manager offers no such
    /// query (yarn) — every identity at all, is withheld.
    /// For pnpm, whose lock names no registry per entry, the query is the other half of the proof
    /// rather than a veto: the effective `registry` must be stated and public
    /// ([`EffectiveRegistryQuery::Proves`]).
    async fn confirm_advisory_identities(&self, project: &Project, deps: &mut [Dependency]) {
        if deps.iter().all(|dep| dep.advisory_identity.is_none()) {
            return;
        }
        match self.effective_overrides(&project.root).await {
            Some(overrides) => {
                for dep in deps {
                    if dep.advisory_identity.is_some() && overrides.reroutes(&dep.package.name) {
                        dep.advisory_identity = None;
                    }
                }
            }
            None => {
                for dep in deps {
                    dep.advisory_identity = None;
                }
            }
        }
    }

    async fn dependencies(&self, project: &Project, scope: DepScope) -> Result<Vec<Dependency>> {
        let content = read_lock::<L>(project)?;
        let entries = L::parse(&content)?;
        // Which workspace member(s) own each resolved copy, for source attribution; empty for lock
        // formats without per-member data (npm v1, an unsupported bun.lock, a yarn classic lock
        // whose workspace members cannot all be discovered).
        // npm's index attributes a copy only to the members whose own install-tree lookup binds
        // it, so a nested duplicate of a declared name stays transitive, and yarn's only to the
        // members whose own declaration identifies it, a copy no edit may move included.
        // Member paths are resolved to package names once, by reading each member's
        // `package.json`.
        let workspace = workspace_manifests::<L>(project);
        let member_index = L::member_sources_in(&content, workspace.as_ref(), &HashSet::new());
        let member_names = member_names(&project.root, &member_index.all_paths());
        // Direct-ness comes from the same importer data as attribution: a dependency is direct iff an
        // importer declares it. For pnpm this is version-exact, so a name declared at one version but
        // only pulled in transitively at another (a second copy in the graph) is split correctly —
        // the transitive copy is not reported as a direct dependency with a blank source. Lock
        // formats without importer data fall back to the root `package.json`'s declared names.
        // npm's v2/v3 index already gives an alias's release no owner, since a lookup stopping at
        // an alias slot binds no copy of either name, while a member's own copy from any source
        // keeps its owner even when an alias installs a registry release of the same version.
        let alias_only = L::alias_only_versions(&content);
        let manifest_direct = if member_index.is_authoritative() {
            None
        } else {
            Some(ManifestDirect {
                names: manifest::direct_names(&project.manifest)?,
                alias_only: &alias_only,
            })
        };

        // Advisory identity needs positive origin evidence: the lock entry's own record — npm's and
        // yarn's `resolved` URL naming the public npm registry, or pnpm's registry-only resolution
        // shape and Yarn Berry's binding-free npm locator, whose registry the feed-time query then
        // has to name (see `confirm_advisory_identities`).
        // A format without a per-entry record (bun) grants nothing; the config layers can only veto
        // a granted identity, never substitute for the record.
        // A manager that never reads npm's configuration (Yarn Berry) gets no veto from it.
        let registry_overrides = if L::NPMRC_ROUTING {
            crate::npmrc::RegistryOverrides::read(&project.root, L::NATIVE_MIN_AGE_FILE)
        } else {
            crate::npmrc::RegistryOverrides::none()
        };
        let mut seen: HashMap<(String, String), usize> = HashMap::new();
        let mut deps: Vec<Dependency> = Vec::new();
        for NameVersion {
            name,
            version,
            origin,
        } in entries
        {
            // A non-registry resolution — an injected workspace package (`file:`/`link:`), a git
            // or tarball URL — has no registry release history to evaluate and, like cargo's
            // non-registry sources, is not cooldown's to move. The `:` discriminates: registry
            // versions are semver strings, which never contain one.
            if version.contains(':') {
                continue;
            }
            // On a v2/v3 lock a copy is owned only by the members whose own lookup binds it, so one
            // nested under an unrelated dependency gives a declaration of its name no claim.
            let member_paths = member_index.members_for(&name, &version);
            // A name some member declares through a binding the lock does not prove has no owner,
            // and every copy of it is direct, so the unproven declaration never reads as a
            // transitive one; a release only aliases install is no copy of it.
            let unattributed =
                member_index.is_unattributed(&name) && !alias_only.contains(&name, &version);
            let is_direct = match &manifest_direct {
                Some(fallback) => fallback.claims(&name, &version),
                None => unattributed || !member_paths.is_empty(),
            };
            if scope == DepScope::Direct && !is_direct {
                continue;
            }
            let advisory_identity =
                crate::npmrc::advisory_identity(&name, &origin, &registry_overrides);
            // A name can resolve to the same version via several paths, which share one row.
            // Any of them proving the release came from the public registry grants its identity,
            // whichever the lock lists first.
            let release = (name.clone(), version.clone());
            if let Some(&row) = seen.get(&release) {
                if let Some(dep) = deps.get_mut(row)
                    && dep.advisory_identity.is_none()
                {
                    dep.advisory_identity = advisory_identity;
                }
                continue;
            }
            seen.insert(release, deps.len());
            let members: Vec<MemberRef> = member_paths
                .into_iter()
                .map(|path| MemberRef {
                    name: member_names
                        .get(&path)
                        .cloned()
                        .unwrap_or_else(|| path.clone()),
                    path,
                })
                .collect();
            let pinned = member_index.is_exact_pinned(&name, &version);
            let declared_bound = if is_direct {
                editable_declared_bound(&project.root, &member_index, &members, &name, &version)?
            } else {
                None
            };
            deps.push(Dependency {
                package: PackageId::new(L::ID, name, Some(NPM.to_string())),
                advisory_identity,
                current: Version::new(version.clone()),
                current_quality: classify_quality(&version),
                direct: is_direct,
                artifacts: Vec::new(),
                graph_floor: None,
                graph_ceiling: None,
                declared_bound,
                members,
                pinned,
                hold_edges: Vec::new(),
            });
        }
        Ok(deps)
    }

    /// A manager whose members are attributed through the workspace manifests
    /// ([`NodeLock::WORKSPACE_MANIFESTS`]) warns when that evidence is lost: when discovery
    /// cannot establish every member, or the lock is one the manager's own reader would refuse.
    /// The warning names what is lost.
    /// Yarn classic's rows then fall back to the root manifest's names, so no member owns a copy
    /// and no candidate lands.
    /// Yarn Berry's rows count every copy of a name a workspace declares as direct, owned by no
    /// member, so no landing is proven and no exact pin is protected.
    /// A refused lock whose rows cannot be read either has nothing to fall back to, so it is the
    /// error [`NodeLock::parse`] returns instead, as a Yarn classic lock always is, since both its
    /// reads share Yarn's grammar.
    ///
    /// A Yarn Berry lock whose workspaces are known can still leave single declarations unproven
    /// ([`YarnBindings::unattributed`](crate::lock::YarnBindings::unattributed)), which one
    /// warning lists with why.
    async fn manifest_notices(&self, project: &Project) -> Result<Vec<Diagnostic>> {
        let (Some(dialect), Some(workspace)) =
            (L::WORKSPACE_MANIFESTS, workspace_manifests::<L>(project))
        else {
            return Ok(Vec::new());
        };
        let (kind, cause) = if let Some(reason) = workspace.unavailable_reason() {
            let cause = match dialect {
                WorkspaceDialect::Classic => {
                    format!("its workspace members could not all be discovered ({reason})")
                }
                WorkspaceDialect::Berry => format!(
                    "how Yarn binds its workspace members' declarations could not be established ({reason})"
                ),
            };
            (DiagnosticKind::Config, cause)
        } else {
            let content = read_lock::<L>(project)?;
            match L::member_attribution_in(&content, Some(&workspace)) {
                MemberAttribution::Unknown => {
                    // A lock whose rows cannot be read either has no rows to fall back to.
                    L::parse(&content)?;
                    (
                        DiagnosticKind::LockfileUnreadable,
                        format!("{} is no lock {} itself would read", L::LOCKFILE, L::BIN),
                    )
                }
                MemberAttribution::Selectors(bindings) => {
                    return Ok(unattributed_notice(&bindings).into_iter().collect());
                }
                MemberAttribution::Importers(_)
                | MemberAttribution::InstallTree(_)
                | MemberAttribution::PackageKeys(_) => return Ok(Vec::new()),
            }
        };
        let lost = match dialect {
            WorkspaceDialect::Classic => {
                "the rows follow the root package.json alone and no candidate lands"
            }
            WorkspaceDialect::Berry => {
                "every locked copy of a name a workspace declares is reported as a direct dependency of no member, no landing is proven, and no member's exact manifest pin is protected from another candidate's resolve"
            }
        };
        Ok(vec![
            Diagnostic::new(
                kind,
                format!(
                    "{cause}, so cooldown attributes no dependency to a workspace member: {lost}"
                ),
            )
            .with_path("package.json"),
        ])
    }

    async fn native_policy(&self, _project: &Project) -> Result<Option<NativePolicyLayer>> {
        // npm has no standard in-manifest cooldown/freeze field, so there is no native layer.
        Ok(None)
    }

    async fn verify_lock_current(&self, project: &Project) -> Result<LockVerifyReport> {
        if L::ID == crate::lock::Npm::ID {
            return crate::npm_ci::lock_current(
                &self.cmd,
                &project.root,
                &self.verify_scratch("npm-verify")?,
                self.registry.offline(),
            )
            .await;
        }
        if L::ID == crate::lock::Bun::ID {
            return crate::bun_frozen::lock_current(
                &self.cmd,
                &project.root,
                &self.verify_scratch("bun-verify")?,
                self.registry.offline(),
            )
            .await;
        }
        let Some(args) = L::verify_current_args() else {
            return Ok(verify_current_unknown(L::LOCKFILE));
        };
        self.cmd
            .lock_report(
                &project.root,
                &args,
                L::LOCKFILE,
                L::verify_refusal_is_stale,
            )
            .await
    }
}

#[async_trait]
impl<L: NodeLock> ReleaseFetcher for NpmTool<L> {
    async fn releases(
        &self,
        dep: &Dependency,
        fetch: &FetchContext<'_>,
        _candidates: CandidateScope,
    ) -> Result<Vec<Release>> {
        let packument = self.registry.packument(&dep.package, fetch.batch).await?;
        Ok(build_releases(
            dep.current.as_str(),
            packument.releases,
            packument.latest_tag.as_deref(),
        ))
    }

    fn classify_declared_bound(&self, dep: &Dependency, releases: &mut [Release]) {
        if let Some(requirement) = dep.declared_bound.as_deref() {
            for release in releases {
                release.beyond_declared_bound =
                    !version::version_in_range(requirement, release.version.as_str());
            }
        }
    }

    async fn locked_release(&self, dep: &Dependency, fetch: &FetchContext<'_>) -> Result<Release> {
        let time = self
            .registry
            .locked_published_at(&dep.package, &dep.current, fetch.batch)
            .await?;
        Ok(Release {
            version: dep.current.clone(),
            order: ReleaseOrder(Vec::new()),
            major: version::major_key(dep.current.as_str()),
            major_number: version::major_number(dep.current.as_str()),
            kind_from_current: None,
            beyond_declared_bound: false,
            beyond_latest_tag: false,
            published_at: time,
            yanked: false,
            quality: dep.current_quality,
        })
    }
}

/// Whether a whole-graph resolve moved the binding of any of `change`'s declaring members.
///
/// Judged per member, not per name: another copy of the name moving says nothing about the
/// members' own copy, and a converged re-run, where no member's binding moved, reports zero
/// applied (no oscillation).
fn members_moved(change: &Change, before: &MemberIndex, after: &MemberIndex) -> bool {
    let name = change.package.name.as_str();
    change.members.iter().any(|member| {
        before.resolved_version(&member.path, name) != after.resolved_version(&member.path, name)
    })
}

/// Whether the lock on disk resolves `change` at exactly its target ([`LandedLock::reached`]).
#[cfg(test)]
fn exact_target_reached<L: NodeLock>(
    project: &Project,
    change: &Change,
    workspace: Option<&WorkspaceManifests>,
) -> Result<bool> {
    let content = read_lock::<L>(project)?;
    Ok(LandedLock::of::<L>(&content, workspace)?.reached(change))
}

/// A settled lock read once, against which the landing of any number of changes is judged
/// ([`exact_target_reached`]).
struct LandedLock {
    attribution: MemberAttribution,
    members: MemberIndex,
}

impl LandedLock {
    /// The settled lock `content`, read through the `workspace` manifests where the manager needs
    /// them.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] when the lock cannot be parsed: fresh content a resolver just wrote
    /// is never judged as an empty graph.
    fn of<L: NodeLock>(content: &str, workspace: Option<&WorkspaceManifests>) -> Result<Self> {
        L::parse(content)?;
        Ok(LandedLock {
            attribution: L::member_attribution_in(content, workspace),
            members: L::member_sources(content),
        })
    }

    /// Whether the re-locked graph resolves `change` at exactly its target in every declaring
    /// member: on its selector's binding (yarn, read through the manifests cooldown's edits left,
    /// which [`Self::of`] was given), on the copy the index attributes to it (bun, the copy the
    /// executor's final check reads too), or on its physical install-tree instance (npm).
    /// pnpm lands every candidate through its joint resolve, so its importers never reach here.
    ///
    /// A change without members, or a lock that attributes nothing per member, proves no landing:
    /// a copy of the name elsewhere says nothing about the declaration that was moved.
    /// The per-package apply holds such a change before it lands ([`decide_candidate`]).
    ///
    /// A recorded install tree is authoritative for every declaring member: each must bind a
    /// registry copy of the name itself at the target
    /// ([`member_registry_version`](crate::lock::InstallPaths::member_registry_version)), one no
    /// declaration marks as a remote tarball ([`MemberIndex::non_registry_owners`]).
    /// A member bound to nothing, to a link, a git source, or a local or remote tarball, or to an
    /// npm alias that installs another package at the name's slot proves no landing, even when that
    /// slot's version equals the target or a genuine copy at the target sits elsewhere in the tree.
    ///
    /// A successful install command is not proof: `npm install <name>@<version> --before=<cutoff>`
    /// exits 0 yet lands the newest pre-cutoff version when the requested one is newer than the
    /// cutoff, so the landing must be read back from the lock.
    fn reached(&self, change: &Change) -> bool {
        let target = change.to.as_str();
        let name = change.package.name.as_str();
        if change.members.is_empty() {
            return false;
        }
        let members = || change.members.iter().map(|member| member.path.as_str());
        match &self.attribution {
            MemberAttribution::Selectors(bindings) => members().all(|member| {
                bindings.resolution(member, name) == MemberResolution::Resolved(target)
            }),
            MemberAttribution::PackageKeys(_) => {
                let owners = self.members.members_for(name, target);
                members().all(|member| owners.iter().any(|owner| owner == member))
            }
            MemberAttribution::InstallTree(paths) => {
                let non_registry = self.members.non_registry_owners(name, target);
                members().all(|member| {
                    paths.member_registry_version(member, name) == Some(target)
                        && !non_registry.iter().any(|owner| owner == member)
                })
            }
            // pnpm lands every candidate through its joint resolve, never one at a time.
            MemberAttribution::Importers(_) | MemberAttribution::Unknown => false,
        }
    }
}

/// What the per-package apply does with one candidate, decided before anything is written.
enum CandidateDecision {
    /// Land it through this transaction, judging the settled lock against these pin rewrites and
    /// reading its selectors through these manifest edits.
    Land {
        landing: ExactLanding,
        authorized: AuthorizedPins,
        edits: ManifestEdits,
    },
    /// Skip it with this row.
    Skip(Skipped),
}

/// What the baseline lock of a per-package apply says about the copies its candidates move.
struct LandingBaseline {
    /// The releases only npm aliases install ([`NodeLock::alias_only_versions`]).
    alias_only: AliasOnlyVersions,
    /// The members owning each copy, and which of them bind it through a source of their own.
    members: MemberIndex,
}

impl LandingBaseline {
    /// The baseline of `lock`, read through the baseline `workspace` manifests where `L` needs
    /// them; an absent lock records no copy.
    fn of<L: NodeLock>(lock: Option<&str>, workspace: Option<&WorkspaceManifests>) -> Self {
        LandingBaseline {
            alias_only: lock.map(L::alias_only_versions).unwrap_or_default(),
            members: lock
                .map(|lock| L::member_sources_in(lock, workspace, &HashSet::new()))
                .unwrap_or_default(),
        }
    }
}

/// The collateral rows of a per-package apply that started from the lock `started`, whose newest
/// copies are `before`: every move to the lock the landings left that `applied` does not report,
/// read per selector where the lock binds by selector ([`NodeLock::bindings`]), and by each name's
/// newest copy otherwise.
///
/// An applied row reports the moves of the selectors its members request in `workspace`.
///
/// # Errors
///
/// Returns a [`CoreError`] when the settled lock cannot be read or parsed.
fn settled_collateral<L: NodeLock>(
    project: &Project,
    workspace: Option<&WorkspaceManifests>,
    started: Option<&str>,
    before: &HashMap<String, String>,
    applied: &[Change],
) -> Result<Vec<Change>> {
    let settled = match std::fs::read_to_string(project.root.join(L::LOCKFILE)) {
        Ok(content) => Some(content),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if let (Some(started), Some(settled)) = (
        started.and_then(L::bindings),
        settled.as_deref().and_then(L::bindings),
    ) {
        let owned: HashSet<String> = workspace.map_or_else(HashSet::new, |workspace| {
            applied
                .iter()
                .flat_map(|change| {
                    change.members.iter().filter_map(|member| {
                        let member = member.path.as_str();
                        L::member_selector(workspace, member, &change.package.name)
                    })
                })
                .collect()
        });
        return Ok(binding_collateral::<L>(&started, &settled, &owned));
    }
    // This is fresh post-install content the driver just wrote, so the earlier strict reads
    // prove nothing about it: a failed parse must fail the batch rather than diff against an
    // empty map that hides every collateral move. Only an absent lock diffs as empty.
    Ok(collateral_changes::<L>(
        before,
        &versions_in::<L>(settled.as_deref())?,
        applied,
    ))
}

/// The row rejecting `change`, whose install succeeded without binding its target, as the
/// resolver's, its detail what the settled lock binds for the change under the manifests the
/// landing left in `workspace` ([`miss_detail`]).
///
/// # Errors
///
/// Returns a [`CoreError`] when the lock cannot be read.
fn unreached_row<L: NodeLock>(
    project: &Project,
    change: &Change,
    workspace: Option<&WorkspaceManifests>,
) -> Result<Skipped> {
    let content = read_lock::<L>(project)?;
    Ok(Skipped {
        change: change.clone(),
        reason: SkipReason::ResolverConflict,
        offending: Some(change.package.clone()),
        detail: Some(miss_detail::<L>(&content, workspace, change)),
    })
}

/// The detail of the row whose landing requested `change.to` without the lock `content` binding
/// it: each member's own binding of the name that missed the target, where the lock attributes
/// one to the member under `workspace`, and none of the name's other copies.
pub(crate) fn miss_detail<L: NodeLock>(
    content: &str,
    workspace: Option<&WorkspaceManifests>,
    change: &Change,
) -> String {
    let name = change.package.name.as_str();
    let to = change.to.as_str();
    let attribution = L::member_attribution_in(content, workspace);
    let resolution = |member: &str| match &attribution {
        MemberAttribution::Selectors(bindings) => match bindings.resolution(member, name) {
            MemberResolution::Resolved(version) => Some(version.to_string()),
            _ => None,
        },
        MemberAttribution::PackageKeys(bindings) => match bindings.resolution(member, name) {
            MemberResolution::Resolved(version) => Some(version.to_string()),
            _ => None,
        },
        MemberAttribution::Importers(_)
        | MemberAttribution::InstallTree(_)
        | MemberAttribution::Unknown => None,
    };
    let missed: Vec<String> = change
        .members
        .iter()
        .map(|member| member.path.as_str())
        .filter_map(|member| {
            let version = resolution(member).filter(|version| version != to)?;
            let member = if member == "." { "the root" } else { member };
            Some(format!("{member} binds {name} {version}"))
        })
        .collect();
    if missed.is_empty() {
        return format!("requested {to} did not land");
    }
    format!("requested {to} did not land: {}", missed.join("; "))
}

/// The newest locked version of each name in the lock `content`, or none without a lock.
///
/// # Errors
///
/// Returns a [`CoreError`] when the lock cannot be parsed.
fn versions_in<L: NodeLock>(content: Option<&str>) -> Result<HashMap<String, String>> {
    Ok(content
        .map(locked_versions::<L>)
        .transpose()?
        .unwrap_or_default())
}

/// The row `runner` holds `change` with before its landing runs, or `None` to land it.
///
/// A held candidate is restored while the disk holds what `state` expects, the state cooldown's
/// own edits left before the hold read anything.
/// The row's detail is redacted, since a runner quotes declarations and tool output, which may
/// carry registry credentials.
fn runner_hold<L: NodeLock>(
    runner: &dyn CandidateRunner,
    project: &Project,
    plan: &Plan,
    change: &Change,
    candidate_journal: &ProjectMutationJournal,
    state: &mut ProjectMutationState,
) -> Result<Option<Skipped>> {
    let lock = journaled_lock::<L>(candidate_journal);
    let Some(mut held) = runner.hold(project, plan, change, lock)? else {
        return Ok(None);
    };
    state.restore_journal(candidate_journal)?;
    held.detail = held.detail.as_deref().map(redact::url_secrets);
    Ok(Some(held))
}

/// The row skipping `change`, whose landing failed with the candidate's own `error`, with the
/// detail `runner` gives it, redacted as a hold's is ([`runner_hold`]).
///
/// # Errors
///
/// Returns `error` itself when it is a local environment failure.
fn failed_landing_row(
    runner: &dyn CandidateRunner,
    change: &Change,
    error: CoreError,
) -> Result<Skipped> {
    let detail = runner
        .skip_detail(&error)
        .as_deref()
        .map(redact::url_secrets);
    let mut skipped = skipped_on_apply_error(change, error)?;
    skipped.detail = skipped.detail.or(detail);
    Ok(skipped)
}

/// Plans one per-package candidate's landing ([`candidate_landing`]), or the row that skips it.
///
/// A release the baseline lock installs only through npm aliases
/// ([`NodeLock::alias_only_versions`]) is not eligible.
/// It has no declaration of its own, so the manifest fallback would find the root's unrelated
/// declaration of the target's name and rewrite it, bypassing the pin hold, which guards only
/// direct changes.
///
/// Any other transitive candidate is rejected too, before any manifest is inspected.
/// No member owns its copy, so with its empty members the manifest fallback would reach the root's
/// declaration of the name, which binds another copy, and the landing moves a copy only through a
/// declaration of its own.
/// A direct candidate without members, which a lock without per-member attribution plans, is not
/// eligible either: no member is known to own its copy, so neither the declaration to edit nor
/// the binding to judge the landing at is known.
///
/// A direct candidate is not eligible either when a member binds its copy in a way no edit of its
/// declaration is proven to move ([`MemberIndex::fixed_owners`]): a source of its own, a git
/// dependency or a local or remote tarball, and for yarn classic a local path, a selector the root
/// `resolutions` can rewrite, a name a workspace package carries, an origin that is no registry
/// tarball, or a registry reference to the name itself (`"chalk": "npm:chalk@^4.1.0"`), which no
/// widen rewrites.
/// The member declares it directly, but npm's exact pin would replace that source with a registry
/// release, and no range the widen writes is proven to land one either.
/// The row names each such member with its reason.
/// That check runs first: an alias can install a registry release of the same version beside
/// such a copy, and the copy still has its owner, so the row names the source rather than the
/// alias.
///
/// A candidate whose name some member declares through a binding the lock does not prove
/// ([`MemberIndex::is_unattributed`]) is held before all of these: its row is direct but owned by
/// no member, so neither a declaration to edit nor a member to judge the landing at is known.
///
/// A candidate that lands has its authorized manifest edits written through `state`.
fn decide_candidate<L: NodeLock>(
    project: &Project,
    plan: &Plan,
    change: &Change,
    baseline: &LandingBaseline,
    state: &mut ProjectMutationState,
) -> Result<CandidateDecision> {
    let skip = |reason, detail| {
        CandidateDecision::Skip(Skipped {
            change: change.clone(),
            reason,
            offending: Some(change.package.clone()),
            detail,
        })
    };
    let name = &change.package.name;
    if baseline.members.is_unattributed(name) {
        let detail = format!(
            "cooldown cannot prove which copy of {name} its declaring workspace members bind, so no declaration is known to move {name}@{}",
            change.from
        );
        return Ok(skip(SkipReason::NotEligible, Some(detail)));
    }
    let fixed = baseline.members.fixed_owners(name, change.from.as_str());
    let mut held: BTreeMap<FixedBinding, Vec<String>> = BTreeMap::new();
    for member in &change.members {
        for FixedOwner { reason, .. } in fixed.iter().filter(|owner| owner.member == member.path) {
            held.entry(*reason).or_default().push(member.name.clone());
        }
    }
    if !held.is_empty() {
        let copy = format!("{name}@{}", change.from);
        let detail = held
            .iter()
            .map(|(reason, members)| fixed_binding_detail(*reason, &copy, name, members))
            .collect::<Vec<_>>()
            .join("; ");
        return Ok(skip(SkipReason::NotEligible, Some(detail)));
    }
    if baseline.alias_only.contains(name, change.from.as_str()) {
        let detail = format!(
            "{name}@{} is installed only through an npm alias, so no declaration of {name} owns it",
            change.from
        );
        return Ok(skip(SkipReason::NotEligible, Some(detail)));
    }
    if !change.direct {
        let detail = format!(
            "{name}@{} is a transitive copy that no member's declaration binds, so no manifest edit may move it",
            change.from
        );
        return Ok(skip(SkipReason::NotEligible, Some(detail)));
    }
    if change.members.is_empty() {
        let detail = format!(
            "cooldown cannot attribute {name}@{} to the workspace member declaring it, so no declaration is proven to move it",
            change.from
        );
        return Ok(skip(SkipReason::NotEligible, Some(detail)));
    }
    Ok(
        match candidate_landing::<L>(project, change, plan.rewrite, plan.rewrite_pins, state)? {
            LandingPlan::Land {
                landing,
                authorized,
                edits,
            } => CandidateDecision::Land {
                landing,
                authorized,
                edits,
            },
            LandingPlan::NotEligible => skip(SkipReason::NotEligible, None),
            LandingPlan::PinHeld { detail } => skip(SkipReason::PinHeld, Some(detail)),
        },
    )
}

/// The warning listing every name a workspace member declares through a binding the lock does not
/// prove, each with those members and why, or `None` when every binding is proven.
fn unattributed_notice(bindings: &YarnBindings) -> Option<Diagnostic> {
    let names = bindings.unattributed();
    if names.is_empty() {
        return None;
    }
    let listed = names
        .iter()
        .flat_map(|UnattributedName { name, declarations }| {
            let mut by_reason: BTreeMap<Unproven, Vec<&str>> = BTreeMap::new();
            for UnprovenDeclaration { member, reason } in declarations {
                by_reason.entry(*reason).or_default().push(member);
            }
            by_reason.into_iter().map(move |(reason, members)| {
                format!("{name} in {} ({})", members.join(", "), reason.describe())
            })
        })
        .collect::<Vec<_>>()
        .join("; ");
    Some(
        Diagnostic::new(
            DiagnosticKind::Config,
            format!(
                "cooldown cannot prove which locked copy these workspace declarations bind: {listed}; every locked copy of these names is reported as a direct dependency of no member, none is landed, and their exact manifest pins are not protected"
            ),
        )
        .with_path("package.json"),
    )
}

/// Why `copy` (`name@version`) is not eligible for `members`, which bind it as `reason` says.
fn fixed_binding_detail(
    reason: FixedBinding,
    copy: &str,
    name: &str,
    members: &[String],
) -> String {
    let members = list_members(members);
    match reason {
        FixedBinding::OwnSource => format!(
            "{copy} is installed for {members} from a source of its own (git, or a local or remote tarball), so no registry release may replace it through that declaration"
        ),
        FixedBinding::LocalPath => format!(
            "{copy} is installed for {members} from a local path (`file:` or `link:`), so no registry release may replace it through that declaration"
        ),
        FixedBinding::Resolutions => format!(
            "{copy} is resolved for {members} under the root `resolutions` field, which overrides any range a manifest edit writes; edit the resolution to move it"
        ),
        FixedBinding::WorkspaceName => format!(
            "{name} is also a workspace package's name, which Yarn links in place of a registry release whenever its version satisfies the range, so no manifest edit is proven to move {copy} for {members}"
        ),
        FixedBinding::UnrecognizedOrigin => format!(
            "{copy} is locked for {members} from a URL that is no registry tarball of it, so no manifest edit is proven to land a registry release in its place"
        ),
        FixedBinding::SelfAlias => format!(
            "{copy} is declared for {members} through an `npm:` or `yarn:` reference to {name} itself, which cooldown never rewrites, so no manifest edit may move it"
        ),
    }
}

/// A net version change `apply` derived from the before/after lock diff for a package the plan did not
/// itself name — collateral movement the whole-graph re-resolve forced. Reported so no package's
/// version change is ever silent: a transitive pushed backward (or forward) to keep the lock
/// consistent surfaces as its own report row.
fn collateral_change<L: NodeLock>(name: &str, from: &str, to: &str) -> Change {
    Change {
        package: PackageId::new(L::ID, name.to_string(), Some(NPM.to_string())),
        from: Version::new(from.to_string()),
        to: Version::new(to.to_string()),
        // A collateral move is transitive consistency churn, not a directly-declared bump; its update
        // kind is informational only and `Minor` is the neutral label the renderer shows.
        kind: cooldown_core::UpdateKind::Minor,
        downgrade: version::compare(to, from).is_lt(),
        direct: false,
        members: Vec::new(),
    }
}

/// The net version changes of the before/after lock diff that `applied` does not already report,
/// as sorted collateral rows.
///
/// Exclusion is by landing spot — an applied row for the same name whose target semantically
/// equals the movement's destination — not by planned package name: a planned candidate the
/// resolve *held* can still have been floated off its baseline, and that real movement must
/// surface beside its held skip row instead of being silently dropped. An applied row claiming a
/// *different* landing (a directional overshoot the executor re-verifies into a skip) does not
/// suppress the movement row either. Matching the destination rather than the exact `(from, to)`
/// pair keeps a candidate planned off a stale duplicate copy — whose newest-copy baseline differs
/// from the planned `from` — from double-reporting its move.
fn collateral_changes<L: NodeLock>(
    before: &HashMap<String, String>,
    after: &HashMap<String, String>,
    applied: &[Change],
) -> Vec<Change> {
    let reported = |name: &str, to: &str| {
        applied.iter().any(|change| {
            change.package.name == name && version::compare(change.to.as_str(), to).is_eq()
        })
    };
    let mut changes: Vec<Change> = before
        .iter()
        .filter_map(|(name, from)| {
            let to = after.get(name)?;
            (version::compare(from, to).is_ne() && !reported(name, to))
                .then(|| collateral_change::<L>(name, from, to))
        })
        .collect();
    changes.sort_by(|a, b| a.package.name.cmp(&b.package.name));
    changes
}

/// One release move of a name between two locks.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct BindingMove {
    name: String,
    from: String,
    to: String,
}

/// The moves of every selector bound in both locks `before` and `after`, as sorted collateral
/// rows ([`NodeLock::bindings`]), but for the `owned` selectors, whose moves the applied rows
/// report.
///
/// A selector bound in one lock alone moved nothing: the release it binds joined or left the
/// graph, which the graph gate judges.
fn binding_collateral<L: NodeLock>(
    before: &[LockBinding],
    after: &[LockBinding],
    owned: &HashSet<String>,
) -> Vec<Change> {
    let after: HashMap<&str, &LockBinding> = after
        .iter()
        .map(|binding| (binding.selector.as_str(), binding))
        .collect();
    let moves: BTreeSet<BindingMove> = before
        .iter()
        .filter(|binding| !owned.contains(&binding.selector))
        .filter_map(|binding| {
            let moved = after.get(binding.selector.as_str())?;
            (moved.version != binding.version).then(|| BindingMove {
                name: binding.name.clone(),
                from: binding.version.clone(),
                to: moved.version.clone(),
            })
        })
        .collect();
    moves
        .into_iter()
        .map(|BindingMove { name, from, to }| collateral_change::<L>(&name, &from, &to))
        .collect()
}

/// Whether `landed` is at or beyond `change`'s target, respecting the move's direction (a forward
/// move must reach at/above its target, a downgrade at/below it).
fn satisfies_target(change: &Change, landed: &str) -> bool {
    let ordering = version::compare(landed, change.to.as_str());
    if change.downgrade {
        ordering.is_le()
    } else {
        ordering.is_ge()
    }
}

/// Whether a planned candidate landed at or beyond its target in **every** declaring member.
///
/// Checked per declaring member, not against the name's newest copy: a multi-version dependency can
/// leave one member short of the target even though the name's newest copy — a higher line owned by
/// another member — already sits at it.
/// Checking only the newest copy would falsely report such a candidate as landed.
///
/// Every member must have reached the target: an exact-pinned candidate is all-or-nothing by
/// construction (the resolve loop rolls a missed landing back — [`missed_landings`]), and a
/// range-floated candidate the resolver moved in only some members has not landed the planned move
/// either — it is held, and the float itself surfaces as a collateral row.
/// A change without members is judged on its copy's own edges instead ([`settled_verdict`]).
fn reached(after_members: &MemberIndex, change: &Change) -> bool {
    let name = change.package.name.as_str();
    change.members.iter().all(|member| {
        after_members
            .resolved_version(&member.path, name)
            .is_some_and(|landed| satisfies_target(change, landed))
    })
}

/// An exact-pinned candidate the joint resolve did not land at its exact target in every declaring
/// importer — not the move that was requested.
///
/// A pin is a request for *every* declaring importer: pnpm can leave one behind (a peer-bound
/// subtree that keeps its copy), all of them (an override that holds the name), or move one past
/// the target.
/// Committing a partial landing would split a name that resolved at one version before the run,
/// and committing any miss would keep the manifest edit of a change the report holds — so the
/// candidate is rejected and the graph re-resolved without it ([`NpmTool::resolve_and_verify`]).
/// Importers the run excludes are not part of this contract.
/// The filtered update never names them, but the override repair ([`NpmTool::resolve_round`])
/// re-resolves the whole workspace under temporary overrides for the planned targets.
/// An excluded importer whose declared range intersects the override's key can therefore move to
/// the target, and the settled-lock guard reports or refuses that move ([`report_excluded_moves`]).
struct MissedLanding {
    index: usize,
    /// The in-scope importers that reached the target.
    landed: Vec<String>,
    /// The in-scope importers that did not, with the version each sits at (`None`: no longer
    /// declared).
    stayed: Vec<(MemberRef, Option<String>)>,
}

/// Judges every exact-pinned candidate of `active` against the post-resolve importer index (see
/// [`MissedLanding`]), at the exact target the executor verifies.
/// A candidate the resolve was never asked to pin — a transitive advance, a held workspace split —
/// has no all-or-nothing contract to enforce, and one without member attribution has nothing to
/// judge per importer.
fn missed_landings(
    active: &Plan,
    multi_version: &HashSet<String>,
    after: &MemberIndex,
) -> Vec<MissedLanding> {
    let mut missed = Vec::new();
    for (index, change) in active.changes.iter().enumerate() {
        let name = change.package.name.as_str();
        if !change.direct || multi_version.contains(name) || change.members.is_empty() {
            continue;
        }
        let mut landed = Vec::new();
        let mut stayed = Vec::new();
        for member in &change.members {
            match after.resolved_version(&member.path, name) {
                Some(version) if version::compare(version, change.to.as_str()).is_eq() => {
                    landed.push(member.name.clone());
                }
                version => stayed.push((member.clone(), version.map(str::to_string))),
            }
        }
        if !stayed.is_empty() {
            missed.push(MissedLanding {
                index,
                landed,
                stayed,
            });
        }
    }
    missed
}

/// The skip row for a rolled-back missed landing: a resolver conflict that names the importers
/// that did and did not take the target, so the rollback is never mistaken for a plain rejection.
/// A miss alone proves only that the target did not land, so a pin no importer took is never
/// blamed on another package's requirement either.
/// Blame goes to the peer-suffixed sibling that held the importer back when one is uniquely
/// identifiable, else to the candidate itself.
/// An importer that declares the package only in `peerDependencies` is the one structural cause
/// cooldown can name ([`peer_only_remedy`]), so the row then says what would let it move instead of
/// ending at the importer's name.
fn missed_landing_skip<L: NodeLock>(
    root: &Utf8Path,
    change: &Change,
    partial: &MissedLanding,
    after_content: &str,
) -> Result<Skipped> {
    let name = change.package.name.as_str();
    let target = change.to.as_str();
    let stayed = partial
        .stayed
        .iter()
        .map(|(member, version)| {
            format!(
                "{} at {}",
                member.name,
                version.as_deref().unwrap_or("no resolved copy")
            )
        })
        .collect::<Vec<_>>();
    // A pin no importer took is blamed on no package: any peer-suffixed key in the lock would
    // otherwise read as the requirement that held it.
    let offending = (!partial.landed.is_empty()).then(|| {
        let offender =
            peer_conflict_blocker(after_content, name).unwrap_or_else(|| name.to_string());
        PackageId::new(L::ID, offender, Some(NPM.to_string()))
    });
    let mut detail = if partial.landed.is_empty() {
        format!(
            "the resolve left {} instead of {target}; rolled back",
            list_members(&stayed)
        )
    } else {
        format!(
            "the resolve landed {target} in {} of {} importers ({}) and left {}; rolled back rather than split {name} across importers",
            partial.landed.len(),
            partial.landed.len() + partial.stayed.len(),
            list_members(&partial.landed),
            list_members(&stayed),
        )
    };
    if let Some(remedy) = peer_only_remedy(root, name, &partial.stayed)? {
        detail.push_str("; ");
        detail.push_str(&remedy);
    }
    Ok(Skipped {
        change: change.clone(),
        reason: SkipReason::ResolverConflict,
        offending,
        detail: Some(detail),
    })
}

/// Why a partial landing is a dead end, when cooldown can tell: the importers among `stayed` that
/// declare `name` only in `peerDependencies`, each group with the change that lets it move.
///
/// pnpm auto-installs a workspace package's own peer and records it in that importer's lock entry,
/// so the importer counts as declaring the name — but `pnpm update` rewrites install fields only,
/// so its copy never advances while every sibling's does (verified against pnpm 11: an importer
/// with `chalk` only under `peerDependencies` kept 4.1.0 while the joint update landed 4.1.2 in
/// the importer beside it).
/// `--rewrite` does not help either, since the declared range already admits the target, so
/// without this sentence the row names the importer and no action.
/// A library keeps its published contract and adds a `devDependencies` entry for the install; an
/// application (`private: true`) publishes a contract to no one and moves the entry to
/// `dependencies`.
/// `None` when no stayed importer is peer-only.
fn peer_only_remedy(
    root: &Utf8Path,
    name: &str,
    stayed: &[(MemberRef, Option<String>)],
) -> Result<Option<String>> {
    let mut libraries = Vec::new();
    let mut applications = Vec::new();
    for (member, _) in stayed {
        let Some(declaration) = manifest::member_declaration(root, &member.path, name)? else {
            continue;
        };
        if !declaration.is_peer_only() {
            continue;
        }
        if declaration.private {
            applications.push(member.name.clone());
        } else {
            libraries.push(member.name.clone());
        }
    }
    let sentence = |members: &[String], remedy: &str| {
        let declares = if members.len() == 1 {
            "declares"
        } else {
            "declare"
        };
        format!(
            "{} {declares} {name} only in `peerDependencies`, which `pnpm update` cannot advance; {remedy} to let it move",
            list_members(members)
        )
    };
    let mut sentences = Vec::new();
    if !libraries.is_empty() {
        sentences.push(sentence(
            &libraries,
            "declare it in `devDependencies` as well",
        ));
    }
    if !applications.is_empty() {
        sentences.push(sentence(&applications, "move it to `dependencies`"));
    }
    Ok((!sentences.is_empty()).then(|| sentences.join("; ")))
}

/// `a, b, c` for a short list, `a, b, c (+N others)` past three, so a detail line stays readable on
/// a wide workspace while still naming the importers it is about.
fn list_members(members: &[String]) -> String {
    const SHOWN: usize = 3;
    let shown = members
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    match members.len().saturating_sub(SHOWN) {
        0 => shown,
        rest => format!("{shown} (+{rest} others)"),
    }
}

/// A name whose importers resolved it to exactly one version before the resolve and to several
/// after it — a duplicate copy the run introduced.
struct ImporterSplit {
    name: String,
    before: String,
    /// Every post-resolve version with the importers on it, ascending.
    after: Vec<(String, Vec<String>)>,
}

impl ImporterSplit {
    /// Whether the split is exactly what the run's exclusions asked for: the importers the run
    /// manages all resolve the name to one version, and every other version is the pre-apply one,
    /// held only by excluded importers that were left in place (out of range for the target, or
    /// peer-bound).
    /// An excluded importer pnpm re-resolved onto the in-scope version shares that bucket and is no
    /// split; its move is reported separately ([`report_excluded_moves`]).
    /// Anything else — two in-scope versions, an excluded importer on a third version — is a split
    /// nobody asked for.
    fn is_deliberate(&self, excluded: &HashSet<String>) -> bool {
        let in_scope: BTreeSet<&str> = self
            .after
            .iter()
            .filter(|(_, members)| members.iter().any(|member| !excluded.contains(member)))
            .map(|(version, _)| version.as_str())
            .collect();
        in_scope.len() <= 1
            && self.after.iter().all(|(version, members)| {
                in_scope.contains(version.as_str())
                    || (*version == self.before
                        && members.iter().all(|member| excluded.contains(member)))
            })
    }

    fn describe(&self) -> String {
        let after = self
            .after
            .iter()
            .map(|(version, members)| format!("{version} in {}", list_members(members)))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{} resolved at {} across the workspace before the run and at several versions after it: {after}",
            self.name, self.before
        )
    }
}

/// The importer-level splits the resolve introduced (see [`ImporterSplit`]): judged over every
/// importer that declares the name, excluded ones included, since the lock is what the workspace
/// installs.
/// Names already at several versions before the run keep their existing treatment.
fn importer_splits(before: &MemberIndex, after: &MemberIndex) -> Vec<ImporterSplit> {
    let mut names: Vec<String> = after.declared_names().into_iter().collect();
    names.sort();
    let mut splits = Vec::new();
    for name in names {
        let was_versions = before.resolved_versions_of(&name);
        let [was] = was_versions.as_slice() else {
            continue;
        };
        let now = after.resolved_versions_of(&name);
        if now.len() <= 1 {
            continue;
        }
        splits.push(ImporterSplit {
            before: (*was).to_string(),
            after: now
                .iter()
                .map(|version| ((*version).to_string(), after.members_for(&name, version)))
                .collect(),
            name,
        });
    }
    splits
}

/// Accounts for every importer-level split the settled resolve introduced ([`importer_splits`]).
///
/// The resolve loop has already rolled back every pin that landed in only some of its importers, so
/// a name the workspace resolved at one version and now resolves at several is the resolver's own
/// doing.
/// A split whose only importers left behind are ones the run excludes is what the exclusion asked
/// for and is reported as a warning naming them; any other split would commit a duplicate copy no
/// row accounts for, so it fails the batch — the caller's candidate isolation then names the
/// candidate whose landing caused it.
/// Whether a deliberate split also gives a gated name a copy the graph did not have is the
/// graph-level guard's judgement, which sees the whole graph; this one returns the names whose
/// split it reported so that guard does not describe the same importer copies twice.
fn report_importer_splits(
    report: &mut ApplyReport,
    before: &MemberIndex,
    after: &MemberIndex,
    excluded: &HashSet<String>,
) -> Result<BTreeSet<String>> {
    let mut reported = BTreeSet::new();
    for split in importer_splits(before, after) {
        if !split.is_deliberate(excluded) {
            return Err(CoreError::UnacceptableResolve(format!(
                "the resolve split a workspace dependency: {}",
                split.describe()
            )));
        }
        report.warnings.push(
            Diagnostic::new(
                DiagnosticKind::DuplicateCopy,
                format!(
                    "{}; the importer(s) still at {} are excluded from this run and were left in place",
                    split.describe(),
                    split.before
                ),
            )
            .with_package(split.name.clone()),
        );
        reported.insert(split.name);
    }
    Ok(reported)
}

/// Reports every name the settled resolve left at more resolved versions across the whole package
/// graph than it had before — counted as distinct versions, whoever holds them, since a runtime
/// with instance-level state breaks on the second copy whether an importer declares it or a
/// dependent's requirement pulls it in.
/// The new copies are attributed ([`NewCopies`]): an importer's own by the importers holding it,
/// one no importer declares by the packages whose own requirement binds it, named from the settled
/// lock's edges so the reader need not grep the `snapshots:` section for the culprit.
/// Such a copy is the resolver's legitimate answer to a range, so it is committed, but a lock that
/// gained a copy must never pass silently — the run's own report names the versions, whatever the
/// newest-copy diff shows; a deliberate excluded-importer split the importer-level guard already
/// described is not described again unless a copy beyond the importers' own appeared.
/// A name `single_copy` gates is refused instead: the batch fails with the copies and their
/// holders or requirers named, and the caller's candidate isolation holds the candidate whose
/// landing added them.
/// A name whose count of versions did not grow is not the run's doing — a copy that moved is still
/// one copy — so it passes; a listed name's standing split is reported so the listing does not
/// read as an enforced invariant while it is not one.
fn report_graph_duplicates<L: NodeLock>(
    report: &mut ApplyReport,
    before_content: &str,
    after_content: &str,
    after_members: &MemberIndex,
    excluded: &HashSet<String>,
    split_reported: &BTreeSet<String>,
    single_copy: &SingleCopyPolicy,
) -> Result<()> {
    let before = resolved_version_lines::<L>(before_content)?;
    let after = resolved_version_lines::<L>(after_content)?;
    let mut names: Vec<&String> = after.keys().collect();
    names.sort();
    // The requirement edges are read once, and only when a duplicate needs its requirer named.
    let mut dependents = None;
    for name in names {
        let Some(now) = after.get(name).filter(|now| now.len() > 1) else {
            continue;
        };
        let was = before.get(name);
        let was_count = was.map_or(0, BTreeSet::len);
        if now.len() <= was_count.max(1) {
            if was_count > 1 && single_copy.names.contains(name) {
                report.warnings.push(
                    Diagnostic::new(
                        DiagnosticKind::DuplicateCopy,
                        format!(
                            "{name} is listed in `[tool.pnpm] single-copy` but was already resolved at several versions before the run ({}); the gate refuses only a copy a resolve adds, so converge it for the listing to hold",
                            was.map(|was| was.iter().cloned().collect::<Vec<_>>().join(", "))
                                .unwrap_or_default()
                        ),
                    )
                    .with_package(name.clone()),
                );
            }
            continue;
        }
        let dependents = dependents.get_or_insert_with(|| L::graph_dependents(after_content));
        let copies = NewCopies::of(name, was, now, after_members, excluded, dependents);
        let described = format!("{name} {}: {}", copies.history(), copies.attribution());
        if let Some(gate) = single_copy.gate_of(name) {
            return Err(CoreError::UnacceptableResolve(copies.refusal(
                name,
                gate,
                single_copy,
                &described,
            )));
        }
        if copies.undeclared.is_empty() && split_reported.contains(name) {
            continue;
        }
        report.warnings.push(
            Diagnostic::new(DiagnosticKind::DuplicateCopy, described).with_package(name.clone()),
        );
    }
    Ok(())
}

/// The copies a settled resolve gave a name beyond what the graph had, attributed for the report
/// (see [`report_graph_duplicates`]).
struct NewCopies<'a> {
    /// The distinct versions before the run, sorted.
    was: Vec<&'a str>,
    /// The distinct versions after the run, sorted.
    now: Vec<&'a str>,
    /// The versions new to the graph that an importer holds, with the importers holding each.
    held: Vec<(&'a str, Vec<String>)>,
    /// The versions no importer declares that the report explains — the new ones, and where the
    /// graph had at most one version before, the one the importers left behind — with the
    /// packages whose own requirement binds each.
    undeclared: Vec<(&'a str, Vec<String>)>,
    /// The versions held only by importers the run excludes and required by no other package,
    /// with those importers: an exclusion asked for them to stay, so a refusal names the way out.
    left_behind: Vec<(&'a str, Vec<String>)>,
    /// The versions held only by excluded importers that a package's own requirement also binds,
    /// with the importers and the requirers: lifting the exclusion alone would not converge them,
    /// so the refusal names the requirer instead of promising that it would.
    also_required: Vec<(&'a str, Vec<String>, Vec<String>)>,
    /// Whether lifting the exclusion on `left_behind`'s importers would leave the name at one
    /// copy: every other version after the run is the one new version the included importers
    /// moved onto. A stray a dependent retains, a version an excluded importer re-resolved onto,
    /// a standing split's other copies, or two included importers on two new versions would all
    /// survive, so the refusal must not promise it.
    converges_by_inclusion: bool,
}

impl<'a> NewCopies<'a> {
    fn of(
        name: &str,
        was: Option<&'a BTreeSet<String>>,
        now: &'a BTreeSet<String>,
        after_members: &MemberIndex,
        excluded: &HashSet<String>,
        dependents: &HashMap<(String, String), Vec<String>>,
    ) -> Self {
        let was_count = was.map_or(0, BTreeSet::len);
        let importer_held = after_members.resolved_versions_of(name);
        let mut copies = NewCopies {
            was: was
                .map(|was| was.iter().map(String::as_str).collect())
                .unwrap_or_default(),
            now: now.iter().map(String::as_str).collect(),
            held: Vec::new(),
            undeclared: Vec::new(),
            left_behind: Vec::new(),
            also_required: Vec::new(),
            converges_by_inclusion: true,
        };
        let mut included_new = 0;
        for version in now {
            let new = !was.is_some_and(|was| was.contains(version));
            let requirers = dependents
                .get(&(name.to_string(), version.clone()))
                .cloned()
                .unwrap_or_default();
            if importer_held.contains(&version.as_str()) {
                let holders = after_members.members_for(name, version);
                let only_excluded =
                    !holders.is_empty() && holders.iter().all(|member| excluded.contains(member));
                let left_behind = only_excluded && !new && requirers.is_empty();
                // The copy the included importers moved onto is the one everything would
                // converge on; any other version would survive lifting the exclusion.
                copies.converges_by_inclusion &= left_behind || (new && !only_excluded);
                included_new += usize::from(new && !only_excluded);
                if left_behind {
                    copies.left_behind.push((version.as_str(), holders.clone()));
                } else if only_excluded && !requirers.is_empty() {
                    copies
                        .also_required
                        .push((version.as_str(), holders.clone(), requirers));
                }
                if new {
                    copies.held.push((version.as_str(), holders));
                }
            } else {
                copies.converges_by_inclusion = false;
                if new || was_count <= 1 {
                    copies.undeclared.push((version.as_str(), requirers));
                }
            }
        }
        copies.converges_by_inclusion &= included_new == 1;
        copies
    }

    /// How the name's versions changed across the run, the way the report tells it.
    fn history(&self) -> String {
        match self.was.as_slice() {
            [] => format!(
                "was absent from the graph before the run and is at several versions after it ({})",
                self.now.join(", ")
            ),
            [single] => format!(
                "resolved at one version ({single}) across the graph before the run and at several after it ({})",
                self.now.join(", ")
            ),
            was => {
                let added: Vec<&str> = self
                    .now
                    .iter()
                    .copied()
                    .filter(|version| !was.contains(version))
                    .collect();
                format!(
                    "was already at several versions before the run ({}) and gained another after it ({})",
                    was.join(", "),
                    added.join(", ")
                )
            }
        }
    }

    /// Who holds or requires each copy the report explains.
    fn attribution(&self) -> String {
        let held = self
            .held
            .iter()
            .map(|(version, members)| format!("{version} in {}", list_members(members)))
            .collect::<Vec<_>>()
            .join(", ");
        let undeclared = self
            .undeclared
            .iter()
            .map(|(version, requirers)| {
                if requirers.is_empty() {
                    format!("{version} pulled in by another package's requirement")
                } else {
                    format!("required at {version} by {}", list_members(requirers))
                }
            })
            .collect::<Vec<_>>()
            .join("; ");
        let copies = match (held.is_empty(), undeclared.is_empty()) {
            (false, true) => format!("held by an importer: {held}"),
            (true, _) => format!("a copy no importer declares, {undeclared}"),
            (false, false) => {
                format!("held by an importer: {held}; a copy no importer declares, {undeclared}")
            }
        };
        let also_required = self
            .also_required
            .iter()
            .map(|(version, holders, requirers)| {
                format!(
                    "{version} in {} is also required by {}",
                    list_members(holders),
                    list_members(requirers)
                )
            })
            .collect::<Vec<_>>();
        if also_required.is_empty() {
            copies
        } else {
            format!("{copies}; {}", also_required.join("; "))
        }
    }

    /// The refusal a gated name gets: a copy left only in an excluded importer, where lifting the
    /// exclusion would converge the copies, names the two ways out — dropping every gate that
    /// applies (the listing, the flag, or both), or lifting the exclusion — since that importer is
    /// never moved by the run and the refusal would otherwise recur.
    fn refusal(
        &self,
        name: &str,
        gate: &str,
        single_copy: &SingleCopyPolicy,
        described: &str,
    ) -> String {
        if !self.left_behind.is_empty() && self.converges_by_inclusion {
            let left = self
                .left_behind
                .iter()
                .map(|(version, members)| format!("{version} in {}", list_members(members)))
                .collect::<Vec<_>>()
                .join(", ");
            let importers: Vec<String> = self
                .left_behind
                .iter()
                .flat_map(|(_, members)| members.iter().cloned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let drop_gate = match (single_copy.names.contains(name), single_copy.every_name) {
                (true, true) => {
                    format!(
                        "drop {name} from the listing and run without `--fail-on-new-duplicate`"
                    )
                }
                (true, false) => format!("drop {name} from the listing"),
                (false, _) => "run without `--fail-on-new-duplicate`".to_string(),
            };
            return format!(
                "the resolve left an excluded importer on a second copy of {name}, which {gate} keeps single-copy: {described}, with {left} left behind; {drop_gate}, or bring {} into the run (lift its exclusion) so the copies converge",
                list_members(&importers)
            );
        }
        let which = if self.was.len() > 1 {
            "another"
        } else {
            "a second"
        };
        // Without the promise, the copy an exclusion left in place is still named: the importer
        // guard's warning that would have named it is discarded with the refused settlement.
        let left = self
            .left_behind
            .iter()
            .map(|(version, members)| {
                format!(
                    "; {version} in {} left behind by its exclusion",
                    list_members(members)
                )
            })
            .collect::<Vec<_>>()
            .concat();
        format!(
            "the resolve added {which} copy of {name}, which {gate} keeps single-copy: {described}{left}"
        )
    }
}

/// A direct entry the settled resolve changed in an importer the run excludes.
struct ExcludedMove {
    importer: String,
    name: String,
    /// `1.0.0 → 2.0.0`, `declared ^1 → ^2, 1.0.0 → 2.0.0`, `added at 2.0.0`, or `removed at 1.0.0`.
    movement: String,
}

impl ExcludedMove {
    fn describe(&self) -> String {
        format!("{} in {} ({})", self.name, self.importer, self.movement)
    }
}

/// The direct entries the settled resolve changed in importers the run excludes, ascending by
/// importer and name, sorted into what the resolver does on its own and what it does not.
///
/// The filtered `pnpm update <name>@<target>` re-pins the named package only in the selected
/// importers.
/// The override repair ([`NpmTool::resolve_round`]) is different: it runs an unfiltered install
/// under temporary overrides keyed by each target's major line, and pnpm applies an override to
/// every declaration whose range intersects its key, an excluded importer's included.
/// An excluded importer can therefore move within its own range without cooldown ever naming it or
/// rewriting its manifest.
/// Refusing that move would let an excluded subtree veto every shared upgrade, the very thing
/// exclusions must not do, so it is `re_resolved`: committed and reported.
/// An exact manifest pin it moves is refused separately ([`ProtectedPins`]).
/// A changed declaration (`specifier:`), an entry appearing or disappearing, or a version its own
/// range provably excludes is `drifted`: pnpm never does that on its own, so it is a stale excluded
/// importer refreshed or an override that reached it, and it must not be committed as if the
/// exclusion had been honored.
/// The range judgment is proof-only, like [`MemberIndex::splits_for`]: a range cooldown cannot read
/// (a `||` union, a protocol) or a missing specifier proves nothing, so the move still counts as
/// re-resolved rather than as drift, [`RangeAdmission::Unjudged`].
/// `link:`/`workspace:`/`file:` entries are layout facts no resolve changes and are not compared;
/// one turning into or out of a registry version still shows as an added or removed entry.
#[derive(Default)]
struct ExcludedMoves {
    re_resolved: Vec<ReResolved>,
    drifted: Vec<ExcludedMove>,
}

/// An excluded importer's entry that moved under an unchanged declaration.
struct ReResolved {
    moved: ExcludedMove,
    admission: RangeAdmission,
}

/// Whether the unchanged declaration of a [`ReResolved`] entry provably admits its new version.
#[derive(Clone, Copy)]
enum RangeAdmission {
    /// The declared range admits the new version.
    Proven,
    /// The declaration is missing or a range cooldown cannot judge, so its warning claims no
    /// range membership.
    Unjudged,
}

fn excluded_importer_moves(
    before: &MemberIndex,
    after: &MemberIndex,
    excluded: &HashSet<String>,
) -> ExcludedMoves {
    let mut importers: Vec<&String> = excluded.iter().collect();
    importers.sort();
    let mut moves = ExcludedMoves::default();
    for importer in importers {
        let was = before.entries_of(importer);
        let now = after.entries_of(importer);
        let names: BTreeSet<&str> = was.keys().chain(now.keys()).copied().collect();
        for name in names {
            let record = |movement: String| ExcludedMove {
                importer: importer.clone(),
                name: name.to_string(),
                movement,
            };
            match (was.get(name), now.get(name)) {
                (Some(from), Some(to)) if from == to => {}
                (Some(from), Some(to)) if from.specifier == to.specifier => {
                    let range_match = to
                        .specifier
                        .as_deref()
                        .map(|specifier| crate::version::range_match(specifier, &to.version));
                    let entry = record(format!("{} → {}", from.version, to.version));
                    let admission = match range_match {
                        Some(crate::version::RangeMatch::Excludes) => {
                            moves.drifted.push(entry);
                            continue;
                        }
                        Some(crate::version::RangeMatch::Matches) => RangeAdmission::Proven,
                        Some(crate::version::RangeMatch::Unknown) | None => {
                            RangeAdmission::Unjudged
                        }
                    };
                    moves.re_resolved.push(ReResolved {
                        moved: entry,
                        admission,
                    });
                }
                (Some(from), Some(to)) => moves.drifted.push(record(format!(
                    "declared {} → {}, {} → {}",
                    from.specifier.as_deref().unwrap_or("no specifier"),
                    to.specifier.as_deref().unwrap_or("no specifier"),
                    from.version,
                    to.version
                ))),
                (None, Some(to)) => moves
                    .drifted
                    .push(record(format!("added at {}", to.version))),
                (Some(from), None) => moves
                    .drifted
                    .push(record(format!("removed at {}", from.version))),
                (None, None) => {}
            }
        }
    }
    moves
}

/// Accounts for every excluded-importer entry the settled resolve changed
/// ([`excluded_importer_moves`]): a drifted entry refuses the batch — cooldown never re-resolves an
/// importer it was told to ignore, and the non-local rejection lets candidate isolation hold the
/// candidate whose landing did it — while re-resolved copies are committed under one warning each,
/// naming the importer and carrying the package, so the excluded subtree can neither veto the
/// upgrade nor move silently.
/// The warning says the move stayed within the declared range only when the range provably admits
/// the new version ([`RangeAdmission`]).
fn report_excluded_moves(
    report: &mut ApplyReport,
    before: &MemberIndex,
    after: &MemberIndex,
    excluded: &HashSet<String>,
) -> Result<()> {
    let moves = excluded_importer_moves(before, after, excluded);
    if !moves.drifted.is_empty() {
        return Err(CoreError::UnacceptableResolve(format!(
            "the resolve changed dependencies of importers the run excludes beyond re-resolving them within their own ranges: {}; cooldown never re-resolves an importer it was told to ignore",
            moves
                .drifted
                .iter()
                .map(ExcludedMove::describe)
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    for ReResolved { moved, admission } in &moves.re_resolved {
        let described = moved.describe();
        let message = match admission {
            RangeAdmission::Proven => format!(
                "the resolve moved {described} within the range that excluded importer declares; its manifest was not touched"
            ),
            RangeAdmission::Unjudged => format!(
                "the resolve moved {described} under an unchanged declaration cooldown cannot judge against the new version; the excluded manifest was not touched"
            ),
        };
        report.warnings.push(
            Diagnostic::new(DiagnosticKind::ExcludedMoved, message)
                .with_package(moved.name.clone()),
        );
    }
    Ok(())
}

/// The exact manifest pins a settled lock must leave in place, the rewrites the user authorized
/// for the accepted round, and the manifest edits each judged lock was resolved under.
#[derive(Clone, Copy)]
struct PinGuard<'a> {
    protected: &'a ProtectedPins,
    authorized: &'a AuthorizedPins,
    edits: EditStates<'a>,
}

/// The whole-lock guards on the settled resolve, before any candidate is reported applied: no
/// protected exact manifest pin newly violated ([`ProtectedPins`]), excluded importers accounted
/// for ([`report_excluded_moves`]), no in-scope importer split ([`report_importer_splits`]), and
/// every graph-level duplicate the resolve introduced named ([`report_graph_duplicates`]).
/// The pin guard runs first and also without a pre-apply lock, since a lock the run created can
/// still resolve a pinned dependency off its pin.
/// The others need the pre-apply lock as their baseline; without one there is nothing an importer
/// could have moved or split away from, so a lock the run created is otherwise taken as it is.
fn guard_settled_lock<L: NodeLock>(
    report: &mut ApplyReport,
    lock: (Option<&str>, &str),
    members: (Option<&MemberIndex>, &MemberIndex),
    excluded: &HashSet<String>,
    single_copy: &SingleCopyPolicy,
    pins: PinGuard<'_>,
) -> Result<()> {
    let (before_lock, after_lock) = lock;
    let (before_members, after_members) = members;
    pins.protected.refuse_new_violations::<L>(
        before_lock,
        after_lock,
        pins.authorized,
        pins.edits,
    )?;
    let (Some(before_content), Some(before_members)) = (before_lock, before_members) else {
        return Ok(());
    };
    report_excluded_moves(report, before_members, after_members, excluded)?;
    let split_reported = report_importer_splits(report, before_members, after_members, excluded)?;
    report_graph_duplicates::<L>(
        report,
        before_content,
        after_lock,
        after_members,
        excluded,
        &split_reported,
        single_copy,
    )
}

/// One sequential candidate whose target landed, with the journal that rolls it back.
struct LandedCandidate<'a> {
    change: &'a Change,
    journal: &'a ProjectMutationJournal,
    /// The lock the landing settled.
    settled: &'a str,
    /// That lock, read through the manifests it was resolved under.
    lock: &'a LandedLock,
}

/// Accepts a sequential candidate whose target landed, unless its lock newly violates a protected
/// exact pin, moves an earlier accepted candidate off its target, or breaks a peer contract, and
/// returns whether it was accepted.
///
/// The pins are judged against the candidate's own baseline, the state the earlier accepted
/// landings left, so neither an older violation nor an earlier candidate's authorized rewrite is
/// charged to it, yet it cannot undo either.
/// Each lock is read through the manifest edits it was resolved under ([`PinGuard::edits`]).
/// A pin violation restores the candidate, while the disk holds what `state` expects, and reports
/// a resolver conflict naming the pin.
/// A landing that moved an earlier candidate is restored too, since that candidate's row would
/// otherwise read unreached while its manifest edit stays; the peer contracts are then verified by
/// [`settle_landed_candidate`].
fn settle_sequential_landing<L: NodeLock>(
    project: &Project,
    landed: &LandedCandidate<'_>,
    pins: PinGuard<'_>,
    workspace: &[WorkspacePeer],
    peer_baseline: &mut Option<PeerViolations>,
    report: &mut ApplyReport,
    state: &mut ProjectMutationState,
) -> Result<bool> {
    let &LandedCandidate {
        change,
        journal,
        settled,
        lock,
    } = landed;
    let violations = pins.protected.violations_between::<L>(
        journaled_lock::<L>(journal),
        settled,
        pins.authorized,
        pins.edits,
    );
    if !violations.is_empty() {
        state.restore_journal(journal)?;
        report.skipped.push(Skipped {
            change: change.clone(),
            reason: SkipReason::ResolverConflict,
            offending: Some(change.package.clone()),
            detail: Some(crate::pins::refusal(&violations)),
        });
        return Ok(false);
    }
    // The candidates accepted so far are exactly the rows applied so far.
    if let Some(earlier) = report.applied.iter().find(|earlier| !lock.reached(earlier)) {
        let detail = format!(
            "the resolve moved {} off {}, which its own change had landed; rolled back",
            earlier.package.name, earlier.to
        );
        let offending = Some(earlier.package.clone());
        state.restore_journal(journal)?;
        report.skipped.push(Skipped {
            change: change.clone(),
            reason: SkipReason::ResolverConflict,
            offending,
            detail: Some(detail),
        });
        return Ok(false);
    }
    settle_landed_candidate::<L>(
        project,
        change,
        journal,
        state,
        workspace,
        peer_baseline,
        report,
    )
}

/// The importer paths `plan` excludes.
fn excluded_paths(plan: &Plan) -> HashSet<String> {
    plan.excluded_members
        .iter()
        .map(|member| member.path.clone())
        .collect()
}

impl<L: NodeLock> NpmTool<L> {
    /// Applies `mutation` as [`ToolWrite::apply`] does, with `runner` running each per-package
    /// landing transaction.
    ///
    /// `state` is the state cooldown expects the mutation's write set to hold, which starts from
    /// the prepared journal's preimage.
    /// It advances only through cooldown's own checked writes and restores, and what a native
    /// command wrote to the files it may write.
    /// Whether or not the apply succeeds, it holds what cooldown expects the apply left, which
    /// the caller restores from.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::LockConflict`] when the mutation belongs to another tool family or a
    /// file changed in a way no step of the apply explains, and any error the peer gate, a
    /// landing, or a guard on the settled lock raises.
    pub(crate) async fn apply_with_runner(
        &self,
        mutation: &PreparedMutation,
        runner: &dyn CandidateRunner,
        state: &mut ProjectMutationState,
    ) -> Result<ApplyReport> {
        let (project, plan, journal) = mutation.parts_for(self)?;
        // The peer-feasibility gate runs against the journaled pre-apply lock, before any resolver
        // work: a cross-major target a still-present dependent's peer range excludes is held up
        // front — pnpm's resolver only *warns* on the mismatch, and npm (which rejects it by
        // default) commits it under relaxed enforcement.
        // The gated changes never reach the resolve (no manifest widen, no pin).
        // Workspace member manifests are read from disk here — still pre-apply state — because the
        // lock is not authoritative for a local package's peer contracts.
        let lock = journaled_lock::<L>(journal);
        // A transitive candidate the advance pass holds never reaches the joint resolve, so it is
        // split off first: the peer gate then neither holds it for a contract its copy never moves
        // against, nor lets it exempt or blame anything, and the landing report cannot credit it
        // with another copy's move.
        let TransitivePartition {
            attempted,
            held: transitive_held,
        } = if L::supports_whole_graph_resolve() {
            transitive_partition::<L>(plan, lock)?
        } else {
            TransitivePartition {
                attempted: plan.clone(),
                held: Vec::new(),
            }
        };
        let evidence = PeerEvidence::gather::<L>(Some(&project.root), lock, &attempted);
        let PeerPartition {
            retained: plan,
            skipped: peer_held,
        } = partition_peer_held::<L>(&attempted, &evidence);
        // A manager with a native joint resolve (pnpm) re-resolves the whole importer graph
        // jointly (peer verification may reject candidates and re-resolve) and reports the full
        // before/after lock diff, so a candidate can never silently move another package and
        // mutually-exclusive peers settle at a single fixed point.
        // The others (npm/yarn/bun) lack a joint pin-set resolve, so they keep the per-package relock
        // path.
        // A recovery subset shares its operation's baseline, so every trial judges the same pins.
        let protected_pins = ProtectedPins::from_baseline::<L>(mutation.baseline())?;
        let mut report = if L::supports_whole_graph_resolve() {
            self.apply_whole_graph(
                project,
                &plan,
                journal,
                &evidence,
                &protected_pins,
                Unresolved {
                    held: transitive_held,
                    withheld: mutation.withheld(),
                },
                state,
            )
            .await?
        } else {
            self.apply_per_package(
                project,
                &plan,
                journal,
                (&evidence.workspace, &protected_pins),
                runner,
                state,
            )
            .await?
        };
        report.skipped.extend(peer_held);
        hold_wins(&mut report);
        Ok(report)
    }

    /// For each change, moves the lock with a lock-only update or an exact pin around cooldown's
    /// authorized manifest edits, then reports collateral lock movements.
    ///
    /// npm's `--before` constrains the complete resolved tree, so even a per-package command can move
    /// transitives.
    /// Diffing the journaled lock against the final lock keeps those movements visible.
    ///
    /// A landing that newly violates a protected exact manifest pin ([`ProtectedPins`]) is restored
    /// and reported as a resolver conflict naming the pin.
    /// Each candidate is judged against the state the earlier accepted landings left, so only the
    /// candidate that moved the pin is rolled back.
    ///
    /// `runner` runs each landing transaction, and may hold a candidate before its landing runs.
    /// Each candidate starts from `state`, the state the earlier accepted landings left, and
    /// `state` takes what the candidate's own steps leave.
    async fn apply_per_package(
        &self,
        project: &Project,
        plan: &Plan,
        baseline_journal: &ProjectMutationJournal,
        peers: (&[WorkspacePeer], &ProtectedPins),
        runner: &dyn CandidateRunner,
        state: &mut ProjectMutationState,
    ) -> Result<ApplyReport> {
        let (peer_workspace, protected_pins) = peers;
        // A project without a journaled lock diffs from an empty baseline; a present but
        // unparsable one is a real error, never an empty graph.
        let before = versions_in::<L>(journaled_lock::<L>(baseline_journal))?;
        let workspace = protected_pins.workspace();
        let landing_baseline =
            LandingBaseline::of::<L>(journaled_lock::<L>(baseline_journal), workspace);
        let mut report = ApplyReport::default();
        let mut violation_baseline: Option<PeerViolations> = None;
        // The pin rewrites of every accepted candidate, which later candidates are judged against
        // instead of the baseline pins they replaced.
        let mut accepted_pins = AuthorizedPins::default();
        // Every manifest edit of the accepted candidates, the selectors each later candidate's
        // starting lock was resolved under; a rolled-back candidate's edits never join them.
        let mut accepted_edits = ManifestEdits::default();
        for change in &plan.changes {
            // A failed later candidate must not leak its widened manifest when an earlier sibling
            // succeeded and makes the outer batch committable.
            // The candidate's journal holds the state after those earlier successes, so this
            // candidate can be restored independently, and it must hold exactly what `state`
            // expects, or a restore of it would write back a change made since.
            let candidate_plan = Plan {
                changes: vec![change.clone()],
                ..plan.clone()
            };
            let candidate_journal = journal::<L>(project, &candidate_plan)?;
            state.ensure_continued_by(&candidate_journal)?;
            let (landing, candidate_pins, candidate_edits) =
                match decide_candidate::<L>(project, plan, change, &landing_baseline, state)? {
                    CandidateDecision::Land {
                        landing,
                        authorized,
                        edits,
                    } => (landing, authorized, edits),
                    CandidateDecision::Skip(skipped) => {
                        report.skipped.push(skipped);
                        continue;
                    }
                };
            if let Some(held) =
                runner_hold::<L>(runner, project, plan, change, &candidate_journal, state)?
            {
                report.skipped.push(held);
                continue;
            }
            // The landing starts from the state cooldown's widen left.
            let result = runner.land(project, change, &landing, state).await?;
            let settled_edits = accepted_edits.union(&candidate_edits);
            let landed_workspace = workspace.map(|workspace| settled_edits.apply_to(workspace));
            match result {
                Ok(()) => {
                    // The settled lock is read once, and every landing judged against it.
                    let settled = read_lock::<L>(project)?;
                    let lock = LandedLock::of::<L>(&settled, landed_workspace.as_ref())?;
                    if !lock.reached(change) {
                        // The install ran without landing the target, and no cap is shown to
                        // hold it.
                        let unreached =
                            unreached_row::<L>(project, change, landed_workspace.as_ref())?;
                        state.restore_journal(&candidate_journal)?;
                        report.skipped.push(unreached);
                        continue;
                    }
                    let authorized = accepted_pins.union(&candidate_pins);
                    let landed = LandedCandidate {
                        change,
                        journal: &candidate_journal,
                        settled: &settled,
                        lock: &lock,
                    };
                    let pins = PinGuard {
                        protected: protected_pins,
                        authorized: &authorized,
                        edits: EditStates {
                            baseline: &accepted_edits,
                            settled: &settled_edits,
                        },
                    };
                    if settle_sequential_landing::<L>(
                        project,
                        &landed,
                        pins,
                        peer_workspace,
                        &mut violation_baseline,
                        &mut report,
                        state,
                    )? {
                        accepted_pins = authorized;
                        accepted_edits = settled_edits;
                    }
                }
                Err(error) if error.is_local_environment_failure() => {
                    state.restore_journal(&candidate_journal)?;
                    return Err(error);
                }
                Err(error) => {
                    state.restore_journal(&candidate_journal)?;
                    report
                        .skipped
                        .push(failed_landing_row(runner, change, error)?);
                }
            }
        }
        // The accepted candidates' manifest edits name the selectors their rows own.
        let settled = workspace.map(|workspace| accepted_edits.apply_to(workspace));
        let started = journaled_lock::<L>(baseline_journal);
        let collateral =
            settled_collateral::<L>(project, settled.as_ref(), started, &before, &report.applied)?;
        report.applied.extend(collateral);
        Ok(report)
    }

    /// Re-resolve the **whole** importer graph jointly (pnpm), pinning every planned candidate to
    /// its EXACT per-package target, then report the full before/after lock diff — the proven
    /// cargo/go pattern ported to pnpm.
    /// Peer verification can reject candidates and re-resolve, so one apply may run several native
    /// resolves (see [`Self::resolve_and_verify_peers`]).
    ///
    /// One importer-filtered `pnpm update <pkg>@<target> … --lockfile-only --no-save` jointly
    /// re-resolves the affected graph, settling mutually-exclusive peer conflicts at a single fixed
    /// point instead of ping-ponging between per-package updates.
    /// Each `<pkg>@<target>` is the candidate's own `change.to`, computed by cooldown-core under that
    /// package's window, so a package with a *stricter* per-package window lands at its older target
    /// rather than
    /// overshooting onto the global-window-newest — the gap a bare `--latest` left, since pnpm's
    /// `minimumReleaseAge` is a single global knob with no per-package publish-date cutoff.
    /// This mirrors cargo's `update --precise <to>` and go's `get module@<to>`: the per-package target
    /// already
    /// encodes the per-package window, so pinning it enforces that window exactly.
    ///
    /// `minimumReleaseAge` is passed as the *transitive* floor.
    /// A persisted native policy can reject an older lock before applying the exact pins that would
    /// repair it.
    /// For that migration state,
    /// pnpm is rerun with temporary exact overrides for the planned targets and `--trust-lockfile`;
    /// this skips only the rejected starting-lock preflight while the age floor still governs the
    /// replacement graph.
    /// The original native config is restored before pnpm settles the lock again.
    ///
    /// The report is the diff of the journal's pre-apply lock against the result, so every planned
    /// candidate is reported reached or held (naming the conflicting peer where attributable) and
    /// every collateral move of an unplanned package surfaces as its own row.
    /// The diff is read per copy and incoming edge ([`CopyLedger`]), so a change without declaring
    /// members lands only when its own copy moved to the target, and a move of a copy that is not
    /// the name's newest surfaces too.
    /// `unresolved` are the candidates judged against the settled lock without being resolved:
    /// the ones the advance pass held, and the ones the caller withheld.
    /// A resolver failure after the repair retry marks the conflicting candidates held.
    /// The accepted result is
    /// post-verified against the pre-apply peer contracts *between workspace-declared packages in
    /// a context that demonstrably binds them* — the lock's own records plus every workspace
    /// member manifest's ([`proven_peer_violations`]): pnpm only warns on a peer mismatch, so a
    /// candidate whose landing provably breaks such a contract (its pair held outside the plan) is
    /// rejected `peer_held` and the remainder re-resolved rather than committing the break.
    /// Every resolve starts from `state`, which takes what the resolve's own steps leave.
    #[expect(
        clippy::too_many_arguments,
        reason = "each input is a distinct fact the settled lock is judged against, and `state` is \
                  the one value the resolve carries; a bundle of them would name no concept"
    )]
    async fn apply_whole_graph(
        &self,
        project: &Project,
        plan: &Plan,
        journal: &ProjectMutationJournal,
        evidence: &PeerEvidence,
        protected_pins: &ProtectedPins,
        mut unresolved: Unresolved<'_>,
        state: &mut ProjectMutationState,
    ) -> Result<ApplyReport> {
        let mut report = ApplyReport::default();
        if plan.changes.is_empty() {
            // Nothing resolves, so the lock stays as it was and every hold stands.
            report.skipped.extend(unresolved.held);
            return Ok(report);
        }
        let workspace = &evidence.workspace;
        let multi_version = &evidence.multi_version;

        // The pre-apply lock is captured in the journal.
        // Everything derived from the starting graph reads this one copy, so it all sees exactly
        // the lock the resolve starts from without another disk read.
        let before_content = journaled_lock::<L>(journal);
        // A `catalog:`-managed candidate can never land through the joint update: its version pin
        // lives in pnpm-workspace.yaml's catalog definition, which cooldown does not edit — the
        // manifest widen refuses protocol specifiers, and `pnpm update <name>@<target> --no-save`
        // re-resolves the importer back to the catalog pin. Left in the plan it would be reported
        // as a resolver conflict on every future run, so it is held up front with a truthful
        // not-eligible row instead. Transitive same-name candidates stay: the advance verdicts
        // below own them.
        // Judged with the run's excluded importers left out: their plain-range declarations are not
        // the run's to land, so they must not talk an included catalog-only candidate out of the
        // hold.
        let excluded = excluded_paths(plan);
        let (plan, catalog_holds) = catalog_partition::<L>(plan, before_content, &excluded);
        report.skipped.extend(catalog_holds);
        if plan.changes.is_empty() {
            // Nothing left to resolve; the catalog holds and the advance holds are the whole
            // report.
            report.skipped.extend(unresolved.held);
            return Ok(report);
        }
        let plan = &plan;
        let advance = transitive_advance_verdicts::<L>(plan, before_content, &excluded)?;

        // pnpm's `minimumReleaseAge` is a *rolling* age, so the cutoff is realized against the
        // current instant.
        // An absolute `--freeze` cutoff becomes `now - freeze` minutes — equivalent to the
        // freeze date as long as the same `now` governs both the seed and this resolve (it does:
        // wall-clock advances only seconds between them, far below the day-scale window under test).
        // It is passed only as the *transitive* floor here; each planned candidate is pinned to its
        // exact per-package target, so its own window is enforced by the pin rather than this cap.
        let window_minutes =
            window_minutes_from_cutoff(project.exclude_newer.as_deref(), jiff::Timestamp::now());

        let mut rejections: Vec<Skipped> = Vec::new();
        let SettledResolve {
            content: after_content,
            authorized,
        } = self
            .resolve_and_verify(
                project,
                &JointResolve {
                    plan,
                    journal,
                    multi_version,
                    advance: &advance,
                    window_minutes,
                    workspace,
                    protected_pins,
                },
                &mut rejections,
                state,
            )
            .await?;
        // Post-resolve content pnpm just wrote: a strict-parse failure fails the batch — an empty
        // default would report every candidate held and every collateral move invisible.
        L::parse(&after_content)?;
        // Per-importer resolved versions, so a candidate's landing is judged at *its* member rather
        // than the name's newest copy — the multi-version float leaves a lower line short of a
        // cross-line target the higher line already satisfies.
        let after_members = L::member_sources(&after_content);
        let before_members = before_content.map(L::member_sources);
        guard_settled_lock::<L>(
            &mut report,
            (before_content, &after_content),
            (before_members.as_ref(), &after_members),
            &excluded,
            &plan.single_copy,
            PinGuard {
                protected: protected_pins,
                authorized: &authorized,
                edits: EditStates::NONE,
            },
        )?;
        let before_members = before_members.unwrap_or_default();
        let members = MemberLocks {
            before: &before_members,
            after: &after_members,
        };
        // The hold detail names the declarations that still disagree with the target — only the
        // in-scope ones, since an excluded importer's line never counted.
        let after_in_scope = L::member_sources_excluding(&after_content, &excluded);

        // A rejected candidate (peer-held, or rolled back after a partial landing) already carries
        // its structured skip row; the diff loop below must not add a second (resolver-conflict)
        // verdict for it.
        // Matched on the whole change, not on `(name, target)`: two lines of one name can share a
        // target (a split converging under `--rewrite`), and rejecting one must not hide the row of
        // the sibling that landed.
        let rejected = |change: &Change| rejections.iter().any(|skip| skip.change == *change);
        let ledger = L::copy_ledger(before_content, &after_content)?;
        for change in &plan.changes {
            let name = change.package.name.as_str();
            if rejected(change) {
                continue;
            }
            match settled_verdict::<L>(change, &advance, &ledger, &members) {
                Settled::Applied => report.applied.push(change.clone()),
                Settled::Held(row) => report.skipped.push(*row),
                // Judged with the holds `apply_with_runner` split off before the resolve.
                Settled::AdvanceHeld(row) => unresolved.held.push(*row),
                Settled::Unmoved => {}
                Settled::Short(_) if multi_version.contains(name) => {
                    report.skipped.push(multi_version_hold(
                        change,
                        &after_in_scope,
                        plan,
                        &evidence.split_holds,
                    ));
                }
                Settled::Short(shortfall) => {
                    report.skipped.push(graph_ceiling_hold::<L>(
                        change,
                        &after_content,
                        &shortfall,
                    )?);
                }
            }
        }

        report.skipped.extend(rejections);

        settle_copies::<L>(
            &mut report,
            &ledger,
            unresolved,
            before_content,
            &after_content,
        )?;
        Ok(report)
    }

    /// Runs the joint resolve to a verified fixed point and returns the accepted lock content.
    ///
    /// Two things the resolver commits on its own are verified after every round.
    /// pnpm only *warns* on a peer mismatch, so the resolve can commit a graph that provably breaks
    /// a recorded contract between two importer-declared packages when one side of a pair is
    /// missing from the plan (a host held by a ceiling while its dependent moves —
    /// `react-dom@19(react@18)` requiring `react@^19`).
    /// And an exact pin is a request for every declaring importer, yet pnpm can land it in some and
    /// leave a peer-bound one behind (or, on the workspace-wide override path, reach an importer
    /// the plan excludes) — a partial landing that would split a single-copy name, or move an
    /// excluded copy, with nothing in the report saying so.
    ///
    /// Each round runs the resolve, then diffs the proven violations against the pre-apply baseline
    /// (gathered once — see [`PeerBaseline`]) and rejects every candidate a violation uniquely
    /// proves culpable ([`plan_peer_rejections`]) with structured `peer_held` blame, and rejects
    /// every pin that missed its exact target anywhere ([`missed_landings`]) with a resolver-conflict row naming
    /// the importers that did and did not take it; the journal is restored and the remainder
    /// re-resolved, so unrelated moves survive without the caller's bisect and extra rounds
    /// correspond only to real cascades.
    /// An unattributable violation propagates as a non-local rejection for candidate isolation.
    /// The rounds are bounded by the plan length (each continuing round removes at least one
    /// candidate); when every candidate is rejected, the restored pre-apply lock is the result.
    ///
    /// Each round's resolve, repair included, is [`Self::resolve_round`], which advances `state`.
    async fn resolve_and_verify(
        &self,
        project: &Project,
        inputs: &JointResolve<'_>,
        rejections: &mut Vec<Skipped>,
        state: &mut ProjectMutationState,
    ) -> Result<SettledResolve> {
        let &JointResolve {
            plan,
            journal,
            multi_version,
            workspace,
            ..
        } = inputs;
        let before_content = journaled_lock::<L>(journal);
        let baseline = PeerBaseline::gather::<L>(before_content, workspace);
        let mut active = plan.clone();
        loop {
            let SettledResolve {
                content: after_content,
                authorized,
            } = self.resolve_round(project, inputs, &active, state).await?;
            let current = proven_peer_violations::<L>(&after_content, workspace);
            let peer = plan_peer_rejections(&baseline, &current, &active, multi_version)?;
            let missed =
                missed_landings(&active, multi_version, &L::member_sources(&after_content));
            if peer.is_empty() && missed.is_empty() {
                return Ok(SettledResolve {
                    content: after_content,
                    authorized,
                });
            }
            // One verdict per candidate; a peer contract's blame is the more specific one when a
            // candidate earned both.
            let mut verdicts: BTreeMap<usize, Rejection> = missed
                .into_iter()
                .map(|landing| (landing.index, Rejection::Missed(landing)))
                .collect();
            verdicts.extend(
                peer.into_iter()
                    .map(|rejection| (rejection.index, Rejection::Peer(rejection))),
            );
            // Highest index first, so each removal leaves the remaining indices valid.
            for (index, verdict) in verdicts.into_iter().rev() {
                let change = active.changes.remove(index);
                rejections.push(match verdict {
                    Rejection::Peer(rejection) => {
                        peer_held_skip::<L>(&change, &rejection.violation, rejection.offending)
                    }
                    Rejection::Missed(landing) => {
                        missed_landing_skip::<L>(&project.root, &change, &landing, &after_content)?
                    }
                });
            }
            state.restore_journal(journal)?;
            if active.changes.is_empty() {
                // Every candidate was rejected; the restored journal is the result.
                return Ok(SettledResolve {
                    content: before_content.unwrap_or_default().to_string(),
                    authorized: AuthorizedPins::default(),
                });
            }
        }
    }

    /// Runs one round's joint resolve from `state` and returns the lock it settled on, leaving in
    /// `state` what the resolve wrote, which a rejection restores from.
    ///
    /// A starting lock pnpm's native age gate refuses, or a targeted update that floats an entry out
    /// of its declared range, is retried through the override repair from the restored journal.
    /// The repair's install is unfiltered, so its overrides can also reach an excluded importer
    /// whose declared range intersects their key: a move that survives the settlement under an
    /// unchanged declaration is an accepted side effect the settled-lock guard reports
    /// ([`report_excluded_moves`]).
    /// A repair that still leaves a fresh inconsistency fails as a stale lock, unless it moved a
    /// protected exact pin ([`ProtectedPins`]): that refusal names a resolver verdict the caller's
    /// candidate isolation can act on, which a stale lock is not.
    async fn resolve_round(
        &self,
        project: &Project,
        inputs: &JointResolve<'_>,
        active: &Plan,
        state: &mut ProjectMutationState,
    ) -> Result<SettledResolve> {
        let &JointResolve {
            journal,
            multi_version,
            advance,
            window_minutes,
            protected_pins,
            ..
        } = inputs;
        let before_content = journaled_lock::<L>(journal);
        let resolve_result = self
            .whole_graph_resolve(
                project,
                active,
                multi_version,
                advance,
                window_minutes,
                state,
            )
            .await;
        // A failed round's records are moot: its edits are restored and nothing is judged.
        let mut authorized = match resolve_result {
            Ok(authorized) => authorized,
            Err(error) if error.is_local_environment_failure() => {
                state.restore_journal(journal)?;
                return Err(error);
            }
            Err(error)
                if minimum_age_lock_rejected(&error)
                    && window_minutes.is_some_and(|minutes| minutes > 0)
                    && L::NATIVE_MIN_AGE_FILE.is_some() =>
            {
                // A persisted minimumReleaseAge validates the starting lock before pnpm applies
                // the exact pins.
                // Restore any partial resolver work, then rebuild
                // through temporary exact overrides while retaining the age floor.
                state.restore_journal(journal)?;
                self.repair_policy_rejected_graph(
                    project,
                    active,
                    multi_version,
                    advance,
                    window_minutes,
                    state,
                )
                .await?
            }
            // The joint resolve is unsatisfiable as a whole.
            // Restore its partial work, then let `apply_resilient` isolate the offending
            // candidate (an unfetchable version or one side of a conflict) instead of holding
            // the complete batch.
            Err(error) => {
                state.restore_journal(journal)?;
                return Err(error);
            }
        };

        let mut after_content = read_lock::<L>(project)?;
        if new_lock_inconsistency::<L>(before_content, &after_content).is_some() {
            // pnpm's targeted `update` can float an *unrelated* importer entry out of its
            // declared range: peer unification across linked workspace members pulls a sibling
            // importer's version line into this one (observed on luup5 as `vite: ^6` landing
            // at 7.3.5 while updating `@playwright/test`). The override-based repair engine
            // resolves through a plain install, which provably respects declared ranges, so
            // the same pins are retried through it; only a repair that still leaves a fresh
            // inconsistency is a real stale-lock failure.
            state.restore_journal(journal)?;
            authorized = self
                .repair_policy_rejected_graph(
                    project,
                    active,
                    multi_version,
                    advance,
                    window_minutes,
                    state,
                )
                .await?;
            after_content = read_lock::<L>(project)?;
            if let Some(detail) = new_lock_inconsistency::<L>(before_content, &after_content) {
                protected_pins.refuse_new_violations::<L>(
                    before_content,
                    &after_content,
                    &authorized,
                    EditStates::NONE,
                )?;
                return Err(CoreError::StaleLock(detail));
            }
        }
        Ok(SettledResolve {
            content: after_content,
            authorized,
        })
    }

    /// Build the per-candidate pins, widen the manifests the exact pins need, then run one joint
    /// resolve filtered to the declaring importers.
    ///
    /// A candidate held at a single version across the workspace is **exact-pinned** to its
    /// per-package target (`name@target`): the resolve lands it at exactly that version, honoring a
    /// stricter-than-global per-package window with no overshoot.
    /// A candidate a member declares at a
    /// version *other* members also hold at a different version (a v4/v5 split, which pnpm keeps like
    /// cargo) is skipped instead: exact-pinning one target would collapse every other copy onto it, and
    /// pnpm's bare `update <name>` can write an out-of-range lock entry while `--no-save` leaves the
    /// manifest unchanged.
    /// The pre-apply lock identifies those multi-version names; a missing or unparsable lock means
    /// nothing is multi-version yet, so every pin is exact.
    ///
    /// Widen is for the exact pins only, and only when their target is out of the declared range
    /// (`Auto`) or always (`Always`).
    /// It is mandatory there: `pnpm update <pkg>@<target> --no-save`
    /// re-pins the lock to an out-of-range target but leaves the manifest as written, so the next
    /// resolve (which re-resolves any package it is not pinning, against its manifest range) snaps the
    /// candidate back into range and breaks the fixed point.
    /// A multi-version candidate is never widened because widening would let it cross its own range
    /// boundary, the very line we are preserving.
    ///
    /// Each declaring member becomes a pnpm portable location filter.
    /// This reaches root and member importers without relying on package names or running the update
    /// in unrelated workspace
    /// packages, where an unmatched package selector can otherwise move unrelated direct
    /// dependencies.
    /// Transitive candidates take a second leg: `pnpm update` selectors match direct dependencies
    /// only (`--depth` notwithstanding), so a package no importer declares is advanced through the
    /// temporary qualified-override engine instead — see
    /// [`Self::resolve_with_temporary_overrides`].
    ///
    /// Every write starts from `state` and advances it: the widen through checked writes, and the
    /// resolves by what they write to the lock, the only file their `--no-save` runs may write.
    ///
    /// Returns the exact pins the widen rewrote with the user's authority.
    async fn whole_graph_resolve(
        &self,
        project: &Project,
        plan: &Plan,
        multi_version: &HashSet<String>,
        advance: &HashMap<AdvanceKey, TransitiveAdvance>,
        window_minutes: Option<i64>,
        state: &mut ProjectMutationState,
    ) -> Result<AuthorizedPins> {
        let inputs = Self::prepare_whole_graph_inputs(project, plan, multi_version, state)?;
        if !inputs.exact_pins.is_empty() {
            let minimum_age_excludes = self
                .joint_update_exclusions(project, &inputs.exact_pins)
                .await?;
            self.joint_resolve(
                project,
                &JointUpdate {
                    pins: &inputs.exact_pins,
                    scope: &inputs.scope,
                    window_minutes,
                    minimum_age_excludes: &minimum_age_excludes,
                },
                state,
            )
            .await?;
            // The up-front pass already widened every out-of-range exact target, so a candidate the
            // resolve still left short of its target is blocked by *another* package's requirement
            // (a peer conflict), which widening its own declared range cannot resolve — the lock
            // diff reports it held.
            // No post-resolve re-widen loop is needed.
        }
        let transitive = transitive_override_pins(plan, advance);
        if !transitive.is_empty() {
            self.resolve_with_temporary_overrides(project, plan, transitive, window_minutes, state)
                .await?;
        }
        Ok(inputs.authorized)
    }

    /// The joint update's pins and importers for `plan`, with the manifests their exact pins need
    /// widened through `state`.
    fn prepare_whole_graph_inputs(
        project: &Project,
        plan: &Plan,
        multi_version: &HashSet<String>,
        state: &mut ProjectMutationState,
    ) -> Result<WholeGraphInputs> {
        let mut pins: Vec<(String, String)> = Vec::with_capacity(plan.changes.len());
        let mut importer_filters = Some(BTreeSet::new());
        let mut authorized = AuthorizedPins::default();
        for change in &plan.changes {
            let name = change.package.name.clone();
            if !change.direct {
                // A transitive candidate has no importer declaration for `pnpm update` to match
                // (named selectors re-pin direct dependencies only), so it takes the
                // qualified-override leg instead of adding an unmatchable selector here — which,
                // via its empty member set, would also force the recursive fallback for the whole
                // batch.
                continue;
            }
            if multi_version.contains(&name) {
                // A held workspace split: preserve every distinct line.
                // A bare pnpm update can write an out-of-range lock entry while leaving
                // package.json untouched.
                // (Under `--rewrite` the split is not held — see `held_splits` — and takes the
                // widen-and-pin path below like any other candidate.)
                continue;
            }
            // Exact-pin: widen the owning manifest when the target is out of range so the exact lock
            // pin stays consistent with `package.json`.
            // A candidate not declared in any owning manifest (`target_in_declared_range` returns
            // `false`) is widened too, so the pin is never left dangling against a range that
            // excludes it.
            let widen = match plan.rewrite {
                RewriteMode::Always => true,
                RewriteMode::Auto => !target_in_declared_range(project, change)?,
            };
            if widen {
                let rewrite = manifest::widen_constraints(
                    state,
                    &change.members,
                    &change.package.name,
                    change.to.as_str(),
                    plan.rewrite,
                )?;
                authorized.record(change, plan.rewrite, plan.rewrite_pins, &rewrite);
            }
            if change.members.is_empty() {
                importer_filters = None;
            } else if let Some(filters) = &mut importer_filters {
                filters.extend(
                    change
                        .members
                        .iter()
                        .map(|member| pnpm_location_filter(&member.path)),
                );
            }
            // Two lines of one name converging on one target under `--rewrite` share a pin; pnpm
            // gets it once.
            let pin = (name, change.to.as_str().to_string());
            if !pins.contains(&pin) {
                pins.push(pin);
            }
        }
        // A filtered or recursive update records every project pnpm discovers, so a project
        // without a workspace updates only itself, unless a pin belongs to another importer its
        // lock already records.
        let standalone = !project.root.join("pnpm-workspace.yaml").is_file();
        let scope = match importer_filters {
            Some(filters) if standalone && filters.iter().all(|filter| filter == ".") => {
                UpdateScope::Project
            }
            None if standalone => UpdateScope::Project,
            Some(filters) => UpdateScope::Members(filters.into_iter().collect()),
            None => UpdateScope::Workspace,
        };
        Ok(WholeGraphInputs {
            exact_pins: pins,
            scope,
            authorized,
        })
    }

    async fn joint_resolve(
        &self,
        project: &Project,
        update: &JointUpdate<'_>,
        state: &mut ProjectMutationState,
    ) -> Result<()> {
        let Some(args) = L::whole_graph_args(
            update.pins,
            update.scope,
            update.window_minutes,
            update.minimum_age_excludes,
        ) else {
            return Ok(());
        };
        pnpm_copy::run(&self.cmd, &project.root, state, args, None).await?
    }

    /// The release-age exclusions the joint update passes so pnpm's native gate admits every pin.
    ///
    /// Each pin is exempted by its exact version: cooldown already admitted that version under the
    /// candidate's own window, and the exemption is a no-op for a pin old enough to pass anyway.
    /// The command-line list replaces the effective configured one, so its entries are carried too.
    ///
    /// # Errors
    ///
    /// See [`Self::effective_minimum_age_exclusions`].
    async fn joint_update_exclusions(
        &self,
        project: &Project,
        pins: &[(String, String)],
    ) -> Result<Vec<String>> {
        if L::NATIVE_MIN_AGE_FILE.is_none() {
            return Ok(Vec::new());
        }
        let configured = self.effective_minimum_age_exclusions(project).await?;
        Ok(crate::exclusions::grant_pins(pins, configured))
    }

    /// pnpm's effective `minimumReleaseAgeExclude` rules, in order, as pnpm reads them.
    ///
    /// # Errors
    ///
    /// A failed configuration query is a [`CoreError::System`] error, never a resolver verdict, so
    /// candidate isolation does not hold every candidate over a configuration it could not read.
    async fn effective_minimum_age_exclusions(&self, project: &Project) -> Result<Vec<String>> {
        let configured = self
            .configured_value::<ConfigStringList>(project, "minimumReleaseAgeExclude")
            .await
            .map_err(|err| {
                CoreError::System(format!(
                    "could not read pnpm's effective minimumReleaseAgeExclude: {err}"
                ))
            })?;
        Ok(crate::exclusions::configured_rules(configured))
    }

    /// Replays the plan through the override engine from the restored baseline.
    ///
    /// Returns the exact pins its own widen rewrote with the user's authority, which supersede the
    /// records of the attempt it replaces: that attempt's manifest edits were restored first.
    /// The repair starts from `state` and advances it as [`Self::whole_graph_resolve`] does.
    async fn repair_policy_rejected_graph(
        &self,
        project: &Project,
        plan: &Plan,
        multi_version: &HashSet<String>,
        advance: &HashMap<AdvanceKey, TransitiveAdvance>,
        window_minutes: Option<i64>,
        state: &mut ProjectMutationState,
    ) -> Result<AuthorizedPins> {
        // The repair replays the whole plan through the override engine, so the direct exact pins
        // and the qualified transitive pins ride one temporary config together.
        let WholeGraphInputs {
            exact_pins,
            authorized,
            ..
        } = Self::prepare_whole_graph_inputs(project, plan, multi_version, state)?;
        let mut pins = qualified_direct_override_pins(exact_pins);
        pins.extend(transitive_override_pins(plan, advance));
        if pins.is_empty() {
            return Ok(authorized);
        }
        self.resolve_with_temporary_overrides(project, plan, pins, window_minutes, state)
            .await?;
        Ok(authorized)
    }

    /// Resolves the graph under temporary `pnpm-workspace.yaml` overrides for `pins`, then settles
    /// without them — the one pnpm mechanism that reaches a package no importer declares.
    ///
    /// The pins are merged over the configured overrides and written to the native config; one
    /// resolution-only install lands them; the original config is restored; and a settlement
    /// install re-validates the result override-free. The settlement is what makes the engine
    /// self-validating: pnpm keeps a lock entry that satisfies its dependents' declared ranges and
    /// re-resolves one that does not, so an in-range pin survives at exactly its target while an
    /// out-of-range force (an exact-pinning parent) reverts instead of committing a break — the
    /// caller's lock diff then reports that candidate held.
    ///
    /// Both installs run with `--no-save`, so `state` takes only what they write to the lock.
    /// The temporary config is rendered from the bytes `state` expects and written through a
    /// checked write, and put back to those bytes, or removed when cooldown created it, while it
    /// still holds exactly the temporary overrides.
    /// That cleanup checks the config alone, so it runs even when the repair left the lock in a
    /// state it cannot explain, and a config someone else changed meanwhile stops it and stays as
    /// they left it.
    async fn resolve_with_temporary_overrides(
        &self,
        project: &Project,
        plan: &Plan,
        pins: Vec<(String, String)>,
        window_minutes: Option<i64>,
        state: &mut ProjectMutationState,
    ) -> Result<()> {
        let native = Utf8Path::new(L::NATIVE_MIN_AGE_FILE.ok_or_else(|| {
            CoreError::System("pnpm native config path is unavailable".to_string())
        })?);
        let lock = Utf8Path::new(L::LOCKFILE);
        let saved = state.file(native).cloned().ok_or_else(|| {
            CoreError::LockConflict(format!(
                "{native} is not in the mutation write set; left it untouched"
            ))
        })?;
        let configured_exclusions = self.effective_minimum_age_exclusions(project).await?;
        let exclusions = minimum_age_repair_exclusions(plan, configured_exclusions);
        let mut overrides = self
            .configured_value::<BTreeMap<String, String>>(project, "overrides")
            .await?;
        overrides.extend(pins);
        let config = saved
            .contents()
            .map(std::str::from_utf8)
            .transpose()
            .map_err(|error| CoreError::Config(format!("{native}: {error}")))?
            .unwrap_or_default();
        let temporary =
            render_yaml_string_map(config, &project.root.join(native), "overrides", &overrides)?;
        let args = L::policy_repair_args(window_minutes, &exclusions, true).ok_or_else(|| {
            CoreError::System("pnpm policy repair command is unavailable".to_string())
        })?;

        let temporary_result = async {
            if let Some(temporary) = &temporary {
                state.write_owned(native, temporary.as_bytes())?;
            }
            state
                .run_native(&[lock], self.cmd.run(&project.root, &args), Result::is_ok)
                .await?
                .map_err(propagate_repeated_minimum_age_rejection)
        }
        .await;
        state.restore_file(&saved)?;
        temporary_result?;

        let args = L::policy_repair_args(window_minutes, &exclusions, false).ok_or_else(|| {
            CoreError::System("pnpm policy settlement command is unavailable".to_string())
        })?;
        state
            .run_native(&[lock], self.cmd.run(&project.root, &args), Result::is_ok)
            .await?
            .map_err(propagate_repeated_minimum_age_rejection)
    }

    /// The release-age window the bare manager applies to `project`: its effective
    /// `minimumReleaseAge`, which it computes from the environment, the command line and
    /// pnpm-workspace.yaml in its own precedence, else its built-in default.
    ///
    /// Returns `None` when that window is not positive, so the manager applies no age gate.
    async fn native_floor(
        &self,
        project: &Project,
    ) -> Result<Option<crate::admissions::NativeFloor>> {
        let minutes = match self
            .configured_value::<Option<Minutes>>(project, "minimumReleaseAge")
            .await?
        {
            Some(Minutes(minutes)) => minutes,
            None => crate::admissions::builtin_minimum_release_age(
                &self.manager_version(&project.root).await?,
            ),
        };
        Ok(crate::admissions::NativeFloor::new(minutes))
    }

    /// What `sync` judges the exact exemptions by: the versions `policy` admitted that it exempts
    /// exactly,
    /// the ones an upgrade grants too, young under the stricter of the `minutes` sync writes and
    /// pnpm's effective window here, and resolved from the registry their publish time came
    /// from, and the evidence that lets an `existing` exact entry go
    /// ([`crate::admissions::ExemptionEvidence`]).
    ///
    /// The written window keeps the committed file right on its own wherever it is installed,
    /// and a longer effective window, such as an environment variable sets, keeps the grants bare
    /// pnpm here still needs: an extra exact entry for an admitted version is harmless, while a
    /// dropped one breaks the install.
    /// pnpm's window is asked before the write, so a file whose window sync lowers keeps grants
    /// under the old one until the next sync prunes them.
    /// A setting above the file that still refuses an admitted version is reported after the
    /// write ([`Self::overridden_admission_warning`]).
    /// Each young admitted version whose origin is not proven earns a warning in `warnings`
    /// instead, since bare pnpm keeps refusing it.
    ///
    /// Returns `None` when the admission evaluation failed, or when pnpm's window or routing
    /// could not be read, so the evidence is incomplete and no exact entry can be judged, which
    /// a warning in `warnings` says.
    /// The evidence is incomplete in the same way when the admissions cover only the versions
    /// young under a bound ([`ResolvedPolicy::admission_bound`]) and pnpm's window is longer
    /// than it.
    async fn sync_exemptions<'a>(
        &self,
        project: &Project,
        minutes: i64,
        policy: &'a ResolvedPolicy,
        existing: &[String],
        warnings: &mut Vec<Diagnostic>,
    ) -> Result<Option<SyncExemptions<'a>>> {
        let Some(admitted) = policy.admitted_versions.as_deref() else {
            return Ok(None);
        };
        let bound = policy.admission_bound;
        let written = crate::admissions::NativeFloor::new(minutes);
        let mut exemptions = SyncExemptions {
            admitted,
            grants: Vec::new(),
            locked: crate::admissions::VersionLines::new(),
            proven: crate::admissions::VersionLines::new(),
            floor: written,
        };
        if admitted.is_empty() && existing.is_empty() && bound.is_none() {
            return Ok(Some(exemptions));
        }
        // Only an admitted version's youth needs pnpm's window, and a bounded evaluation needs it
        // to show that its verdicts still cover every version young under that window: one whose
        // admissions are all mature may have left out a version a full evaluation admits.
        if !admitted.is_empty() || bound.is_some() {
            let Ok(effective) = self.native_floor(project).await else {
                warnings.push(Diagnostic::new(
                    DiagnosticKind::ToolFailed,
                    "pnpm's effective minimumReleaseAge could not be read, so sync keeps the exact \
                     minimumReleaseAgeExclude entries as written and adds none",
                ));
                return Ok(None);
            };
            if bound.is_some_and(|bound| effective.is_some_and(|floor| floor.longer_than(bound))) {
                warnings.push(Diagnostic::new(
                    DiagnosticKind::ToolFailed,
                    "pnpm's effective minimumReleaseAge became longer than the window cooldown \
                     judged admissions under, so sync keeps the exact minimumReleaseAgeExclude \
                     entries as written and adds none",
                ));
                return Ok(None);
            }
            exemptions.floor = crate::admissions::NativeFloor::stricter(written, effective);
        }
        let young = exemptions
            .floor
            .is_some_and(|floor| admitted.iter().any(|version| floor.holds(version.age)));
        if !young && existing.is_empty() {
            return Ok(Some(exemptions));
        }
        let entries = L::parse(&read_lock::<L>(project)?)?;
        exemptions.locked = registry_version_lines(&entries);
        // An exact entry only for versions the lock no longer holds goes without any proof.
        let lock_only = crate::admissions::ExemptionEvidence {
            locked: &exemptions.locked,
            mirrored: None,
        };
        let judged = existing.iter().any(|entry| {
            exact_exclusion(entry).is_some_and(|(name, members)| {
                members.iter().any(|member| {
                    crate::exclusions::version_identity(member)
                        .is_some_and(|identity| !lock_only.drops(name, &identity))
                })
            })
        });
        if !young && !judged {
            return Ok(Some(exemptions));
        }
        let Some(proven) = self.origin_proven_versions(project, &entries).await else {
            warnings.push(Diagnostic::new(
                DiagnosticKind::ToolFailed,
                "pnpm's registry configuration could not be read, so sync keeps the exact \
                 minimumReleaseAgeExclude entries as written and adds none",
            ));
            return Ok(None);
        };
        exemptions.proven = proven;
        let Some(floor) = exemptions.floor else {
            return Ok(Some(exemptions));
        };
        let evidence = crate::admissions::GrantEvidence {
            floor,
            proven: &exemptions.proven,
        };
        let mut grants = Vec::new();
        for version in admitted {
            if evidence.young(&version.name, version.version.as_str(), version.age) {
                grants.push(version);
            } else if floor.holds(version.age) {
                warnings.push(Diagnostic::new(
                    DiagnosticKind::StricterNative,
                    format!(
                        "cooldown admits `{}@{}`, but cannot prove pnpm resolves it from the \
                         registry its publish time came from, so it is not exempted natively",
                        version.name, version.version
                    ),
                ));
            }
        }
        exemptions.grants = grants;
        Ok(Some(exemptions))
    }

    /// The warning for the `admitted` versions that the `written` gate of the settings file
    /// admits on its own but bare pnpm on this machine still refuses, because a setting above
    /// the file overrides its window or its exclusions, as the `effective` gate pnpm reports
    /// shows.
    ///
    /// A manager version that cannot be read is incomplete evidence, so it yields no warning and
    /// no failure.
    /// Where `admitted` holds only the versions young under a `bound`, a window longer than it
    /// may refuse a version the list lacks, so there is no list to name, and only the longer
    /// window is reported ([`override_warnings`]).
    async fn overridden_admission_warning(
        &self,
        project: &Project,
        written: crate::admissions::NativeGate<'_>,
        effective: &crate::admissions::EffectiveGate,
        admitted: &[cooldown_core::AdmittedVersion],
        bound: Option<jiff::SignedDuration>,
    ) -> Option<Diagnostic> {
        if admitted.is_empty() && bound.is_none() {
            return None;
        }
        // The two gates are judged by first match ([`crate::exclusions::exempts`]), which only a
        // pnpm known to read the list that way confirms.
        let version = self.manager_version(&project.root).await.ok()?;
        if crate::admissions::match_semantics(&version) != MatchSemantics::FirstMatch {
            return None;
        }
        let effective_floor = crate::admissions::NativeFloor::new(match effective.minutes {
            Listed::Set(minutes) => minutes,
            Listed::Unset => crate::admissions::builtin_minimum_release_age(&version),
            Listed::Unreadable => return None,
        });
        let effective_rules: &[String] = match &effective.rules {
            Listed::Set(rules) => rules,
            Listed::Unset => &[],
            Listed::Unreadable => return None,
        };
        if bound.is_some_and(|bound| effective_floor.is_some_and(|floor| floor.longer_than(bound)))
        {
            return None;
        }
        let overridden = crate::admissions::overridden_admissions(
            admitted,
            written,
            crate::admissions::NativeGate {
                floor: effective_floor,
                rules: effective_rules,
            },
        );
        (!overridden.is_empty()).then(|| {
            Diagnostic::new(
                DiagnosticKind::StricterNative,
                format!(
                    "pnpm-workspace.yaml admits {}, but a higher-precedence setting, such as an \
                     environment variable, a CLI flag or a pnpmfile, overrides \
                     pnpm-workspace.yaml here, so a bare pnpm install may refuse them",
                    overridden.join(", ")
                ),
            )
        })
    }

    /// The warnings for settings above the settings file that keep bare pnpm here from applying
    /// the `minutes` window and the `intended` exclusions sync writes, judged by one fresh read
    /// of pnpm's effective gate ([`override_warnings`]).
    ///
    /// A read that fails leaves the gate unverified, so it claims nothing either way.
    /// With `judge_admissions`, after a real write whose evidence is complete, the versions
    /// `policy` admits are also checked one by one ([`Self::overridden_admission_warning`]).
    async fn effective_gate_warnings(
        &self,
        project: &Project,
        files: &FileGates,
        minutes: i64,
        intended: &[String],
        policy: &ResolvedPolicy,
        judge_admissions: bool,
    ) -> Vec<Diagnostic> {
        let Some(effective) = self
            .probe_effective_config(&project.root)
            .await
            .and_then(|listing| crate::admissions::EffectiveGate::from_listing(&listing))
        else {
            return Vec::new();
        };
        let mut warnings = override_warnings(files, minutes, intended, &effective);
        if judge_admissions
            && let Some(admitted) = &policy.admitted_versions
            && let Some(warning) = self
                .overridden_admission_warning(
                    project,
                    crate::admissions::NativeGate {
                        floor: crate::admissions::NativeFloor::new(minutes),
                        rules: intended,
                    },
                    &effective,
                    admitted,
                    policy.admission_bound,
                )
                .await
        {
            warnings.push(warning);
        }
        warnings
    }

    /// The directory `project`'s native backstop verifies under, created on its first probe.
    async fn verification_cache(&self, project: &Project) -> Result<Utf8PathBuf> {
        let root = std::fs::canonicalize(&project.root)
            .map_err(|error| CoreError::Filesystem(format!("{}: {error}", project.root)))?;
        let root = Utf8PathBuf::from_path_buf(root).map_err(|path| {
            CoreError::PathEncoding(format!(
                "project root is not valid UTF-8: {}",
                path.display()
            ))
        })?;
        let mut caches = self.verification_caches.lock().await;
        if let Some(dir) = caches.get(&root) {
            return utf8_dir(dir);
        }
        let dir = tempfile::tempdir()
            .map_err(|error| CoreError::Filesystem(format!("verification cache: {error}")))?;
        let path = utf8_dir(&dir)?;
        caches.insert(root, dir);
        Ok(path)
    }

    /// Whether pnpm's frozen verification of the lock `query` names may refuse a version as too
    /// young, so it has to run.
    ///
    /// The age gate has nothing to refuse without a window, or when every locked version is known
    /// to be older than it by a publish time of proven origin, and the final frozen check still
    /// judges the lock's currency.
    /// A window or routing that cannot be read leaves it something all the same, and so does a
    /// pnpmfile that may be loaded ([`Self::pnpmfile_may_load`]), since its `updateConfig` hook can
    /// set a window that pnpm's configuration queries do not report.
    async fn native_gate_may_refuse(&self, query: NativeGateQuery<'_>) -> Result<bool> {
        if L::NATIVE_MIN_AGE_FILE.is_none() || L::verify_current_args().is_none() {
            return Ok(false);
        }
        let NativeGateQuery {
            project,
            published,
            evaluated_at,
        } = query;
        let nothing_to_refuse = match self.native_floor(project).await {
            Ok(None) => true,
            Ok(Some(floor)) => {
                let entries = L::parse(&read_lock::<L>(project)?)?;
                let locked = registry_version_lines(&entries);
                self.origin_proven_versions(project, &entries)
                    .await
                    .is_some_and(|proven| {
                        crate::admissions::all_mature(
                            floor,
                            &locked,
                            &proven,
                            published,
                            evaluated_at,
                        )
                    })
            }
            Err(_) => false,
        };
        Ok(!nothing_to_refuse || self.pnpmfile_may_load(project).await)
    }

    /// Whether pnpm may load a pnpmfile in `project`, as its hook loading discovers one: the
    /// default `.pnpmfile.mjs` or `.pnpmfile.cjs` beside the lock, or one its effective
    /// configuration names ([`crate::admissions::configures_pnpmfile`]).
    ///
    /// It errs towards yes: a default file that exists but cannot be read, or a configuration that
    /// cannot be read, may be one, and `ignorePnpmfile` is not trusted to rule any out.
    async fn pnpmfile_may_load(&self, project: &Project) -> bool {
        default_pnpmfile_present(project)
            || self
                .effective_config(&project.root)
                .await
                .is_none_or(|listing| crate::admissions::configures_pnpmfile(&listing))
    }

    /// Runs pnpm's frozen verification of `project`'s lock from `expected` and returns its
    /// refusal of young versions, or `None` when it accepts the lock.
    ///
    /// A non-empty `excludes` replaces pnpm's effective `minimumReleaseAgeExclude` for the run.
    /// Only a verified lock from a successful run is published to `expected`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::LockConflict`] when a file changed in a way the run does not explain,
    /// and another [`CoreError`] when the verification fails for any other reason, such as a stale
    /// lock, a registry or configuration failure, or an interruption.
    async fn verify_native_gate(
        &self,
        project: &Project,
        excludes: &[String],
        expected: &mut ProjectMutationState,
    ) -> Result<Option<NativeAgeReport>> {
        let Some(mut args) = L::verify_current_args() else {
            return Ok(None);
        };
        // pnpm skips a verification it recorded before for the same lock, and a lockfile-only
        // resolve, a trial's included, records the lock it writes as verified.
        // The record's key also leaves out settings that change the verdict, such as
        // `minimumReleaseAgeIgnoreMissingTime` and the registry routing.
        // The probe therefore runs under cooldown's own cache, whose records it removes first,
        // while the registry metadata in that cache stays warm for the run.
        let cache_dir = self.verification_cache(project).await?;
        args.push(format!("--config.cache-dir={cache_dir}"));
        // pnpm skips the verification of a lock it believes it installed unchanged before.
        args.push("--config.optimistic-repeat-install=false".to_string());
        // Without it a frozen install may still save settings, such as the catalogs
        // `cleanupUnusedCatalogs` prunes from pnpm-workspace.yaml.
        args.push("--no-save".to_string());
        crate::lock::push_minimum_age_excludes(&mut args, excludes);
        let verified =
            pnpm_copy::run(&self.cmd, &project.root, expected, args, Some(&cache_dir)).await?;
        match verified {
            Ok(()) => Ok(None),
            Err(CoreError::Tool {
                tool,
                termination,
                stderr,
            }) => match L::minimum_age_refusals(&stderr) {
                Some(refusal) if !termination.is_abnormal() => Ok(Some(NativeAgeReport {
                    refusal,
                    detail: stderr.clone(),
                    failure: CoreError::Tool {
                        tool,
                        termination,
                        stderr,
                    },
                })),
                _ => Err(CoreError::Tool {
                    tool,
                    termination,
                    stderr,
                }),
            },
            Err(error) => Err(error),
        }
    }

    /// The versions among the lock `entries` whose publish time cooldown's registry client can
    /// vouch for, or `None` when pnpm's routing could not be read (see
    /// [`crate::admissions::origin_proven_versions`]).
    ///
    /// Where a pnpmfile may be loaded ([`Self::pnpmfile_may_load`]), only an entry's recorded
    /// tarball URL proves its origin.
    async fn origin_proven_versions(
        &self,
        project: &Project,
        entries: &[NameVersion],
    ) -> Option<crate::admissions::VersionLines> {
        let file_overrides = if L::NPMRC_ROUTING {
            crate::npmrc::RegistryOverrides::read(&project.root, L::NATIVE_MIN_AGE_FILE)
        } else {
            crate::npmrc::RegistryOverrides::none()
        };
        let effective_routing = self.effective_overrides(&project.root).await;
        let routing = if self.pnpmfile_may_load(project).await {
            crate::admissions::ReportedRouting::MayBeOverridden
        } else {
            crate::admissions::ReportedRouting::Complete
        };
        crate::admissions::origin_proven_versions(
            entries,
            &file_overrides,
            effective_routing.as_ref(),
            routing,
        )
    }

    /// How the pnpm in `project` reads its exclusion list `rules`, by its cached version
    /// ([`crate::admissions::match_semantics`]).
    ///
    /// Only a list with a rule a first-match reader never reads prunes differently under the two
    /// semantics, so the version is asked only for one ([`crate::exclusions::has_shadowed_rule`]),
    /// and any other list reads as [`MatchSemantics::Unverified`], which prunes it the same.
    async fn match_semantics(&self, project: &Project, rules: &[String]) -> MatchSemantics {
        if !crate::exclusions::has_shadowed_rule(rules) {
            return MatchSemantics::Unverified;
        }
        self.manager_version(&project.root)
            .await
            .map_or(MatchSemantics::Unverified, |version| {
                crate::admissions::match_semantics(&version)
            })
    }

    /// The manager's `--version` for `root`, asked once per root.
    async fn manager_version(&self, root: &Utf8Path) -> Result<String> {
        let mut cache = self.manager_version.lock().await;
        if let Some(version) = cache.get(root) {
            return Ok(version.clone());
        }
        let version = self.cmd.stdout(root, &["--version".to_string()]).await?;
        cache.insert(root.to_owned(), version.clone());
        Ok(version)
    }

    async fn configured_value<T>(&self, project: &Project, key: &str) -> Result<T>
    where
        T: DeserializeOwned + Default,
    {
        let args = vec![
            "config".to_string(),
            "get".to_string(),
            key.to_string(),
            "--json".to_string(),
        ];
        let output = self.cmd.stdout(&project.root, &args).await?;
        let value = output.trim();
        if value.is_empty() || value == "null" || value == "undefined" {
            return Ok(T::default());
        }
        serde_json::from_str(value)
            .map_err(|error| CoreError::Serialization(format!("pnpm {key}: {error}")))
    }
}

/// One transitive candidate's advance verdict, decided against the pre-apply lock.
///
/// The engine-level capability ([`cooldown_core::ToolWrite::supports_transitive_advance`]) is
/// unconditional, so every per-candidate limit must surface here as a truthful skip row instead of
/// silently narrowing the attempted set: a planned candidate the resolver was never asked to move
/// must not masquerade as a resolver conflict — or vanish behind the report's newest-copy
/// projection, whose per-name reduction cannot attribute a multi-copy collapse.
pub(crate) enum TransitiveAdvance {
    /// Advance through these temporary override keys, each pinned to the candidate's target: the
    /// major-line key (`name@^major-line`) for a name with one copy, or the parent selectors that
    /// reach only this copy for a name with several ([`CopyEdges::selectors`]).
    Pin(Vec<String>),
    /// An importer declares the name (at another line — the same line would be one direct dep):
    /// the targeted update and its peer unification own the name, and a graph-wide override would
    /// drag the declared copy along with this one.
    DeclaredElsewhere,
    /// The name resolves to several graph copies and no override reaches this one alone, so it is
    /// held on its own line rather than moving another copy with it.
    MultiLine {
        /// Every registry version the name resolves to.
        lines: Vec<String>,
        /// Why no override reaches this copy alone.
        blocker: String,
    },
    /// No safe override scope can be derived from the current version, so there is nothing to
    /// qualify the pin with.
    Unscopable,
}

impl TransitiveAdvance {
    /// The truthful skip row for a non-[`Pin`](Self::Pin) verdict; `None` when the candidate was
    /// genuinely handed to the resolver.
    fn hold_skip(&self, change: &Change) -> Option<Skipped> {
        let (reason, detail) = match self {
            TransitiveAdvance::Pin(_) => return None,
            TransitiveAdvance::DeclaredElsewhere => (
                SkipReason::MultiVersionHeld,
                format!(
                    "importers declare {} at another line; this undeclared copy is kept on its own line",
                    change.package.name
                ),
            ),
            TransitiveAdvance::MultiLine { lines, blocker } => (
                SkipReason::MultiVersionHeld,
                format!(
                    "resolved at multiple versions across the graph ({}) and {blocker}, so no \
                     override moves the {} copy alone; each copy is kept on its own line",
                    lines.join(", "),
                    change.from
                ),
            ),
            TransitiveAdvance::Unscopable => (
                SkipReason::NotEligible,
                format!("no safe override scope can be derived from {}", change.from),
            ),
        };
        Some(Skipped {
            change: change.clone(),
            reason,
            offending: None,
            detail: Some(detail),
        })
    }
}

/// The per-candidate advance key: a change's `(name, from)` line. Two planned changes can share it
/// only by sharing the whole line, so the verdict is well-defined per key.
pub(crate) type AdvanceKey = (String, String);

/// The names the importers the run manages declare — the set a transitive-advance override must not
/// reach ([`TransitiveAdvance::DeclaredElsewhere`]).
/// Excluded importers' declarations are left out: they are not the run's to hold a transitive copy
/// for, and a qualified override that reaches one anyway fails the batch through
/// [`report_excluded_moves`] rather than being forestalled by a hold on every in-scope copy.
fn managed_importer_declarations<L: NodeLock>(
    content: Option<&str>,
    excluded: &HashSet<String>,
) -> HashSet<String> {
    content
        .map(|content| L::member_sources_excluding(content, excluded).declared_names())
        .unwrap_or_default()
}

fn advance_key(change: &Change) -> AdvanceKey {
    (
        change.package.name.clone(),
        change.from.as_str().to_string(),
    )
}

/// Per-candidate transitive-advance verdicts against the pre-apply lock: which candidates ride the
/// temporary-override leg, and why each of the rest must be held (importer-owned name, a copy no
/// override reaches alone, no safe override scope).
///
/// An absent pre-apply lock has no version lines; a present but unparsable one is an error.
fn transitive_advance_verdicts<L: NodeLock>(
    plan: &Plan,
    before_content: Option<&str>,
    excluded: &HashSet<String>,
) -> Result<HashMap<AdvanceKey, TransitiveAdvance>> {
    let version_lines = before_content
        .map(resolved_version_lines::<L>)
        .transpose()?
        .unwrap_or_default();
    let edges = before_content
        .map(L::copy_bindings)
        .transpose()?
        .map(CopyEdges::new)
        .unwrap_or_default();
    Ok(classify_transitive_advance(
        plan,
        &AdvanceEvidence {
            managed_declared: managed_importer_declarations::<L>(before_content, excluded),
            declared: before_content
                .map(|content| L::member_sources(content).declared_names())
                .unwrap_or_default(),
            version_lines,
            edges,
        },
    ))
}

/// What the pre-apply lock says about the transitive candidates' copies.
#[derive(Default)]
struct AdvanceEvidence {
    /// The names the importers the run manages declare ([`managed_importer_declarations`]).
    managed_declared: HashSet<String>,
    /// The names any importer declares, excluded ones included.
    declared: HashSet<String>,
    /// Every registry version each name resolves to ([`resolved_version_lines`]).
    version_lines: HashMap<String, BTreeSet<String>>,
    /// The edges into each copy.
    edges: CopyEdges,
}

/// Classifies every transitive (non-direct) candidate against the pre-apply lock: which are
/// advanced through a temporary override, and why each of the rest is held.
/// Computed once before the resolve: peer-rejection rounds shrink the plan, and a verdict depends
/// only on the pre-apply lock and the plan's own targets, never on the surviving candidate set.
/// A dependent rejected in a round still matches its selector at its current version.
///
/// A name with one copy advances through its major-line key, which can only reach that copy.
/// A name with several copies advances through the parent selectors of its own copy's dependents
/// ([`CopyEdges::selectors`]): a major-line key matches every request whose range intersects it,
/// so a request spanning lines (`^7.0.0 || ^8.0.0`) would pull another copy's edge onto the
/// target.
/// A workspace manifest declaring the name could match a parent selector by its own name and
/// version, which the lock does not record, so an importer the run excludes declaring the name
/// holds every copy too.
fn classify_transitive_advance(
    plan: &Plan,
    evidence: &AdvanceEvidence,
) -> HashMap<AdvanceKey, TransitiveAdvance> {
    let planned = edges::planned_targets(&plan.changes);
    let mut verdicts = HashMap::new();
    for change in plan.changes.iter().filter(|change| !change.direct) {
        let name = &change.package.name;
        let lines = evidence
            .version_lines
            .get(name)
            .filter(|lines| lines.len() > 1);
        let verdict = if evidence.managed_declared.contains(name) {
            TransitiveAdvance::DeclaredElsewhere
        } else if let Some(lines) = lines {
            let selectors = if evidence.declared.contains(name) {
                Err("an importer the run excludes declares it".to_string())
            } else {
                evidence.edges.selectors(change, &planned)
            };
            match selectors {
                Ok(selectors) => TransitiveAdvance::Pin(selectors),
                Err(blocker) => TransitiveAdvance::MultiLine {
                    lines: lines.iter().cloned().collect(),
                    blocker,
                },
            }
        } else {
            match major_line_qualifier(change.from.as_str()) {
                Some(qualifier) => TransitiveAdvance::Pin(vec![format!("{name}@{qualifier}")]),
                None => TransitiveAdvance::Unscopable,
            }
        };
        verdicts.insert(advance_key(change), verdict);
    }
    verdicts
}

/// The temporary override entries for the plan's advanceable transitive candidates: each key of a
/// [`TransitiveAdvance::Pin`] verdict pinned to the candidate's exact matured target.
/// A major-line key (`name@^3.0.0`, `name@^0.11.0`) addresses only the candidate's own version
/// line, and a parent selector only its own copy's dependents, so a same-name copy elsewhere
/// stays untouched.
fn transitive_override_pins(
    plan: &Plan,
    advance: &HashMap<AdvanceKey, TransitiveAdvance>,
) -> Vec<(String, String)> {
    let mut pins: Vec<(String, String)> = plan
        .changes
        .iter()
        .filter(|change| !change.direct)
        .filter_map(|change| match advance.get(&advance_key(change))? {
            TransitiveAdvance::Pin(keys) => Some(
                keys.iter()
                    .map(|key| (key.clone(), change.to.as_str().to_string()))
                    .collect::<Vec<_>>(),
            ),
            TransitiveAdvance::DeclaredElsewhere
            | TransitiveAdvance::MultiLine { .. }
            | TransitiveAdvance::Unscopable => None,
        })
        .flatten()
        .collect();
    pins.sort();
    pins.dedup();
    pins
}

/// The candidates a whole-graph resolve judges against the settled lock without resolving them.
#[derive(Default)]
struct Unresolved<'a> {
    /// The hold row of each transitive candidate the advance pass held before the resolve
    /// ([`transitive_partition`]).
    held: Vec<Skipped>,
    /// The changes the caller left out of this resolve ([`PreparedMutation::withheld`]), which
    /// get no row of their own ([`withhold_partial_moves`]).
    withheld: &'a [Change],
}

/// A plan split by the transitive-advance verdicts ([`transitive_partition`]).
struct TransitivePartition {
    /// The plan without the held transitive candidates; every other plan setting passes through.
    attempted: Plan,
    /// The truthful hold row of each transitive candidate the advance pass holds.
    held: Vec<Skipped>,
}

/// Splits off the transitive candidates whose advance verdict holds them
/// ([`TransitiveAdvance::hold_skip`]), judged against the pre-apply `lock`.
/// Whether a verdict holds depends only on that lock and the change itself (the plan's other
/// targets only widen a pinned candidate's selectors), so splitting before any other partition
/// matches what the joint resolve would decide for the change.
fn transitive_partition<L: NodeLock>(
    plan: &Plan,
    lock: Option<&str>,
) -> Result<TransitivePartition> {
    let advance = transitive_advance_verdicts::<L>(plan, lock, &excluded_paths(plan))?;
    let mut attempted = Vec::with_capacity(plan.changes.len());
    let mut hold_rows = Vec::new();
    for change in &plan.changes {
        match advance
            .get(&advance_key(change))
            .and_then(|verdict| verdict.hold_skip(change))
        {
            Some(row) => hold_rows.push(row),
            None => attempted.push(change.clone()),
        }
    }
    Ok(TransitivePartition {
        attempted: Plan {
            changes: attempted,
            ..plan.clone()
        },
        held: hold_rows,
    })
}

/// The per-importer resolved versions of the locks before and after a resolve.
struct MemberLocks<'a> {
    before: &'a MemberIndex,
    after: &'a MemberIndex,
}

/// What the settled lock proves about one planned change ([`settled_verdict`]).
enum Settled {
    /// The change landed.
    Applied,
    /// Every declaring member already bound the target, a no-op, neither applied nor held.
    Unmoved,
    /// The change is held for the reason the row gives.
    Held(Box<Skipped>),
    /// A transitive candidate the advance pass held, which the resolver was never handed; the row
    /// is its hold, still to be judged against the settled lock ([`settle_copies`]).
    AdvanceHeld(Box<Skipped>),
    /// The change fell short of its target, for the ordinary hold to explain.
    Short(Shortfall),
}

/// A change that fell short of its target, as its hold row explains it ([`graph_ceiling_hold`]).
#[derive(Debug, Default)]
struct Shortfall {
    /// Whether the change rode a transitive advance ([`TransitiveAdvance::Pin`]).
    advanced: bool,
    /// The version the change's own copy settled at, when its edges agree on one
    /// ([`CopyLanding::settled`]).
    settled: Option<String>,
    /// The first dependent package its copy's edges left behind ([`CopyLanding::holder`]).
    holder: Option<String>,
}

/// Judges one planned change against the settled lock.
///
/// A transitive candidate the advance pass held (importer-owned name, a copy no override reaches
/// alone, no override scope) keeps its hold row.
/// A change with declaring members is judged at each member's own binding ([`reached`],
/// [`members_moved`]).
/// Without members, only the copy's own edges prove a landing ([`CopyLedger::landing`]): the
/// name's newest copy or version set would credit another copy's move, or a copy added for other
/// dependents.
fn settled_verdict<L: NodeLock>(
    change: &Change,
    advance: &HashMap<AdvanceKey, TransitiveAdvance>,
    ledger: &CopyLedger,
    members: &MemberLocks<'_>,
) -> Settled {
    let verdict = advance.get(&advance_key(change));
    if let Some(hold) = verdict.and_then(|verdict| verdict.hold_skip(change)) {
        return Settled::AdvanceHeld(Box::new(hold));
    }
    let advanced = matches!(verdict, Some(TransitiveAdvance::Pin(_)));
    if change.members.is_empty() {
        let landing = ledger.landing(change);
        if landing.replaced() {
            Settled::Applied
        } else if landing.explains_hold() {
            Settled::Held(Box::new(copy_hold::<L>(change, &landing)))
        } else {
            Settled::Short(Shortfall {
                advanced,
                settled: landing.settled().map(str::to_string),
                holder: landing.holder().map(str::to_string),
            })
        }
    } else if !reached(members.after, change) {
        Settled::Short(Shortfall {
            advanced,
            ..Shortfall::default()
        })
    } else if members_moved(change, members.before, members.after) {
        Settled::Applied
    } else {
        Settled::Unmoved
    }
}

/// Completes a whole-graph report from the resolve's edges ([`CopyLedger`]): settles the advance
/// holds, adds the collateral rows, and keeps each withheld change's own move from reading as its
/// landing ([`withhold_partial_moves`]).
///
/// [`NpmTool::apply_with_runner`] does the same for each held change ([`hold_wins`]) once every
/// hold row is in the report.
///
/// `before` and `after` are the lock texts the resolve started from (`None` without one) and
/// settled on.
///
/// # Errors
///
/// Returns the lock parse error of either side.
fn settle_copies<L: NodeLock>(
    report: &mut ApplyReport,
    ledger: &CopyLedger,
    unresolved: Unresolved<'_>,
    before: Option<&str>,
    after: &str,
) -> Result<()> {
    let Unresolved {
        held: advance_held,
        withheld,
    } = unresolved;
    // Holding a transitive candidate keeps it out of the resolve but does not freeze its copy:
    // pnpm updating the declared copy of the same name re-resolves an undeclared copy within its
    // own range too.
    // A hold whose copy the edges prove replaced is applied; every other hold keeps its row.
    for hold in advance_held {
        if hold.change.members.is_empty() && ledger.landing(&hold.change).replaced() {
            report.applied.push(hold.change);
        } else {
            report.skipped.push(hold);
        }
    }

    // Every edge move the applied rows above do not already state is surfaced as its own
    // collateral applied row — including a *held* candidate's copy the resolve still moved (whose
    // skip row alone would hide that real move), and a copy that is not the name's newest.
    let collateral = copy_collateral::<L>(before, after, &report.applied)?;
    report.applied.extend(collateral);
    withhold_partial_moves(report, ledger, withheld);
    Ok(())
}

/// Keeps a partial move of a withheld change's copy from reading as that change's landing.
///
/// A change the caller left out of this resolve can still have its copy moved by the rest of the
/// plan, and the caller credits an applied row with the change's exact identity as the change
/// landing.
/// That holds only when every dependent of the copy now binds the target
/// ([`CopyLanding::replaced`]).
/// A row for a copy that advanced for only some dependents leaves the applied list, since the
/// caller reports the change's own verdict and this report must not add a second one.
fn withhold_partial_moves(report: &mut ApplyReport, ledger: &CopyLedger, withheld: &[Change]) {
    for change in withheld.iter().filter(|change| memberless_key(change)) {
        if !ledger.landing(change).replaced() {
            take_own_move(&mut report.applied, change);
        }
    }
}

/// Takes every applied row stating `change`'s own move out of `applied`: a row without declaring
/// members in its executor key ([`memberless_key`]) from `change`'s source to its target.
fn take_own_move(applied: &mut Vec<Change>, change: &Change) {
    applied.retain(|row| {
        !(memberless_key(row)
            && row.package == change.package
            && row.from == change.from
            && row.to == change.to)
    });
}

/// The hold row of a change without declaring members whose copy the resolve did not replace,
/// when its edges say why ([`CopyLanding::explains_hold`]): the copy advanced for only some
/// dependents, the lock does not pair one of its edges, or a copy at the target was added for other
/// dependents.
/// The row blames the first dependent package left behind, whose range kept the copy.
fn copy_hold<L: NodeLock>(change: &Change, landing: &CopyLanding) -> Skipped {
    let holder = landing
        .holder()
        .unwrap_or(change.package.name.as_str())
        .to_string();
    Skipped {
        change: change.clone(),
        reason: SkipReason::GraphCeilingHeld,
        offending: Some(PackageId::new(L::ID, holder, Some(NPM.to_string()))),
        detail: Some(landing.hold_detail(change)),
    }
}

/// The moves of a whole-graph resolve from the lock `before` (`None` without one) to the lock
/// `after` that `applied` does not already state, as collateral rows by package name.
///
/// Each row is one move the two locks prove through requirements both identify
/// ([`NodeLock::lock_moves`]), so a copy that is not the name's newest is reported too, and a copy
/// added for other dependents is no move of an old one.
/// An applied row covers only the exact move it states: a planned candidate the resolve held can
/// still have had its copy moved, and an applied row claiming a different landing (an overshoot the
/// executor re-verifies into a skip) leaves the real movement to its own row.
///
/// # Errors
///
/// Returns the lock parse error of either side.
fn copy_collateral<L: NodeLock>(
    before: Option<&str>,
    after: &str,
    applied: &[Change],
) -> Result<Vec<Change>> {
    let Some(before) = before else {
        return Ok(Vec::new());
    };
    let stated = |moved: &cooldown_core::LockMove| {
        applied.iter().any(|change| {
            change.package.name == moved.package.name
                && version::compare(change.from.as_str(), moved.from.as_str()).is_eq()
                && version::compare(change.to.as_str(), moved.to.as_str()).is_eq()
        })
    };
    Ok(L::lock_moves(before, after, &FileImages::new())?
        .into_iter()
        .filter(|moved| !stated(moved))
        .map(|moved| {
            collateral_change::<L>(
                moved.package.name.as_str(),
                moved.from.as_str(),
                moved.to.as_str(),
            )
        })
        .collect())
}

/// Whether `change`'s executor key leaves out its members, so it names only the package and target:
/// a transitive change, or a direct one no member declares.
fn memberless_key(change: &Change) -> bool {
    !change.direct || change.members.is_empty()
}

/// Keeps each held change from reading as landed in the finished report.
///
/// The executor identifies a change by its package, source, and target, plus the members of a
/// change that has them in its key ([`memberless_key`]).
/// A copy the resolve advanced for only some dependents still yields an edge move with a held
/// change's exact source and target, which the executor would count as the held change landing.
/// The hold wins: each such row leaves the applied list, and the run's comparison of its first and
/// last lock reports the move instead.
/// Another copy's move to the same target starts from another version, so it stays a row of its
/// own.
fn hold_wins(report: &mut ApplyReport) {
    let ApplyReport {
        applied, skipped, ..
    } = report;
    for hold in skipped.iter().filter(|hold| memberless_key(&hold.change)) {
        take_own_move(applied, &hold.change);
    }
}

/// [`partition_catalog_managed`] against the pre-apply lock, with the run's excluded importers left
/// out of both the catalog evidence and the managed index.
fn catalog_partition<L: NodeLock>(
    plan: &Plan,
    before_content: Option<&str>,
    excluded: &HashSet<String>,
) -> (Plan, Vec<Skipped>) {
    let catalog_managed = before_content
        .map(|content| L::catalog_managed_names(content, excluded))
        .unwrap_or_default();
    let managed_index =
        before_content.map(|content| L::member_sources_excluding(content, excluded));
    partition_catalog_managed(plan, &catalog_managed, managed_index.as_ref())
}

/// Splits the plan's `catalog:`-managed **direct** candidates into truthful up-front holds,
/// returning the remaining plan and their skip rows.
///
/// Only direct candidates are held here: a transitive candidate that merely shares a
/// catalog-managed name is importer-declared, so the transitive-advance verdicts already hold it
/// on their own line ([`TransitiveAdvance::DeclaredElsewhere`]).
fn partition_catalog_managed(
    plan: &Plan,
    catalog_managed: &HashSet<String>,
    index: Option<&MemberIndex>,
) -> (Plan, Vec<Skipped>) {
    // A line whose every declaring importer uses a `catalog:` specifier is catalog-managed even
    // when a sibling line declares the name with a plain range: the sibling can still land, and
    // this line gets its truthful row instead of an eternal resolver conflict.
    let line_is_catalog = |change: &Change| {
        !change.members.is_empty()
            && index.is_some_and(|index| {
                change.members.iter().all(|member| {
                    index
                        .entries_of(&member.path)
                        .get(change.package.name.as_str())
                        .and_then(|entry| entry.specifier.as_deref())
                        .is_some_and(|specifier| specifier.starts_with("catalog:"))
                })
            })
    };
    let mut retained = Vec::with_capacity(plan.changes.len());
    let mut skips = Vec::new();
    for change in &plan.changes {
        let name = change.package.name.as_str();
        if change.direct && (catalog_managed.contains(name) || line_is_catalog(change)) {
            skips.push(catalog_managed_hold(change));
        } else {
            retained.push(change.clone());
        }
    }
    (
        Plan {
            changes: retained,
            ..plan.clone()
        },
        skips,
    )
}

/// The truthful hold for a candidate whose every declaring importer manages it through a pnpm
/// catalog: there is no editable version requirement for cooldown to retarget — the pin lives in
/// `pnpm-workspace.yaml`'s catalog definition, which cooldown does not edit — so the row says so
/// instead of masquerading as a resolver conflict.
fn catalog_managed_hold(change: &Change) -> Skipped {
    Skipped {
        change: change.clone(),
        reason: SkipReason::NotEligible,
        offending: Some(change.package.clone()),
        detail: Some(format!(
            "{} is catalog-managed (a `catalog:` specifier); cooldown does not edit catalog \
             definitions — update the catalog entry in pnpm-workspace.yaml to move it",
            change.package.name
        )),
    }
}

/// The conservative hold for a name the joint resolve must not pin ([`held_splits`]): it is
/// deliberately kept in range instead of pinned, and it must not be advertised as adoptable —
/// `outdated`'s verify reclassifies it blocked.
/// A name planned at several targets is held for that alone, and its row says so: only one target
/// per name — `--major` admitting the higher line — can settle it, so the row must not blame the
/// ranges, which may every one admit each target.
/// Otherwise the detail names the [`SplitHold`] that keeps the ranges from one joint pin: two
/// resolved lines, an exact pin, a range that is not a plain caret or tilde, or a ceiling the
/// target does not cross by a major — never the ranges' mere disagreement, which by itself holds
/// nothing.
/// The reason recorded when the hold was decided (`split_holds`) wins, since only it saw the
/// manifests; the post-resolve index judges a name without one.
/// The row ends with `--rewrite`, which widens the ranges, except for a range whose floor sits
/// above the target, which no widen to that target fixes, and an unreadable manifest, which no
/// widen can rewrite.
/// An exact pin holds as [`SkipReason::PinHeld`], which unlike a range split depends on the
/// target.
/// Holding a downgrade, a manifest pin the lock does not show ends with `fix --downgrade-pinned`
/// instead, the authority that rewrites it; a pin beside another importer's range, which that
/// authority does not release, ends with editing the pin.
fn multi_version_hold(
    change: &Change,
    after_members: &MemberIndex,
    plan: &Plan,
    split_holds: &HashMap<String, SplitHold>,
) -> Skipped {
    let name = change.package.name.as_str();
    let target = change.to.as_str();
    let versions = after_members.resolved_versions_of(name);
    let lines = if versions.len() > 1 {
        format!(
            "declared at multiple versions across the workspace ({})",
            versions.join(", ")
        )
    } else {
        "declared across the workspace".to_string()
    };
    let targets = planned_targets(plan).remove(name).unwrap_or_default();
    // Under `--rewrite` a split is pinned and widened, so a name still held is one the run plans at
    // several targets, and the row follows the rewrite mode rather than the count alone.
    // Should the retained plan ever show a single target for such a name, the list is left out
    // rather than shortened to a misleading one.
    let several_targets = targets.len() > 1 || plan.rewrite == RewriteMode::Always;
    let (skip_reason, reason, action) = if several_targets {
        let listed = if targets.len() > 1 {
            format!(" ({})", targets.into_iter().collect::<Vec<_>>().join(", "))
        } else {
            String::new()
        };
        (
            SkipReason::MultiVersionHeld,
            format!("planned at several targets{listed}, which one joint pin cannot land"),
            "admit one line for every importer (--major) before --rewrite can converge it"
                .to_string(),
        )
    } else {
        let hold = split_holds.get(name).cloned().or_else(|| {
            match after_members.split_verdict(name, target) {
                SplitVerdict::Held(hold) => Some(hold),
                SplitVerdict::Joint | SplitVerdict::CeilingWiden => None,
            }
        });
        let rewrite =
            format!("pass --rewrite to widen every declaring range and converge on {target}");
        let (reason, rewrite_converges) =
            split_hold_reason(hold.as_ref(), after_members, name, target);
        let lock_pin = matches!(
            hold,
            Some(SplitHold::Declaration {
                hold: version::CeilingHold::ExactPin,
                ..
            })
        );
        let manifest_pin = matches!(hold, Some(SplitHold::ManifestPin { .. }));
        // `--rewrite` is an `upgrade` flag, so a downgrade names `fix`'s own authority, and only
        // where it releases the hold: a pin beside another importer's range stays held under it.
        let action = if change.downgrade && manifest_pin {
            "rerun fix with --downgrade-pinned to rewrite the pin, or edit it".to_string()
        } else if change.downgrade && lock_pin {
            "the importers declare it under several ranges, which --downgrade-pinned does not \
             reconcile; edit the pin to move them together"
                .to_string()
        } else if rewrite_converges {
            rewrite
        } else {
            String::new()
        };
        let skip_reason = if lock_pin || manifest_pin {
            SkipReason::PinHeld
        } else {
            SkipReason::MultiVersionHeld
        };
        (skip_reason, reason, action)
    };
    Skipped {
        change: change.clone(),
        reason: skip_reason,
        offending: None,
        detail: Some(if action.is_empty() {
            format!("{lines} and {reason}; each importer is kept on its own line")
        } else {
            format!("{lines} and {reason}; each importer is kept on its own line — {action}")
        }),
    }
}

/// The held verdict for a candidate the joint resolve left short of its target: a
/// mutually-exclusive peer won, so the row names the sibling whose peer choice excluded it (the
/// candidate itself absent a unique blocker).
/// The resolve succeeded, so this is a graph ceiling, never a rejection.
/// For an attempted transitive advance ([`Shortfall::advanced`]) the unattributed message hides
/// the real cause — whether the qualified override never matched (an exact or sub-line dependent
/// range, or a dependent that moved past its parent selector) or the override-free settlement
/// reverted the pin, the target sits outside some dependent's declared range — so the detail says
/// that instead.
/// A copy's own edges name where it settled and who kept it there; the name-level reading is the
/// fallback for a change no edge records.
fn graph_ceiling_hold<L: NodeLock>(
    change: &Change,
    after_content: &str,
    shortfall: &Shortfall,
) -> Result<Skipped> {
    let name = change.package.name.as_str();
    // The dependent the copy's own edges left behind is the blocker when they name one; another
    // copy of the name can have other dependents.
    let offender = shortfall
        .holder
        .clone()
        .or_else(|| peer_conflict_blocker(after_content, name))
        .unwrap_or_else(|| name.to_string());
    let detail = if shortfall.advanced {
        // The settlement may have re-resolved the copy to a different in-range version than
        // the pre-apply one; the row names where the graph actually settled, since a stale
        // `from` would contradict the collateral row that shows the real landing.
        // The copy's own edges say where it settled; the name's versions on the copy's major line
        // are the fallback, which another copy on that line could answer instead.
        // An unparsable settlement lock fails the verdict instead of silently naming the
        // pre-apply version; only a name genuinely absent from a parsable lock falls back.
        let settled = match &shortfall.settled {
            Some(settled) => settled.clone(),
            None => resolved_version_lines::<L>(after_content)?
                .remove(name)
                .and_then(|versions| {
                    let line = version::major_key(change.from.as_str()).0;
                    versions
                        .into_iter()
                        .find(|version| version::major_key(version).0 == line)
                })
                .unwrap_or_else(|| change.from.as_str().to_string()),
        };
        Some(format!(
            "the transitive advance did not land: a dependent's declared range holds it at {settled}"
        ))
    } else {
        None
    };
    Ok(Skipped {
        change: change.clone(),
        reason: SkipReason::GraphCeilingHeld,
        offending: Some(PackageId::new(L::ID, offender, Some(NPM.to_string()))),
        detail,
    })
}

/// Every registry-resolved version line per name in the lock — the multiset the per-candidate
/// advance verdicts are judged against, where the report's newest-copy projection would collapse
/// duplicate copies.
///
/// The strict parse failure propagates instead of defaulting to an empty multiset: an empty
/// default would silently judge every name single-line, letting an advance verdict pass on a
/// corrupted lock (see [`locked_versions`] for the same fail-closed contract).
fn resolved_version_lines<L: NodeLock>(content: &str) -> Result<HashMap<String, BTreeSet<String>>> {
    Ok(registry_version_lines(&L::parse(content)?))
}

/// The name of the file pnpm records its lockfile verifications in, inside its cache directory.
const VERIFICATION_RECORDS: &str = "lockfile-verified.jsonl";

/// What `sync` judges the exact exemptions by ([`NpmTool::sync_exemptions`]).
struct SyncExemptions<'a> {
    /// The locked versions cooldown admits, with their ages: every one whose verdict a decision
    /// here reads ([`ToolWrite::sync_admission_scope`]).
    admitted: &'a [cooldown_core::AdmittedVersion],
    /// The admitted versions to exempt exactly.
    grants: Vec<&'a cooldown_core::AdmittedVersion>,
    /// Every version the lock holds, read once an exact entry or a grant needs it.
    locked: crate::admissions::VersionLines,
    /// The locked versions of proven origin, read once a locked exact entry or a grant needs
    /// them.
    proven: crate::admissions::VersionLines,
    /// The window the bare manager applies.
    floor: Option<crate::admissions::NativeFloor>,
}

impl SyncExemptions<'_> {
    /// The grants, by package name.
    fn granted(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut granted = BTreeMap::<String, BTreeSet<String>>::new();
        for version in &self.grants {
            granted
                .entry(version.name.clone())
                .or_default()
                .insert(version.version.to_string());
        }
        granted
    }

    /// The evidence that lets an existing exact entry go, mirroring cooldown's verdicts.
    fn evidence(&self) -> crate::admissions::ExemptionEvidence<'_> {
        crate::admissions::ExemptionEvidence {
            locked: &self.locked,
            mirrored: Some(crate::admissions::MirroredVerdicts {
                proven: &self.proven,
                admitted: self.admitted,
                floor: self.floor,
            }),
        }
    }
}

/// A refusal of young versions one frozen verification reported.
struct NativeAgeReport {
    /// The versions it names.
    refusal: MinimumAgeRefusal,
    /// pnpm's own report, unredacted.
    detail: String,
    /// The failed run itself, which stands as the verdict when the report omits entries.
    failure: CoreError,
}

/// Removes pnpm's lockfile verification records from `cache_dir`, so the next verification there
/// trusts none of them; a directory without records is left as it is.
///
/// # Errors
///
/// Returns [`CoreError::Filesystem`] when the records exist but cannot be removed.
fn clear_verification_records(cache_dir: &Utf8Path) -> Result<()> {
    let records = cache_dir.join(VERIFICATION_RECORDS);
    match std::fs::remove_file(&records) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(CoreError::Filesystem(format!("{records}: {error}"))),
    }
}

/// The UTF-8 path of the temporary directory `dir`.
fn utf8_dir(dir: &tempfile::TempDir) -> Result<Utf8PathBuf> {
    Utf8PathBuf::from_path_buf(dir.path().to_owned()).map_err(|path| {
        CoreError::PathEncoding(format!(
            "verification cache is not valid UTF-8: {}",
            path.display()
        ))
    })
}

/// The text of the write-set file at `path` as `snapshot` holds it, or `None` when it was absent.
fn snapshot_text(snapshot: &ProjectMutationState, path: &Utf8Path) -> Result<Option<String>> {
    let file = snapshot
        .files()
        .iter()
        .find(|file| file.path() == path)
        .ok_or_else(|| CoreError::System(format!("the mutation journal does not hold {path}")))?;
    file.contents()
        .map(|contents| {
            String::from_utf8(contents.to_vec())
                .map_err(|error| CoreError::Parse(format!("{path}: {error}")))
        })
        .transpose()
}

/// Every registry-resolved version line per name among parsed lock `entries`.
fn registry_version_lines(entries: &[NameVersion]) -> HashMap<String, BTreeSet<String>> {
    let mut lines: HashMap<String, BTreeSet<String>> = HashMap::new();
    for NameVersion { name, version, .. } in entries {
        if version.contains(':') {
            continue;
        }
        lines
            .entry(name.clone())
            .or_default()
            .insert(version.clone());
    }
    lines
}

/// The plan's direct exact pins re-keyed for the override engine: each name gains its target's
/// major-line qualifier (`semver` pinned to `7.7.3` becomes `semver@^7.0.0`).
/// An unqualified `name: target` override captures *every* same-name request in the graph, so an
/// undeclared copy on another major would be silently collapsed onto the direct target — and the
/// newest-copy report projection would never show it.
/// Qualified to the target's line, the override addresses the requests on the line the plan
/// steers (after widening, the declaring importer's range lives on that line) while a foreign line
/// keeps its own resolution.
/// The qualifier scopes by range, not by importer: pnpm overrides a request whose range intersects
/// the key in an importer the run excludes too, a move the settled-lock guard reports
/// ([`report_excluded_moves`]) or, for an exact manifest pin, refuses ([`ProtectedPins`]).
/// A target with no parsable major keeps the unqualified key: better a broad pin than a repair that
/// cannot steer its own candidate.
fn qualified_direct_override_pins(exact_pins: Vec<(String, String)>) -> Vec<(String, String)> {
    exact_pins
        .into_iter()
        .map(|(name, target)| {
            let key = match major_line_qualifier(&target) {
                Some(qualifier) => format!("{name}@{qualifier}"),
                None => name,
            };
            (key, target)
        })
        .collect()
}

/// The caret range covering `version`'s own major line (`3.4.8` → `^3.0.0`, `0.11.14` → `^0.11.0`)
/// — the qualifier that scopes a transitive override to the line being advanced. `None` when the
/// major cannot be parsed: with nothing safe to scope the override to, the candidate is left
/// unpinned rather than force-pinned graph-wide.
fn major_line_qualifier(version: &str) -> Option<String> {
    let key = version::major_key(version).0;
    if key.is_empty() {
        return None;
    }
    Some(if key.contains('.') {
        format!("^{key}.0")
    } else {
        format!("^{key}.0.0")
    })
}

fn minimum_age_lock_rejected(error: &CoreError) -> bool {
    matches!(
        error,
        CoreError::Tool { stderr, .. }
            if stderr.contains("[ERR_PNPM_MINIMUM_RELEASE_AGE_VIOLATION]")
    )
}

/// Keeps a failed repair out of resilient apply's candidate-conflict isolation.
///
/// The retry already grants every known starting violation a narrow exemption.
/// Seeing the same preflight error again means the repair mechanism itself failed, not that one
/// planned version is unsatisfiable.
fn propagate_repeated_minimum_age_rejection(error: CoreError) -> CoreError {
    if minimum_age_lock_rejected(&error) {
        CoreError::System(format!(
            "pnpm minimum-release-age repair did not clear the starting-lock violation: {error}"
        ))
    } else {
        error
    }
}

/// The exclusion list the repair and settlement installs pass: the configured rules, in order,
/// granting every version the repair lands ([`minimum_age_repair_versions`]).
///
/// A targeted package's rejected starting pin is withheld from its exact first-match rule: allowing
/// it would let the settlement resolve float back to it after the temporary override is removed.
/// A package whose first-match rule exempts every version keeps that exemption, since pnpm cannot
/// express every version but one ([`crate::exclusions::set_exact_permission`]).
fn minimum_age_repair_exclusions(plan: &Plan, configured_exclusions: Vec<String>) -> Vec<String> {
    let mut exclusions = configured_exclusions;
    for (name, granted) in minimum_age_repair_versions(plan) {
        let withheld: BTreeSet<String> = plan
            .baseline_violations
            .iter()
            .filter(|violation| {
                violation.package.name == name && moves_violating_copy(plan, violation)
            })
            .filter_map(|violation| crate::exclusions::version_identity(violation.version.as_str()))
            .collect();
        crate::exclusions::set_exact_permission(&mut exclusions, &name, &withheld, &granted);
    }
    exclusions
}

/// Whether a planned change moves the copy at `violation`'s version.
/// Another copy of the same name stays where it is, so it keeps its permission.
fn moves_violating_copy(plan: &Plan, violation: &cooldown_core::BaselineViolation) -> bool {
    plan.changes.iter().any(|change| {
        change.package.name == violation.package.name && change.from == violation.version
    })
}

fn minimum_age_repair_versions(plan: &Plan) -> BTreeMap<String, BTreeSet<String>> {
    let mut exact_versions = BTreeMap::<String, BTreeSet<String>>::new();
    for violation in plan
        .baseline_violations
        .iter()
        .filter(|violation| !moves_violating_copy(plan, violation))
    {
        exact_versions
            .entry(violation.package.name.clone())
            .or_default()
            .insert(violation.version.to_string());
    }
    for change in &plan.changes {
        exact_versions
            .entry(change.package.name.clone())
            .or_default()
            .insert(change.to.to_string());
    }
    exact_versions
}

/// The post-resolve lock inconsistency, but only when this resolve introduced it.
///
/// A mismatch already present in the pre-apply lock (e.g. a pnpm `overrides` entry that legally pins
/// a direct dependency outside its declared range — `--frozen-lockfile` accepts that via the lock's
/// `overrides:` section, which the cheap check does not read) must not fail apply: every recovery
/// trial would fail identically and the run would misreport all candidates as held.
/// The before/after gate also absorbs any divergence of the check from node-semver: whatever the
/// check misjudges, it misjudges identically on both sides.
fn new_lock_inconsistency<L: NodeLock>(before: Option<&str>, after: &str) -> Option<String> {
    let detail = L::lock_consistency_error(after)?;
    before
        .is_none_or(|content| L::lock_consistency_error(content).is_none())
        .then_some(detail)
}

/// Why a range-held name stays off the joint pin, phrased for its hold row, and whether
/// `--rewrite` converges it.
fn split_hold_reason(
    hold: Option<&SplitHold>,
    after_members: &MemberIndex,
    name: &str,
    target: &str,
) -> (String, bool) {
    use crate::version::CeilingHold;
    let reason = match hold {
        Some(SplitHold::SeveralLines { ranges, .. }) => {
            let proven = ranges
                .iter()
                .all(|range| version::range_match(range, target) == version::RangeMatch::Excludes);
            let listed = ranges.join(", ");
            if proven {
                let verb = if ranges.len() == 1 {
                    "excludes"
                } else {
                    "exclude"
                };
                format!("{listed} {verb} {target}")
            } else {
                format!("not every declared range is proven to admit {target} ({listed})")
            }
        }
        Some(SplitHold::Unresolved) => {
            format!("the lock resolves none of its declarations, so {target} cannot be judged")
        }
        Some(SplitHold::NoRange) => format!("no plain range to judge against {target}"),
        Some(SplitHold::ManifestUnavailable { manifest }) => {
            return (
                format!(
                    "{manifest} could not be read to confirm that every declaration may widen to \
                     {target}; restore or repair it"
                ),
                false,
            );
        }
        Some(SplitHold::ManifestPin { range }) => {
            format!("the exact pin {range} excludes {target}")
        }
        Some(SplitHold::Declaration { range, hold }) => match hold {
            CeilingHold::ExactPin => format!("the exact pin {range} excludes {target}"),
            CeilingHold::NotPlain => {
                format!("{range} is not a plain caret or tilde range --major may widen to {target}")
            }
            CeilingHold::WithinLine => format!(
                "{range} excludes {target} within its own major line, which --major does not widen"
            ),
            CeilingHold::BelowFloor => {
                return (format!("{range} sets a floor above {target}"), false);
            }
        },
        None => format!(
            "not every declared range admits {target} ({})",
            after_members.declared_specifiers_of(name).join(", ")
        ),
    };
    (reason, true)
}

/// The planned names the whole-graph resolve must not exact-pin, with why each is held.
pub(crate) struct HeldSplits {
    /// Every held name.
    pub(crate) names: HashSet<String>,
    /// Why each name held by its declared ranges is held, where the reason is known.
    /// A name held for several planned targets has no entry.
    pub(crate) reasons: HashMap<String, SplitHold>,
}

/// The planned names the whole-graph resolve must NOT exact-pin: those whose workspace declarations
/// split under the planned target ([`MemberIndex::split_verdict`]) — exact-pinning would drag some
/// importer off its own declared range — unlike everything else, which is exact-pinned.
/// A name with several planned targets splits when any of them does.
///
/// `--rewrite` ([`RewriteMode::Always`]) is the explicit opt-in to rewriting declared constraints,
/// which is exactly what converging a split needs, so under it a split name is pinned after all and
/// every declaring member's range widened to admit the target (`prepare_whole_graph_inputs`) — a
/// half-finished migration (`^2.6.0` beside `^3.6.0`) converges on one line instead of being
/// preserved forever.
/// A name planned at *several* targets (a `^22` line and a `^25` line each advancing within itself
/// when `--major` is off) is held whatever its ranges say and under either rewrite mode: one joint
/// `pnpm update` cannot pin one name to two versions.
/// Judged by the ranges alone, a single permissive range (`>=22`) admitting both targets would put
/// two pins of one name into one update, land a version nobody planned, and report the planned one.
/// Its row says what would converge it.
///
/// A name whose differently spelled ranges only need the cross-major ceiling widen
/// ([`SplitVerdict::CeilingWiden`]) is pinned like a lone declaration once every install-field
/// range in its declaring members' manifests under `root` agrees.
/// The lock records one specifier per importer, so a second install field (an exact pin under
/// `devDependencies` beside a caret under `dependencies`) is visible only there, and the widen
/// would rewrite it too.
/// Without a `root`, or with a declaring manifest that cannot be read, the name stays held.
///
/// Only declared (direct) changes decide a split.
/// A transitive change is never exact-pinned through an importer: its own advance verdict
/// ([`TransitiveAdvance`]) either scopes it to its major line or holds it, and holds it whenever an
/// importer declares the name.
/// Counting its target, or judging it against the importers' ranges, would let an undeclared copy
/// on another line hold a declared change that lands on its own.
///
/// A name one joint pin lands outright ([`SplitVerdict::Joint`]) is held all the same when one of
/// its declaring manifests pins it exactly, in any install field, to a version excluding the target
/// ([`manifest::excluding_exact_pin`]), since the Auto widen would rewrite that pin.
/// Only the plan's authority to rewrite pins releases it, for a downgrade ([`holds_exact_pins`]).
/// Without a `root` no manifest can show such a pin, so the name is pinned.
/// A declaring manifest that cannot be read holds it.
///
/// Judged over the pre-apply `content` with the plan's excluded importers left out
/// ([`NodeLock::member_sources_excluding`]): an importer the run excludes is not cooldown's to
/// move, so its declaration cannot veto an update in an included one.
/// Derived from per-importer declarations, NOT the full resolved package set: a direct dependency
/// that merely shares a name with a transitive copy resolved at another version is single-declared,
/// so it stays exact-pinned — its per-package window and any out-of-range widen are honored.
/// Counting the whole resolved graph instead would misclassify such a dep and float it, dropping
/// the widen so a cross-major/out-of-range target can never land.
/// A missing lock has no declarations, so nothing splits by range; a name planned at several
/// targets is held all the same, since that hold needs no lock to be true.
pub(crate) fn held_splits<L: NodeLock>(
    root: Option<&Utf8Path>,
    content: Option<&str>,
    plan: &Plan,
) -> HeldSplits {
    let index = content.map(|content| L::member_sources_excluding(content, &excluded_paths(plan)));
    let targets = planned_targets(plan);
    let mut splits = HeldSplits {
        names: HashSet::new(),
        reasons: HashMap::new(),
    };
    for change in plan.changes.iter().filter(|change| change.direct) {
        let name = change.package.name.as_str();
        let target = change.to.as_str();
        if targets.get(name).is_some_and(|targets| targets.len() > 1) {
            splits.names.insert(name.to_string());
            continue;
        }
        let Some(index) = index.as_ref().filter(|_| plan.rewrite == RewriteMode::Auto) else {
            continue;
        };
        let hold = match index.split_verdict(name, target) {
            // The lock records one specifier per importer, so an exact pin in a second install
            // field is visible only in the manifest, where the widen would rewrite it.
            SplitVerdict::Joint if !holds_exact_pins(change, plan.rewrite, plan.rewrite_pins) => {
                continue;
            }
            SplitVerdict::Joint => match root.and_then(|root| manifest_pin_hold(root, change)) {
                None => continue,
                hold => hold,
            },
            SplitVerdict::Held(hold) => Some(hold),
            SplitVerdict::CeilingWiden => match root {
                Some(root) => match manifest_ceiling_hold(root, change) {
                    None => continue,
                    hold => hold,
                },
                None => None,
            },
        };
        splits.names.insert(name.to_string());
        if let Some(hold) = hold {
            splits.reasons.insert(name.to_string(), hold);
        }
    }
    splits
}

/// The first install-field range in `change`'s declaring manifests that the cross-major ceiling
/// widen cannot carry to its target, or the manifest that could not be read to tell.
fn manifest_ceiling_hold(root: &Utf8Path, change: &Change) -> Option<SplitHold> {
    let mut ranges = Vec::new();
    for rel in manifest::manifest_rels(&change.members) {
        match manifest::install_ranges(&root.join(&rel), &change.package.name) {
            Ok(found) => ranges.extend(found),
            Err(_) => {
                return Some(SplitHold::ManifestUnavailable {
                    manifest: manifest::display_rel(&rel),
                });
            }
        }
    }
    SplitHold::first_declaration_hold(ranges.iter().map(String::as_str), change.to.as_str())
}

/// The exact install-field pin in `change`'s declaring manifests that excludes its target, or the
/// manifest that could not be read to tell; a missing manifest pins nothing.
fn manifest_pin_hold(root: &Utf8Path, change: &Change) -> Option<SplitHold> {
    match manifest::excluding_exact_pin(
        root,
        &change.members,
        &change.package.name,
        change.to.as_str(),
    ) {
        Ok(pin) => pin.map(|manifest::ExcludingPin { range, .. }| SplitHold::ManifestPin { range }),
        Err(manifest::UnreadableManifest { manifest, .. }) => {
            Some(SplitHold::ManifestUnavailable { manifest })
        }
    }
}

/// Every distinct target the plan's direct changes name per package, ascending — several when the
/// declared lines of a split name each advance within themselves.
/// Transitive targets are left out; see [`held_splits`].
fn planned_targets(plan: &Plan) -> HashMap<&str, BTreeSet<&str>> {
    let mut targets: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    for change in plan.changes.iter().filter(|change| change.direct) {
        targets
            .entry(change.package.name.as_str())
            .or_default()
            .insert(change.to.as_str());
    }
    targets
}

/// Why the verified resolve loop drops one active candidate for the next round.
enum Rejection {
    /// A proven peer contract uniquely blames it.
    Peer(crate::peers::PeerRejection),
    /// Its pin missed its exact target in some of its importers.
    Missed(MissedLanding),
}

#[async_trait]
impl<L: NodeLock> ToolWrite for NpmTool<L> {
    fn mutation_tool(&self) -> ToolId {
        L::ID
    }

    /// The change that moves a release away from the version an exact patch key names, when the
    /// resolve failed because that patch went unused and one change alone does so.
    fn named_culprit(&self, error: &CoreError, changes: &[Change]) -> Option<usize> {
        let CoreError::Tool { stderr, .. } = error else {
            return None;
        };
        let unused = L::unused_patch_releases(stderr);
        let mut named = changes.iter().enumerate().filter(|(_, change)| {
            unused.iter().any(|release| {
                release.name == change.package.name && release.version == change.from
            })
        });
        match (named.next(), named.next()) {
            (Some((position, _)), None) => Some(position),
            _ => None,
        }
    }

    fn guards_duplicate_copies(&self) -> bool {
        L::supports_whole_graph_resolve()
    }

    fn supports_transitive_advance(&self) -> bool {
        L::SUPPORTS_TRANSITIVE_ADVANCE
    }

    fn widens_declared_bounds(&self) -> bool {
        // Each landing widens the declaring ranges under `RewriteMode::Always`.
        true
    }

    fn repins_exact_pins(&self) -> bool {
        // A landing rewrites an exact pin for a downgrade `Plan::rewrite_pins` authorizes.
        true
    }

    fn target_fallback(&self) -> TargetFallback {
        // A cross-major target is held for reasons the current line escapes (a dependent's peer
        // range, a range split across importers), so the in-line move `--no-major` would take is
        // the alternative worth one more trial.
        TargetFallback::CurrentLine
    }

    fn external_resolve_roots(&self, project: &Project) -> Result<Vec<Utf8PathBuf>> {
        // Declared patch files are in-tree, but their `.patch` basename matches no resolver input.
        Ok(crate::patches::declared_patch_files(&project.root))
    }

    async fn mutation_journal(
        &self,
        project: &Project,
        plan: &Plan,
    ) -> Result<ProjectMutationJournal> {
        journal::<L>(project, plan)
    }

    async fn mutation_baseline(&self, project: &Project, plan: &Plan) -> Result<MutationBaseline> {
        baseline::<L>(project, plan)
    }

    async fn apply(&self, mutation: &PreparedMutation) -> Result<ApplyReport> {
        let journal = mutation.journal();
        let mut state = journal.state_for(journal)?;
        self.apply_with_runner(mutation, &self.cmd, &mut state)
            .await
    }

    /// The postimage is the state the apply carried from the prepared journal's preimage, never a
    /// capture of the project, so a file someone else changed meanwhile is never taken for the
    /// apply's own.
    async fn apply_with_observer(
        &self,
        mutation: &PreparedMutation,
        _observer: &dyn ApplyObserver,
    ) -> Result<ApplyAttempt> {
        let journal = mutation.journal();
        let mut state = journal.state_for(journal)?;
        let report = self
            .apply_with_runner(mutation, &self.cmd, &mut state)
            .await;
        mutation.finished_attempt(report, &state)
    }

    async fn build(&self, project: &Project) -> Result<VerifyReport> {
        let before =
            absolute_cutoff_from_project(project.exclude_newer.as_deref(), jiff::Timestamp::now());
        self.cmd
            .verify(
                &project.root,
                &L::build_args(before.as_deref()),
                "install succeeded",
            )
            .await
    }

    async fn refresh_lock(
        &self,
        project: &Project,
        state: Option<&mut ProjectMutationState>,
    ) -> Result<Option<LockVerifyReport>> {
        let window_minutes =
            window_minutes_from_cutoff(project.exclude_newer.as_deref(), jiff::Timestamp::now());
        let Some(args) = L::refresh_lock_args(window_minutes) else {
            return Ok(None);
        };
        // A refresh the package manager rejects is a tool failure, not a stale lock: it proves
        // nothing about the lock, so it must not be waved through with `--allow-stale-lock`.
        let refresh = self.cmd.run(&project.root, &args);
        ProjectMutationState::run_tracked(state, &[Utf8Path::new(L::LOCKFILE)], refresh).await?;
        Ok(Some(LockVerifyReport {
            status: LockStatus::Current,
            detail: format!("{} refreshed", L::LOCKFILE),
        }))
    }

    fn supports_lock_refresh(&self) -> bool {
        L::supports_lock_refresh()
    }

    fn lock_reporting(&self) -> LockReporting {
        if L::PAIRS_LOCK_MOVES {
            LockReporting::Paired { lock: L::LOCKFILE }
        } else {
            LockReporting::Unpaired { lock: L::LOCKFILE }
        }
    }

    fn compare_lock(
        &self,
        _project: &Project,
        before: &FileImages,
        after: &FileImages,
    ) -> Result<LockComparison> {
        let lock = Utf8Path::new(L::LOCKFILE);
        let (Some(before_lock), Some(after_lock)) = (before.get(lock), after.get(lock)) else {
            return Ok(LockComparison::default());
        };
        // A lock captured absent records no release, as an empty one does.
        let text = |bytes| match bytes {
            Some(bytes) => std::str::from_utf8(bytes)
                .map_err(|err| CoreError::LockUnreadable(format!("{}: {err}", L::LOCKFILE))),
            None => Ok(""),
        };
        L::compare_lock(
            text(before_lock.as_deref())?,
            text(after_lock.as_deref())?,
            after,
        )
    }

    fn locks_advisory_release(
        &self,
        image: &FileImages,
        name: &str,
        version: &Version,
    ) -> Option<bool> {
        let bytes = image.get(Utf8Path::new(L::LOCKFILE))?.as_deref()?;
        L::locks_advisory_release(std::str::from_utf8(bytes).ok()?, name, version.as_str())
    }

    fn successful_apply_proves_lock_current(&self) -> bool {
        true
    }

    fn sync_scope(&self) -> SyncScope {
        // Only pnpm has a native min-age file, so only pnpm is project-scoped; the others sync nothing.
        if L::NATIVE_MIN_AGE_FILE.is_some() {
            SyncScope::Project
        } else {
            SyncScope::None
        }
    }

    /// Every package is an `npm` package to cooldown's policy, including one a scoped or private
    /// registry serves.
    fn policy_registry(&self) -> Option<&'static str> {
        Some(NPM)
    }

    fn requires_sync_admission_evaluation(&self, _project: &Project) -> bool {
        L::NATIVE_MIN_AGE_FILE.is_some()
    }

    /// Bounds the evaluation to the versions cooldown may admit while young under the window
    /// `policy` writes, and to the packages the file's exact entries name, whose verdicts the
    /// shared drop rule looks up (`ExemptionEvidence::drops`).
    ///
    /// The window bounds every other use of a verdict only while pnpm's effective window is no
    /// stricter than it: grants age against the stricter of the two, and the override warning
    /// after the write against pnpm's effective window.
    /// The writer asks pnpm's window again for both, so it checks the bound there
    /// (`ResolvedPolicy::admission_bound`) and judges no exact entry once pnpm's window has grown
    /// past it.
    /// Every version is evaluated when the window cannot be written as a positive minute count,
    /// pnpm's window cannot be read or is stricter, or a pnpmfile may set a window pnpm's
    /// configuration queries do not report (`pnpmfile_may_load`).
    async fn sync_admission_scope(
        &self,
        project: &Project,
        policy: &ResolvedPolicy,
    ) -> cooldown_core::SyncAdmissionScope {
        let every = cooldown_core::SyncAdmissionScope::Every;
        let Some(file) = L::NATIVE_MIN_AGE_FILE else {
            return every;
        };
        let Some(minutes) = policy.default_window.as_ref().and_then(window_minutes) else {
            return every;
        };
        let Some(written) = crate::admissions::NativeFloor::new(minutes) else {
            return every;
        };
        match self.native_floor(project).await {
            Ok(effective) if effective.is_none_or(|effective| effective <= written) => {}
            Ok(_) | Err(_) => return every,
        }
        // The probe leaves a failed configuration query out of the cache, so a write that reads
        // the configuration again judges routing by what it reads then.
        let pnpmfile = default_pnpmfile_present(project)
            || self
                .probe_effective_config(&project.root)
                .await
                .is_none_or(|listing| crate::admissions::configures_pnpmfile(&listing));
        if pnpmfile {
            return every;
        }
        let Ok(native) = NativeAge::read(&project.root.join(file)) else {
            return every;
        };
        let packages = native
            .exclusions
            .unwrap_or_default()
            .into_vec()
            .iter()
            .filter_map(|entry| exact_exclusion(entry).map(|(name, _)| name.to_string()))
            .collect();
        cooldown_core::SyncAdmissionScope::Bounded {
            floor: jiff::SignedDuration::from_secs(minutes.saturating_mul(60)),
            packages,
        }
    }

    fn accepts_native_admissions(&self, _project: &Project) -> bool {
        L::NATIVE_MIN_AGE_FILE.is_some()
    }

    async fn assess_native_admissions(
        &self,
        query: NativeAdmissionQuery<'_>,
    ) -> Result<NativeAssessment> {
        let Some(native) = L::NATIVE_MIN_AGE_FILE else {
            return Ok(NativeAssessment::default());
        };
        let NativeAdmissionQuery {
            project,
            pins,
            refused_at_start,
            evaluated_at,
            snapshot,
        } = query;
        let Some(floor) = self.native_floor(project).await? else {
            return Ok(NativeAssessment::default());
        };
        let native = Utf8Path::new(native);
        let native_text = snapshot_text(snapshot, native)?.unwrap_or_default();
        let lock = snapshot_text(snapshot, Utf8Path::new(L::LOCKFILE))?.ok_or_else(|| {
            CoreError::System(format!(
                "the settled graph has no {} to assess",
                L::LOCKFILE
            ))
        })?;
        let entries = L::parse(&lock)?;
        let locked = registry_version_lines(&entries);
        // Without pnpm's routing no origin is proven, so no admitted version is granted; a
        // version pnpm itself refused at the start needs no such proof.
        let proven = self
            .origin_proven_versions(project, &entries)
            .await
            .unwrap_or_default();
        let configured = NativeAge::parse(&native_text, native)?
            .exclusions
            .unwrap_or_default()
            .into_vec();
        let semantics = self.match_semantics(project, &configured).await;
        crate::admissions::assess(crate::admissions::AssessmentInput {
            pins,
            refused_at_start,
            now: evaluated_at,
            evidence: crate::admissions::GrantEvidence {
                floor,
                proven: &proven,
            },
            locked: &locked,
            semantics,
            native: crate::admissions::NativeFile {
                path: native,
                text: &native_text,
            },
        })
    }

    async fn native_gate_refusal(
        &self,
        query: NativeGateQuery<'_>,
        expected: &mut ProjectMutationState,
    ) -> Result<Option<NativeGateRefusal>> {
        if !self.native_gate_may_refuse(query).await? {
            return Ok(None);
        }
        match self
            .verify_native_gate(query.project, &[], expected)
            .await?
        {
            None => Ok(None),
            Some(NativeAgeReport {
                refusal: MinimumAgeRefusal { listed, omitted: 0 },
                detail,
                ..
            }) => Ok(Some(NativeGateRefusal {
                versions: listed,
                detail,
            })),
            // The entries a report leaves out may have failed for another reason, so the run
            // proves no refusal of young versions alone.
            Some(NativeAgeReport { failure, .. }) => Err(failure),
        }
    }

    async fn native_gate_baseline(
        &self,
        query: NativeGateQuery<'_>,
        expected: &mut ProjectMutationState,
    ) -> Result<Option<NativeGateRefusal>> {
        if !self.native_gate_may_refuse(query).await? {
            return Ok(None);
        }
        let project = query.project;
        // Each run names at least one version the runs before it did not, so the lock's own
        // entries bound how many it takes.
        let entries = L::parse(&read_lock::<L>(project)?)?;
        let runs = registry_version_lines(&entries)
            .values()
            .map(BTreeSet::len)
            .sum::<usize>();
        let mut refused = Vec::<cooldown_core::LockedVersion>::new();
        let mut named = HashSet::new();
        let mut first_detail = None;
        let mut excludes = Vec::new();
        for _ in 0..=runs {
            let Some(report) = self
                .verify_native_gate(project, &excludes, expected)
                .await?
            else {
                return Ok(first_detail.map(|detail| NativeGateRefusal {
                    versions: refused,
                    detail,
                }));
            };
            let NativeAgeReport {
                refusal: MinimumAgeRefusal { listed, omitted },
                detail,
                ..
            } = report;
            let before = refused.len();
            for version in listed {
                if named.insert(version.clone()) {
                    refused.push(version);
                }
            }
            if refused.len() == before {
                return Err(CoreError::System(
                    "pnpm refused only versions its command-line minimumReleaseAgeExclude \
                     already exempts, so the versions it refuses in the lock cannot all be named"
                        .to_string(),
                ));
            }
            let detail = first_detail.get_or_insert(detail);
            if omitted == 0 {
                return Ok(Some(NativeGateRefusal {
                    versions: refused,
                    detail: detail.clone(),
                }));
            }
            // pnpm lists the refusals it omitted only once the ones it named are exempt.
            let pins: Vec<(String, String)> = refused
                .iter()
                .map(|version| (version.name.clone(), version.version.to_string()))
                .collect();
            excludes = self.joint_update_exclusions(project, &pins).await?;
        }
        Err(CoreError::System(
            "pnpm kept refusing new versions past every entry of the lock, so the versions it \
             refuses there cannot all be named"
                .to_string(),
        ))
    }

    async fn write_native(
        &self,
        project: &Project,
        policy: &ResolvedPolicy,
        dry_run: bool,
    ) -> Result<SyncReport> {
        let Some(file) = L::NATIVE_MIN_AGE_FILE else {
            return Ok(SyncReport::Unsupported); // npm/yarn/bun have no native cooldown knob
        };
        let path = project.root.join(file);
        // Selectors cooldown could not prove exempt and selectors pnpm would read differently stay
        // out of the native list and are reported on every outcome, including a sync that cannot
        // write the window.
        let selectors = NativeSelectors::partition(&policy.exempt_packages);
        let mut warnings = withheld_selector_warnings(&policy.withheld_exemptions);
        warnings.extend(omitted_selector_warnings(&selectors.omitted));
        let Some(minutes) = policy.default_window.as_ref().and_then(window_minutes) else {
            // pnpm's minimumReleaseAge is a rolling minute count; a freeze date or opt-out can't be
            // expressed, so the window is left as it is.
            // A freeze still gates, so the user learns that a bare pnpm command does not apply it.
            if let Some(cooldown_core::WindowSpec::Freeze(cutoff)) = &policy.default_window {
                warnings.push(Diagnostic::new(
                    DiagnosticKind::Config,
                    format!(
                        "the default window is a freeze at {cutoff}, which pnpm's rolling \
                         minimumReleaseAge cannot express, so sync leaves minimumReleaseAge as it \
                         is"
                    ),
                ));
            }
            // The window may still be active, so a selector the policy no longer grants loses its
            // entry.
            // An existing key always survives as at least `[]`; only a withheld or omitted
            // selector calls for adding one, since the written selectors are not added here.
            let empty = if policy.withheld_exemptions.is_empty() && selectors.omitted.is_empty() {
                EmptyList::IfPresent
            } else {
                EmptyList::Explicit
            };
            let changed = prune_exclusions(&path, &selectors.written, empty, dry_run)?;
            return Ok(if changed {
                SyncReport::Written { path, warnings }
            } else {
                SyncReport::Unchanged { path, warnings }
            });
        };
        // Policy-exempt names and admitted young versions must also pass pnpm's rolling age gate.
        let existing: Vec<String> = NativeAge::read(&path)?
            .exclusions
            .unwrap_or_default()
            .into_vec()
            .into_iter()
            .filter(|entry| exact_exclusion(entry).is_some())
            .collect();
        let exemptions = self
            .sync_exemptions(project, minutes, policy, &existing, &mut warnings)
            .await?;
        let complete = exemptions.is_some();
        // Without complete evidence, whether admissions, pnpm's window or its routing, every
        // exact entry pnpm still reads is kept as written, even for missing pins, while the
        // policy globs and the default window are still synchronized.
        let listed: Vec<String> = selectors.written.iter().chain(&existing).cloned().collect();
        let semantics = self.match_semantics(project, &listed).await;
        let exclusions = crate::admissions::synced_rules(
            &selectors.written,
            &existing,
            semantics,
            exemptions.as_ref().map(SyncExemptions::evidence).as_ref(),
            &exemptions
                .as_ref()
                .map(SyncExemptions::granted)
                .unwrap_or_default(),
        );
        // An emptied list stays as an explicit `[]` wherever the key exists, since removing it
        // would expose the exclusions pnpm inherits from user or global configuration.
        // A policy without selectors leaves an absent key absent, while a policy whose selectors
        // were all withheld or omitted adds the explicit empty list, which masks the inherited
        // exclusions just as a non-empty list does.
        let empty = if policy.exempt_packages.is_empty() && policy.withheld_exemptions.is_empty() {
            EmptyList::IfPresent
        } else {
            EmptyList::Explicit
        };
        // Both edits are rendered and verified in memory, each against the document before it,
        // so the file is written once, and not at all when either is refused.
        let original = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(CoreError::Filesystem(format!("{path}: {error}"))),
        };
        let windowed =
            render_yaml_scalar(&original, &path, "minimumReleaseAge", &minutes.to_string())?
                .unwrap_or_else(|| original.clone());
        let rendered = render_yaml_block_list(
            &windowed,
            &path,
            "minimumReleaseAgeExclude",
            &exclusions,
            empty,
        )?
        .unwrap_or(windowed);
        let changed = rendered != original;
        if changed && !dry_run {
            crate::native::write_settings(&path, &rendered)?;
        }
        let files = FileGates::parse(&original, &rendered, changed && dry_run, &path)?;
        let judge_admissions = complete && !dry_run;
        warnings.extend(
            self.effective_gate_warnings(
                project,
                &files,
                minutes,
                &exclusions,
                policy,
                judge_admissions,
            )
            .await,
        );
        Ok(if changed {
            SyncReport::Written { path, warnings }
        } else {
            SyncReport::Unchanged { path, warnings }
        })
    }
}

/// The settings file as sync writes it, and as it is now when a pending write leaves pnpm
/// reading the current file, in a dry run that would change it.
struct FileGates {
    written: NativeAge,
    current: Option<NativeAge>,
}

impl FileGates {
    /// Reads the `rendered` text sync writes to the file at `path`, and its `original` text only
    /// when the write is `pending`.
    fn parse(original: &str, rendered: &str, pending: bool, path: &Utf8Path) -> Result<Self> {
        Ok(FileGates {
            written: NativeAge::parse(rendered, path)?,
            current: pending
                .then(|| NativeAge::parse(original, path))
                .transpose()?,
        })
    }

    /// The file pnpm reads now.
    fn queried(&self) -> &NativeAge {
        self.current.as_ref().unwrap_or(&self.written)
    }
}

/// The warnings for settings outside the settings file that keep bare pnpm here from applying
/// the `minutes` window and the `intended` exclusions sync writes, as the `effective` gate pnpm
/// reports for the [`FileGates::queried`] file shows.
///
/// pnpm 11 lets a variable such as `pnpm_config_minimum_release_age` replace a workspace setting,
/// while pnpm 10 lets the file win, so pnpm's own effective values decide.
/// A window counts as overridden only where pnpm's differs from the one the queried file sets,
/// which holds after the write too, and is then judged against `minutes`.
/// An exclusion list carries past the write when it overrides the queried file's list, or when
/// neither file sets one, so it is inherited either way.
/// A listing without a list where the queried file sets one shows no override, since pnpm would
/// report the file's list at least, and a setting listed unreadably shows none either.
/// A differing list need not exempt other packages, so the warning says only that it differs.
/// `minimumReleaseAgeStrict` is reported whenever pnpm reads it as false, since sync never
/// writes it.
fn override_warnings(
    files: &FileGates,
    minutes: i64,
    intended: &[String],
    effective: &crate::admissions::EffectiveGate,
) -> Vec<Diagnostic> {
    let mut warnings = Vec::new();
    // Before a pending write, pnpm's values describe the current file only.
    let observed = if files.current.is_some() {
        "currently applies"
    } else {
        "applies"
    };
    if let (Some(file), Listed::Set(applied)) = (files.queried().minutes, effective.minutes)
        && applied != file
        && applied != minutes
    {
        let (kind, comparison, effect) = if applied < minutes {
            (
                DiagnosticKind::Config,
                "below",
                "admits releases younger than the cooldown",
            )
        } else {
            (
                DiagnosticKind::StricterNative,
                "above",
                "may refuse versions cooldown admits",
            )
        };
        warnings.push(Diagnostic::new(
            kind,
            format!(
                "pnpm {observed} a minimumReleaseAge of {applied} minutes here, {comparison} the \
                 {minutes} sync writes to pnpm-workspace.yaml, as a setting above the file such \
                 as pnpm_config_minimum_release_age overrides it, so a bare pnpm install {effect}"
            ),
        ));
    }
    let file_sets_list = files.written.exclusions.is_some();
    let rules: &[String] = match &effective.rules {
        Listed::Set(rules) => rules,
        Listed::Unset | Listed::Unreadable => &[],
    };
    let carries = match (&files.queried().exclusions, &effective.rules) {
        (_, Listed::Unreadable) | (Some(_), Listed::Unset) => false,
        (Some(file), Listed::Set(_)) => rules != crate::exclusions::configured_rules(file.clone()),
        (None, _) => !file_sets_list,
    };
    if carries && rules != intended {
        let source = if file_sets_list {
            "as a setting above the file such as pnpm_config_minimum_release_age_exclude \
             overrides it"
        } else {
            "inherited from a setting outside the file such as \
             pnpm_config_minimum_release_age_exclude, since pnpm-workspace.yaml sets no list"
        };
        warnings.push(Diagnostic::new(
            DiagnosticKind::Config,
            format!(
                "pnpm {observed} a minimumReleaseAgeExclude of {rules:?} here, which differs from \
                 the {intended:?} sync intends, {source}, so a bare pnpm install may exempt other \
                 packages than cooldown does"
            ),
        ));
    }
    if effective.relaxed {
        warnings.push(Diagnostic::new(
            DiagnosticKind::Config,
            format!(
                "pnpm {observed} minimumReleaseAgeStrict = false here, so a bare pnpm install \
                 picks a release younger than minimumReleaseAge wherever no mature version \
                 satisfies the request"
            ),
        ));
    }
    warnings
}

/// Whether one of pnpm's default pnpmfiles, `.pnpmfile.mjs` or `.pnpmfile.cjs`, may exist
/// beside `project`'s lock; one that cannot be inspected may.
fn default_pnpmfile_present(project: &Project) -> bool {
    [".pnpmfile.mjs", ".pnpmfile.cjs"].iter().any(|name| {
        !matches!(
            std::fs::symlink_metadata(project.root.join(name)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        )
    })
}

/// One [`DiagnosticKind::StricterNative`] warning per selector cooldown withholds from pnpm's
/// `minimumReleaseAgeExclude` because it cannot prove the selector exempts every release.
fn withheld_selector_warnings(withheld: &[String]) -> Vec<Diagnostic> {
    withheld
        .iter()
        .map(|selector| {
            Diagnostic::new(
                DiagnosticKind::StricterNative,
                format!(
                    "cooldown cannot prove that every release `{selector}` matches is exempt, so \
                     it is not exempted natively"
                ),
            )
        })
        .collect()
}

/// One [`DiagnosticKind::StricterNative`] warning per selector `sync` leaves out of pnpm's
/// `minimumReleaseAgeExclude`, since pnpm's age gate then still governs the packages it exempts.
fn omitted_selector_warnings(omitted: &[String]) -> Vec<Diagnostic> {
    omitted
        .iter()
        .map(|selector| {
            Diagnostic::new(
                DiagnosticKind::StricterNative,
                format!(
                    "selector `{selector}` uses syntax sync does not write to pnpm's \
                     minimumReleaseAgeExclude, so pnpm's minimumReleaseAge applies to its packages \
                     unless another written rule exempts them"
                ),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests;
