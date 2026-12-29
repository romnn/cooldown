//! Network-free conformance tests: drive the `Workspace` use cases against a fake `Tool` with
//! canned data, asserting the universal invariants and the cross-cutting behaviours (the check
//! gate, baseline acknowledgement, and the upgrade trial-rollback that never commits a violating
//! lock).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration-test helpers (including the shared `support` fixtures) and the in-file fake adapter; unwrap/expect/panic on known-good fixtures is the intended immediate test failure (clippy.toml allows all three in tests)"
)]

// Reused only for its temp-dir project fixtures (`Fixture::new` / `Fixture::new_non_git`), so the
// coordination-namespace test below can drive the fake pipeline in both a Git-anchored and a
// genuinely non-Git project root.
mod support;

use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use color_eyre::eyre;
use cooldown::app::{
    AdapterSet, Baseline, CheckStatus, Exit, LockEntry, MemberExcludes, OutdatedStatus, ProjectCtx,
    RunOpts, RunScope, SkippedInfo, UpgradeItem, UpgradeRow, Workspace,
};
use cooldown_core::config::builtin_default_layer;
use cooldown_core::*;
use indoc::indoc;
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::Arc;

const GO: ToolId = ToolId("go");

/// The version-change and edge rows of a report, without the releases its locks gained or lost.
fn changes(rows: &[UpgradeRow]) -> Vec<UpgradeItem> {
    rows.iter()
        .filter_map(UpgradeRow::change)
        .cloned()
        .collect()
}

fn ts(s: &str) -> jiff::Timestamp {
    s.parse().unwrap()
}
fn now() -> jiff::Timestamp {
    ts("2026-06-17T00:00:00Z")
}

fn rel(v: &str, ord: u32, pub_at: Option<&str>, kind: Option<UpdateKind>) -> Release {
    Release {
        version: Version::new(v),
        order: ReleaseOrder(ord.to_be_bytes().to_vec()),
        major: MajorKey(String::new()),
        major_number: v
            .trim_start_matches('v')
            .split('.')
            .next()
            .and_then(|major| major.parse().ok()),
        kind_from_current: kind,
        beyond_declared_bound: false,
        beyond_latest_tag: false,
        needs_rust: None,
        published_at: pub_at.map(ts),
        yanked: false,
        quality: ReleaseQuality::Stable,
    }
}

fn dep(name: &str, current: &str, direct: bool) -> Dependency {
    Dependency {
        package: PackageId::new(GO, name, Some("proxy.example".into())),
        advisory_identity: Some(name.to_string()),
        current: Version::new(current),
        current_quality: ReleaseQuality::Stable,
        direct,
        artifacts: Vec::new(),
        graph_floor: None,
        graph_ceiling: None,
        declared_bound: None,
        members: Vec::new(),
        pinned: false,
        hold_edges: Vec::new(),
    }
}

/// An attributed floor edge for the circular-hold discount tests: `requirer`@`requirer_version`
/// floors the carrying dependency at `bound` via `requirement`.
fn floor_edge(
    requirer: &str,
    requirer_version: &str,
    requirement: &str,
    bound: &str,
) -> GraphHoldEdge {
    GraphHoldEdge {
        requirer: requirer.to_string(),
        requirer_version: Version::new(requirer_version),
        requirement: requirement.to_string(),
        bound: Some(Version::new(bound)),
        kind: GraphHoldKind::Floor,
    }
}

#[derive(Default)]
struct State {
    /// Simulates a re-lock having dragged in a fresh transitive.
    fresh_transitive_present: bool,
    /// Whether `apply` has already mutated the project once.
    apply_attempted: bool,
    /// Number of resolver apply attempts made during this run.
    apply_attempts: usize,
    /// Direct manifest constraints that have no resolved graph entry.
    manifest_constraints: Vec<Dependency>,
    /// Package versions pinned by a successful fake apply, surfaced by the next graph probe.
    applied_versions: HashMap<String, Version>,
    /// Release metadata failure armed only after the forward batch reaches the fake lock.
    fail_releases_after_apply_for: Option<String>,
    /// Make the fake mutate `fake.lock` so rollback can be asserted against real bytes.
    write_lock_on_apply: bool,
    /// Require the mutation lifecycle hook to run before dependency discovery.
    require_recovery_before_read: bool,
    /// Whether the mutation lifecycle hook has run for this project.
    recovery_completed: bool,
    /// Simulate an independent lock edit immediately before a graph-probe failure.
    drift_lock_before_graph_failure: bool,
    /// Delay an armed graph-probe failure until this apply attempt, when configured.
    fail_graph_after_attempt: Option<usize>,
    /// Make an outer two-file rollback restore its first file, then fail on its second file.
    #[cfg(unix)]
    force_partial_restore_failure: bool,
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "test fixture toggles independent failure modes to exercise the workspace invariants"
)]
struct FakeEco {
    direct: Vec<Dependency>,
    transitive: Vec<Dependency>,
    fresh_transitive: Option<Dependency>,
    releases: HashMap<String, Vec<Release>>,
    locked: HashMap<String, Release>,
    inject_fresh_on_apply: bool,
    /// Net version changes the fake reports as having been forced on packages the plan did not name —
    /// the whole-graph re-resolve's collateral. Reflected into the report's `applied` set so the
    /// executor must surface them, mirroring how the uv adapter reports a forced non-candidate move
    /// from the full lock diff (never silent).
    collateral_on_apply: Vec<Change>,
    /// Edge-binding rebinds the fake reports from its apply — simulating the cargo adapter's
    /// edge-policy pass so the app layer's plumbing (report rows, counts) is conformance-tested
    /// without a real `Cargo.lock`.
    edge_rebinds_on_apply: Vec<EdgeRebind>,
    stale_lock: bool,
    fail_graph_after_apply: bool,
    fail_locked_release_after_apply_for: Option<String>,
    stale_lock_after_apply: bool,
    build_fails_after_apply: bool,
    /// A package whose advisory identity the fake's `confirm_advisory_identities` withholds —
    /// simulating an adapter's feed-time veto (npm's effective-registry query), so the
    /// conformance tests can prove the app confirms before identities are queried or matched.
    confirm_strips: Option<String>,
    /// What [`ToolWrite::widens_declared_bounds`] reports; most tests model a writer that does.
    widens_declared_bounds: bool,
    /// What [`ToolWrite::repins_exact_pins`] reports; most tests model a writer that does.
    repins_exact_pins: bool,
    state: Mutex<State>,
    root: Utf8PathBuf,
}

impl FakeEco {
    /// The skip the fake reports for `change` when a marker file under its root names it.
    ///
    /// The `hold-not-eligible` marker lists package names (one per line) the fake refuses to
    /// move, reported as `NotEligible` skips — the catalog-managed / no-editable-requirement
    /// shape the pnpm and npm adapters produce.
    /// The `hold-pin` marker lists package names the fake reports as `PinHeld`: an exact pin the
    /// lock does not show, beside another member's range, which npm's adapter finds only when it
    /// lands the move.
    fn marked_hold(&self, change: &Change) -> Option<Skipped> {
        let marks = |marker: &str| {
            std::fs::read_to_string(self.root.join(marker))
                .is_ok_and(|names| names.lines().any(|name| name == change.package.name))
        };
        if marks("hold-pin") {
            return Some(Skipped {
                change: change.clone(),
                reason: SkipReason::PinHeld,
                offending: None,
                detail: Some(format!(
                    "the exact pin {} in devDependencies of package.json excludes {}",
                    change.from, change.to
                )),
            });
        }
        marks("hold-not-eligible").then(|| Skipped {
            change: change.clone(),
            reason: SkipReason::NotEligible,
            offending: Some(change.package.clone()),
            detail: Some(format!(
                "{} is catalog-managed; update the catalog entry to move it",
                change.package.name
            )),
        })
    }

    fn persist_native_exclusions(&self, project: &Project, plan: &Plan) -> Result<()> {
        if !project.root.join("persist-native-exclusions").exists() {
            return Ok(());
        }
        // Model an adapter's native write inside the same trial as its lock mutation.
        let mut native = String::from(indoc::indoc! {"
            minimumReleaseAge: 10080
            minimumReleaseAgeExclude:
        "});
        for change in &plan.changes {
            writeln!(native, r#"  - "{}@{}""#, change.package.name, change.to)
                .map_err(|err| CoreError::System(err.to_string()))?;
        }
        if let Some(fresh) = self.fresh_transitive.as_ref()
            && self.inject_fresh_on_apply
        {
            writeln!(native, r#"  - "{}@{}""#, fresh.package.name, fresh.current)
                .map_err(|err| CoreError::System(err.to_string()))?;
        }
        std::fs::write(project.root.join("pnpm-workspace.yaml"), native)?;
        Ok(())
    }

    fn project(&self) -> Project {
        Project {
            root: self.root.clone(),
            kind: GO,
            manifest: self.root.join("go.mod"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        }
    }
}

struct FakeMutationStage {
    #[expect(dead_code, reason = "the field keeps the staged test project alive")]
    scratch: tempfile::TempDir,
    source: Project,
    staged: Project,
    preimage: ProjectMutationJournal,
    publish_pending_recovery: bool,
}

#[async_trait]
impl IsolatedMutationStrategy for FakeEco {
    async fn prepare(
        &self,
        source: &Project,
        _coordination: &cooldown_core::fs::ProjectCoordination,
    ) -> Result<Box<dyn IsolatedMutation>> {
        if source.root.join("fail-isolated-staging").exists() {
            return Err(CoreError::Filesystem(
                "injected isolated staging failure".to_string(),
            ));
        }
        let scratch = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(scratch.path().to_owned()).map_err(|path| {
            CoreError::PathEncoding(format!("non-UTF-8 test path: {}", path.display()))
        })?;
        std::fs::copy(source.root.join("Cargo.lock"), root.join("Cargo.lock"))?;
        let preimage =
            ProjectMutationJournal::capture(&source.root, [camino::Utf8Path::new("Cargo.lock")])?;
        let staged = Project {
            root: root.clone(),
            manifest: root.join("go.mod"),
            kind: source.kind,
            exclude_newer: source.exclude_newer.clone(),
            exclude_newer_package: source.exclude_newer_package.clone(),
            generated_members: source.generated_members.clone(),
        };
        Ok(Box::new(FakeMutationStage {
            scratch,
            source: source.clone(),
            staged,
            preimage,
            publish_pending_recovery: source.root.join("publish-pending-recovery").exists(),
        }))
    }
}

#[async_trait]
impl IsolatedMutation for FakeMutationStage {
    fn project(&self) -> &Project {
        &self.staged
    }

    fn accepted_state(&self) -> Result<AcceptedProjectState> {
        let candidate =
            cooldown_core::ProjectMutationState::capture(&self.staged.root, &self.preimage)?;
        AcceptedProjectState::new(
            self.preimage.clone(),
            candidate,
            ProjectInputSnapshot::default(),
        )
    }

    async fn publish(&self, accepted: &AcceptedProjectState) -> Result<AcceptedPublication> {
        accepted.install(&self.source.root)?;
        if self.publish_pending_recovery {
            return Ok(AcceptedPublication::PublishedPendingRecovery {
                warnings: Vec::new(),
                error: CoreError::PendingRecovery(
                    "fake accepted publication retained recovery evidence".to_string(),
                ),
            });
        }
        Ok(AcceptedPublication::Published {
            warnings: Vec::new(),
        })
    }
}

fn apply_versions(
    mut deps: Vec<Dependency>,
    versions: &HashMap<String, Version>,
) -> Vec<Dependency> {
    for dep in &mut deps {
        if let Some(version) = versions.get(&dep.package.name) {
            dep.current = version.clone();
        }
    }
    deps
}

impl FakeEco {
    /// The copy a `second-copy` marker (`<name> <version>`) adds beside the graph's own copy of
    /// that name: no apply moves it, and the paired lock keeps it under `<name>#2`.
    fn second_copy(&self) -> Option<Dependency> {
        let marker = std::fs::read_to_string(self.root.join("second-copy")).ok()?;
        let (name, version) = marker.trim().split_once(' ')?;
        Some(dep(name, version, false))
    }

    /// Whether the root holds a `paired-lock` marker: the fake then keeps its resolved graph in
    /// `fake.lock`, a JSON map from package name to version, and pairs two images of it by name,
    /// as a writer that proves its lock's moves does.
    fn pairs_its_lock(&self) -> bool {
        self.root.join("paired-lock").exists()
    }

    /// Writes the graph `state` resolves to into `fake.lock`, as the paired and unpaired modes keep
    /// it.
    fn write_paired_lock(&self, root: &Utf8Path, state: &State) -> Result<()> {
        let mut graph = apply_versions(
            self.direct
                .iter()
                .chain(&self.transitive)
                .cloned()
                .collect(),
            &state.applied_versions,
        );
        if state.fresh_transitive_present
            && let Some(fresh) = &self.fresh_transitive
        {
            graph.extend(apply_versions(vec![fresh.clone()], &state.applied_versions));
        }
        let mut versions: BTreeMap<String, &str> = graph
            .iter()
            .map(|dep| (dep.package.name.clone(), dep.current.as_str()))
            .collect();
        let second = self.second_copy();
        if let Some(second) = &second {
            versions.insert(
                format!("{}#2", second.package.name),
                second.current.as_str(),
            );
        }
        let bytes =
            serde_json::to_vec(&versions).map_err(|err| CoreError::System(err.to_string()))?;
        std::fs::write(root.join("fake.lock"), bytes)?;
        Ok(())
    }
}

/// Puts `eco` in its paired mode, starting from the graph it reads before any apply.
fn pair_the_lock(eco: &FakeEco) {
    std::fs::write(eco.root.join("paired-lock"), b"").unwrap();
    eco.write_paired_lock(&eco.root, &State::default()).unwrap();
}

#[async_trait]
impl ToolRead for FakeEco {
    /// The packages an `unjudged` marker lists, one `<name> <source>` per line.
    async fn unjudged(&self, _project: &Project) -> Result<Vec<UnjudgedPackage>> {
        let listed = std::fs::read_to_string(self.root.join("unjudged")).unwrap_or_default();
        Ok(listed
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(name, source)| UnjudgedPackage::new(name, None, source))
            .collect())
    }

    /// One declaration per attributed member, as an adapter reading a lock with per-member records
    /// would report it: the range is the caret of the current pin, the resolved version the pin.
    /// The `manifest-only-declarations` marker (`<package> <member name> <member path>` per line)
    /// adds members that declare the package in their manifest alone, with no lock entry — the
    /// shape of a peer pnpm did not auto-install.
    async fn declarations(&self, _project: &Project, name: &str) -> Result<Vec<Declaration>> {
        let mut declarations: Vec<Declaration> = self
            .direct
            .iter()
            .chain(&self.transitive)
            .filter(|dep| dep.package.name == name)
            .flat_map(|dep| {
                dep.members.iter().map(move |member| Declaration {
                    member: member.clone(),
                    range: Some(format!("^{}", dep.current)),
                    resolved: Some(dep.current.to_string()),
                    fields: vec!["dependencies".to_string()],
                })
            })
            .collect();
        let manifest_only = std::fs::read_to_string(self.root.join("manifest-only-declarations"))
            .unwrap_or_default();
        for line in manifest_only.lines() {
            let mut parts = line.split_whitespace();
            if let (Some(package), Some(member), Some(path)) =
                (parts.next(), parts.next(), parts.next())
                && package == name
            {
                declarations.push(Declaration {
                    member: MemberRef {
                        name: member.to_string(),
                        path: path.to_string(),
                    },
                    range: Some("^1.0.0".to_string()),
                    resolved: None,
                    fields: vec!["peerDependencies".to_string()],
                });
            }
        }
        Ok(declarations)
    }

    fn id(&self) -> ToolId {
        GO
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            has_pseudo: true,
            has_incompatible: true,
            // Lets the advisory conformance tests below exercise the feed; inert for every
            // other test because no other test's policy stack enables `[advisories]`.
            advisory_ecosystem: Some("Go"),
            honors_generated_members: false,
            ..Default::default()
        }
    }
    fn project_marker(&self) -> cooldown_core::ProjectMarker {
        cooldown_core::ProjectMarker {
            marker: "fake.lock",
            manifest: "fake.toml",
            alternate_manifests: &[],
            workspace_root: true,
        }
    }
    async fn confirm_advisory_identities(&self, _project: &Project, deps: &mut [Dependency]) {
        if let Some(name) = &self.confirm_strips {
            for dep in deps.iter_mut() {
                if dep.package.name == *name {
                    dep.advisory_identity = None;
                }
            }
        }
    }
    async fn dependencies(&self, p: &Project, scope: DepScope) -> Result<Vec<Dependency>> {
        let state = self.state.lock();
        if state.require_recovery_before_read && !state.recovery_completed {
            return Err(CoreError::System(
                "dependency discovery ran before mutation recovery".to_string(),
            ));
        }
        if scope == DepScope::Graph
            && self.fail_graph_after_apply
            && state.apply_attempted
            && state
                .fail_graph_after_attempt
                .is_none_or(|attempt| state.apply_attempts >= attempt)
        {
            if state.drift_lock_before_graph_failure {
                std::fs::write(p.root.join("fake.lock"), b"external edit")?;
            }
            return Err(CoreError::Transient("post-apply graph probe failed".into()));
        }
        let mut out = apply_versions(self.direct.clone(), &state.applied_versions);
        if scope == DepScope::Graph {
            out.extend(apply_versions(
                self.transitive.clone(),
                &state.applied_versions,
            ));
            if state.fresh_transitive_present
                && let Some(ft) = &self.fresh_transitive
            {
                // Reflect any applied downgrade so an `upgrade` reconcile pass that rolls the
                // floated-up transitive back is visible on the next graph probe.
                out.extend(apply_versions(vec![ft.clone()], &state.applied_versions));
            }
            out.extend(self.second_copy());
        }
        Ok(out)
    }
    async fn manifest_constraints(&self, _p: &Project) -> Result<Vec<Dependency>> {
        let state = self.state.lock();
        Ok(apply_versions(
            state.manifest_constraints.clone(),
            &state.applied_versions,
        ))
    }
    async fn native_policy(&self, _p: &Project) -> Result<Option<NativePolicyLayer>> {
        Ok(None)
    }
    async fn verify_lock_current(&self, p: &Project) -> Result<LockVerifyReport> {
        if p.root.join("fail-final-lock-verification").exists() {
            return Err(CoreError::Transient(
                "injected final lock verification failure".into(),
            ));
        }
        let missing_native_exclusion = if p.root.join("persist-native-exclusions").exists()
            && std::fs::read_to_string(p.root.join("fake.lock"))? == "mutated lock"
        {
            let native = std::fs::read_to_string(p.root.join("pnpm-workspace.yaml"))?;
            self.state
                .lock()
                .applied_versions
                .iter()
                .any(|(name, version)| !native.contains(&format!("{name}@{version}")))
        } else {
            false
        };
        let stale = self.stale_lock
            || missing_native_exclusion
            || (self.stale_lock_after_apply && self.state.lock().apply_attempted);
        Ok(LockVerifyReport {
            status: if stale {
                LockStatus::Stale
            } else {
                LockStatus::Current
            },
            // Like the real adapters, the stale detail names the directory it was probed in.
            detail: if stale {
                format!("fake.lock is stale in {}", p.root)
            } else {
                "tidy".into()
            },
        })
    }
}

#[async_trait]
impl ReleaseFetcher for FakeEco {
    async fn releases(
        &self,
        dep: &Dependency,
        _fetch: &cooldown_core::FetchContext<'_>,
        _candidates: cooldown_core::CandidateScope,
    ) -> Result<Vec<Release>> {
        let fail_after_apply = {
            let state = self.state.lock();
            state.apply_attempted
                && state
                    .fail_releases_after_apply_for
                    .as_deref()
                    .is_some_and(|name| name == dep.package.name)
        };
        if fail_after_apply {
            #[cfg(unix)]
            if self.state.lock().force_partial_restore_failure {
                use std::os::unix::fs::PermissionsExt as _;

                std::fs::set_permissions(
                    self.root.join("blocked"),
                    std::fs::Permissions::from_mode(0o500),
                )?;
            }
            return Err(CoreError::Transient(
                format!("reconcile release probe failed for {}", dep.package.name).into(),
            ));
        }
        let mut releases = self.releases.get(&dep.package.name).cloned();
        // The `later-page` marker names a version that only the full history has.
        if let (Some(releases), Ok(later)) = (
            &mut releases,
            std::fs::read_to_string(self.root.join("later-page")),
        ) {
            releases.retain(|release| release.version.as_str() != later);
        }
        Ok(releases.unwrap_or_default())
    }
    async fn full_history(&self, dep: &Dependency) -> Result<Option<Vec<Release>>> {
        let releases = self.releases.get(&dep.package.name);
        let left_out = self.root.join("later-page").exists();
        Ok(releases.filter(|_| left_out).cloned())
    }
    /// Dates every wanted release at the instant the `older-date` marker holds, and records the
    /// package in `dated-packages`.
    async fn date_older(
        &self,
        dep: &Dependency,
        releases: &mut [Release],
        wanted: &ReleaseFilter<'_>,
        _matured: &ReleaseFilter<'_>,
        _fetch: &cooldown_core::FetchContext<'_>,
    ) -> Result<bool> {
        let Ok(date) = std::fs::read_to_string(self.root.join("older-date")) else {
            return Ok(false);
        };
        for release in releases.iter_mut().filter(|release| wanted(release)) {
            release.published_at = Some(ts(&date));
        }
        let mut dated = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("dated-packages"))?;
        writeln!(dated, "{}", dep.package.name)?;
        Ok(true)
    }
    async fn locked_release(
        &self,
        dep: &Dependency,
        _fetch: &cooldown_core::FetchContext<'_>,
    ) -> Result<Release> {
        let applied = {
            let state = self.state.lock();
            if state.apply_attempted
                && self
                    .fail_locked_release_after_apply_for
                    .as_deref()
                    .is_some_and(|name| name == dep.package.name)
            {
                return Err(CoreError::Transient(
                    format!(
                        "post-apply locked release probe failed for {}",
                        dep.package.name
                    )
                    .into(),
                ));
            }
            state.applied_versions.get(&dep.package.name).cloned()
        };
        if let Some(version) = applied {
            return self
                .releases
                .get(&dep.package.name)
                .and_then(|releases| releases.iter().find(|release| release.version == version))
                .cloned()
                .ok_or_else(|| CoreError::NotFound(dep.package.name.clone()));
        }
        self.locked
            .get(&dep.package.name)
            .cloned()
            .ok_or_else(|| CoreError::NotFound(dep.package.name.clone()))
    }
}

#[async_trait]
impl ToolWrite for FakeEco {
    fn mutation_tool(&self) -> ToolId {
        GO
    }

    /// A preview copies the fake's lock and the lock a `build-writes-lock` marker holds beside
    /// every real tool's inputs, so it starts from the lock the source holds.
    fn resolve_inputs(&self) -> cooldown_core::ResolveInputs {
        static FILENAMES: std::sync::LazyLock<Vec<&'static str>> = std::sync::LazyLock::new(|| {
            [
                cooldown_core::ResolveInputs::FILENAMES,
                &["fake.lock", "build-writes-lock"],
            ]
            .concat()
        });
        cooldown_core::ResolveInputs {
            filenames: std::sync::LazyLock::force(&FILENAMES).as_slice(),
            ..cooldown_core::ResolveInputs::DEFAULT
        }
    }

    fn widens_declared_bounds(&self) -> bool {
        self.widens_declared_bounds
    }

    fn repins_exact_pins(&self) -> bool {
        self.repins_exact_pins
    }

    fn supports_transitive_advance(&self) -> bool {
        // The fake engine applies whatever the plan names, so graph-wide upgrade planning is
        // exercised by default; a `no-transitive-advance` marker file models an engine that
        // cannot pin an undeclared package (the npm/yarn/bun per-package family).
        !self.root.join("no-transitive-advance").exists()
    }

    fn mutation_execution(&self) -> MutationExecution<'_> {
        if self.root.join("use-isolated-mutation").exists() {
            MutationExecution::Isolated(self)
        } else {
            MutationExecution::InPlace
        }
    }

    async fn ensure_no_pending_mutation(&self, _p: &Project) -> Result<()> {
        let state = self.state.lock();
        if state.require_recovery_before_read && !state.recovery_completed {
            return Err(CoreError::StaleLock(
                "pending fake mutation; run `cooldown recover`".to_string(),
            ));
        }
        Ok(())
    }

    async fn recover_pending_mutation(
        &self,
        _p: &Project,
        _coordination: &cooldown_core::fs::ProjectCoordination,
    ) -> Result<MutationRecovery> {
        let mut state = self.state.lock();
        let disposition = if state.require_recovery_before_read && !state.recovery_completed {
            RecoveryDisposition::Restored
        } else {
            RecoveryDisposition::Unchanged
        };
        state.recovery_completed = true;
        // The workspace consumes the adapter, so `recovery_completed` cannot be inspected after a
        // run; the marker file mirrors `build-invoked` as the externally observable record that
        // the recovery hook ran.
        std::fs::write(self.root.join("recovery-invoked"), b"")?;
        Ok(MutationRecovery::settled(disposition))
    }

    /// A fake whose root holds an `edge.snapshot` marker has edge bindings, kept in its lock, so
    /// its snapshot is the lock as it stands.
    async fn lock_edge_snapshot(&self, p: &Project) -> Result<Option<Vec<u8>>> {
        if !p.root.join("edge.snapshot").exists() {
            return Ok(None);
        }
        match std::fs::read(p.root.join("fake.lock")) {
            Ok(contents) => Ok(Some(contents)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Some(Vec::new())),
            Err(error) => Err(error.into()),
        }
    }

    /// A fake whose root holds an `unpaired-lock` marker writes a lock it cannot pair, as the
    /// writers not yet ported to proven moves do, and one in its paired mode proves its lock's
    /// moves; any other edits only what its plans name.
    fn lock_reporting(&self) -> cooldown_core::LockReporting {
        if self.pairs_its_lock() {
            cooldown_core::LockReporting::Paired { lock: "fake.lock" }
        } else if self.root.join("unpaired-lock").exists() {
            cooldown_core::LockReporting::Unpaired { lock: "fake.lock" }
        } else {
            cooldown_core::LockReporting::NoLock
        }
    }

    fn compare_lock(
        &self,
        _project: &Project,
        before: &cooldown_core::FileImages,
        after: &cooldown_core::FileImages,
    ) -> Result<LockComparison> {
        // A `garbled-lock` marker stands for a lock whose parser quotes a credential-bearing
        // source in its error, as a TOML parser quoting a malformed `source` line does.
        if self.root.join("garbled-lock").exists() {
            return Err(CoreError::LockUnreadable(
                r#"invalid source "https://packages.example/bearer-secret/index""#.to_owned(),
            ));
        }
        let read = |images: &cooldown_core::FileImages| -> Result<BTreeMap<String, String>> {
            let image = images
                .get(Utf8Path::new("fake.lock"))
                .and_then(Option::as_deref);
            image.map_or_else(
                || Ok(BTreeMap::new()),
                |bytes| {
                    serde_json::from_slice(bytes)
                        .map_err(|err| CoreError::LockUnreadable(err.to_string()))
                },
            )
        };
        let (before, after) = (read(before)?, read(after)?);
        let moves = before
            .iter()
            .filter_map(|(name, from)| {
                let to = after.get(name).filter(|to| *to != from)?;
                let dep = self
                    .direct
                    .iter()
                    .chain(&self.transitive)
                    .chain(&self.fresh_transitive)
                    .find(|dep| dep.package.name == *name)?;
                // Direction and kind come from the fake's own release list.
                let release = |version: &str| {
                    self.releases
                        .get(name)
                        .and_then(|releases| releases.iter().find(|r| r.version.as_str() == version))
                };
                let (old, new) = (release(from), release(to));
                Some(LockMove {
                    package: dep.package.clone(),
                    from: Version::new(from),
                    to: Version::new(to),
                    kind: new
                        .and_then(|release| release.kind_from_current)
                        .unwrap_or(UpdateKind::Minor),
                    downgrade: matches!((old, new), (Some(old), Some(new)) if new.order < old.order),
                    label_shared: false,
                    members: dep
                        .direct
                        .then(|| cooldown_core::MemberRef {
                            name: "fake".to_owned(),
                            path: ".".to_owned(),
                        })
                        .into_iter()
                        .collect(),
                })
            })
            .collect();
        // An `unproven-moves` marker stands for a writer that proves no move, as when every
        // requirer of a package changed with it, so each change is only a release that left and
        // one that arrived.
        let mut moves: Vec<LockMove> = moves;
        if self.root.join("unproven-moves").exists() {
            moves.clear();
        }
        let release = |name: &str, version: &str, moves: &[LockMove]| LockRelease {
            package: PackageId::new(GO, name, Some("proxy.example".into())),
            version: Version::new(version),
            moves: moves
                .iter()
                .position(|moved| moved.package.name == name)
                .into_iter()
                .collect(),
        };
        let departed = before
            .iter()
            .filter(|(name, version)| after.get(*name) != Some(*version))
            .map(|(name, version)| release(name, version, &moves))
            .collect();
        let arrived = after
            .iter()
            .filter(|(name, version)| before.get(*name) != Some(*version))
            .map(|(name, version)| release(name, version, &moves))
            .collect();
        Ok(LockComparison {
            moves,
            departed,
            arrived,
        })
    }

    /// Every copy in the fake's lock comes from the source the advisories describe, a second
    /// copy of a name under `<name>#2`.
    fn locks_advisory_release(
        &self,
        image: &cooldown_core::FileImages,
        name: &str,
        version: &Version,
    ) -> Option<bool> {
        let bytes = image.get(Utf8Path::new("fake.lock"))?.as_deref()?;
        let lock: BTreeMap<String, String> = serde_json::from_slice(bytes).ok()?;
        Some(
            lock.iter().any(|(key, locked)| {
                key.split('#').next() == Some(name) && locked == version.as_str()
            }),
        )
    }

    async fn mutation_journal(&self, p: &Project, _plan: &Plan) -> Result<ProjectMutationJournal> {
        if p.root.join("persist-native-exclusions").exists() {
            return ProjectMutationJournal::capture(
                &p.root,
                [
                    camino::Utf8Path::new("fake.lock"),
                    camino::Utf8Path::new("pnpm-workspace.yaml"),
                ],
            );
        }
        #[cfg(unix)]
        if self.state.lock().force_partial_restore_failure {
            return ProjectMutationJournal::capture(
                &p.root,
                [
                    camino::Utf8Path::new("restored/state"),
                    camino::Utf8Path::new("blocked/state"),
                ],
            );
        }
        if self.state.lock().write_lock_on_apply
            || self.pairs_its_lock()
            || self.root.join("unpaired-lock").exists()
        {
            return ProjectMutationJournal::capture(&p.root, [camino::Utf8Path::new("fake.lock")]);
        }
        ProjectMutationJournal::capture(&p.root, std::iter::empty::<&camino::Utf8Path>())
    }

    async fn apply(&self, mutation: &PreparedMutation) -> Result<ApplyReport> {
        let (p, plan, _) = mutation.parts_for(self)?;
        let mut state = self.state.lock();
        state.apply_attempted = true;
        state.apply_attempts += 1;
        if self.root.join("use-isolated-mutation").exists() {
            if p.root == self.root {
                return Err(CoreError::System(
                    "isolated fake resolver received the source project".to_string(),
                ));
            }
            if std::fs::read_to_string(self.root.join("Cargo.lock"))? != "source lock" {
                return Err(CoreError::LockConflict(
                    "source lock changed before isolated fake resolution completed".to_string(),
                ));
            }
            std::fs::write(p.root.join("Cargo.lock"), "accepted lock")?;
        }
        let pin_recorder = p.root.join("record-rewrite-pins");
        if pin_recorder.exists() {
            let mut recorder = std::fs::OpenOptions::new()
                .append(true)
                .open(pin_recorder)?;
            writeln!(recorder, "{}", plan.rewrite_pins)?;
        }
        let recorder = p.root.join("record-apply-batches");
        if recorder.exists() {
            let mut recorder = std::fs::OpenOptions::new().append(true).open(recorder)?;
            writeln!(
                recorder,
                "{}",
                plan.changes
                    .iter()
                    .map(|change| change.package.name.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            )?;
        }
        if state.write_lock_on_apply {
            std::fs::write(p.root.join("fake.lock"), b"mutated lock")?;
        }
        #[cfg(unix)]
        if state.force_partial_restore_failure {
            std::fs::write(p.root.join("restored/state"), b"candidate")?;
            std::fs::write(p.root.join("blocked/state"), b"candidate")?;
        }
        if self.inject_fresh_on_apply {
            state.fresh_transitive_present = true;
        }
        self.persist_native_exclusions(p, plan)?;
        let mut applied = Vec::new();
        let mut skipped = Vec::new();
        for change in &plan.changes {
            if let Some(held) = self.marked_hold(change) {
                skipped.push(held);
                continue;
            }
            state
                .applied_versions
                .insert(change.package.name.clone(), change.to.clone());
            applied.push(change.clone());
        }
        // A whole-graph re-resolve can force packages the plan did not name to move for consistency.
        // Reflect those collateral moves into both the applied report and the graph state, so the
        // executor sees — and must surface — them exactly as the uv adapter does from its lock diff.
        // The `collateral-once` marker scopes the float to the first re-resolve only: a later fix
        // round's narrow downgrade batch does not re-drag the collateral, so a multi-round `fix`
        // can converge instead of ping-ponging against the float forever.
        if !(state.apply_attempts > 1 && self.root.join("collateral-once").exists()) {
            for collateral in &self.collateral_on_apply {
                state
                    .applied_versions
                    .insert(collateral.package.name.clone(), collateral.to.clone());
                applied.push(collateral.clone());
            }
        }
        if self.pairs_its_lock() || self.root.join("unpaired-lock").exists() {
            self.write_paired_lock(&p.root, &state)?;
        }
        Ok(ApplyReport {
            applied,
            skipped,
            superseded: Vec::new(),
            edge_rebinds: self.edge_rebinds_on_apply.clone(),
            followed_manifests: Vec::new(),
            independent_holds: Vec::new(),
            warnings: p
                .root
                .join("warn-on-apply")
                .exists()
                .then(|| {
                    Diagnostic::new(
                        DiagnosticKind::Filesystem,
                        "committed correction durability is uncertain",
                    )
                })
                .into_iter()
                .collect(),
        })
    }

    async fn apply_with_observer(
        &self,
        mutation: &PreparedMutation,
        _observer: &dyn ApplyObserver,
    ) -> Result<ApplyAttempt> {
        let (p, _, journal) = mutation.parts_for(self)?;
        let report = self.apply(mutation).await;
        if p.root.join("pending-recovery-on-apply").exists() {
            return Ok(mutation.pending_recovery_attempt(
                "fake adapter retained authoritative recovery evidence".to_string(),
            ));
        }
        let postimage = journal.capture_state()?;
        mutation.finished_attempt(report, &postimage)
    }

    async fn build(&self, p: &Project) -> Result<VerifyReport> {
        std::fs::write(p.root.join("build-invoked"), b"")?;
        // A `build-writes-lock` marker holds the lock the build leaves, as a build that
        // re-resolves the project does.
        if let Ok(lock) = std::fs::read(p.root.join("build-writes-lock")) {
            std::fs::write(p.root.join("fake.lock"), lock)?;
        }
        Ok(VerifyReport {
            ok: !(self.build_fails_after_apply && self.state.lock().apply_attempted),
            detail: if self.build_fails_after_apply && self.state.lock().apply_attempted {
                "build failed".into()
            } else {
                "ok".into()
            },
        })
    }

    /// The audit reports the latest committed outcome of each edge, as a writer reconciling its
    /// batches' corrections with the final lock does.
    async fn normalize_lock_edges(
        &self,
        mutation: &PreparedMutation,
        owned: &mut cooldown_core::ProjectMutationState,
        _policy: EdgePolicy,
        before: Option<&[u8]>,
        committed: &[EdgeRebind],
    ) -> Result<cooldown_core::EdgeNormalizationReport> {
        let (project, _, _) = mutation.parts_for(self)?;
        if before.is_none() {
            return Ok(cooldown_core::EdgeNormalizationReport::default());
        }
        // A `normalization-moves` marker holding `<name> <version>` makes the normalization move
        // that package in the paired lock, through the checked state the caller owns, before a
        // `fail-edge-normalization` marker fails it.
        match std::fs::read_to_string(project.root.join("normalization-moves")) {
            Ok(marker) => {
                let (name, version) = marker.trim().split_once(' ').unwrap();
                let mut lock: BTreeMap<String, String> =
                    serde_json::from_slice(&std::fs::read(project.root.join("fake.lock"))?)
                        .unwrap();
                lock.insert(name.to_owned(), version.to_owned());
                owned.write_owned(
                    Utf8Path::new("fake.lock"),
                    &serde_json::to_vec(&lock).unwrap(),
                )?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if project.root.join("fail-edge-normalization").exists() {
            return Err(CoreError::PendingRecovery(
                "fake edge normalization retained recovery evidence".to_string(),
            ));
        }
        let same_edge = |a: &EdgeRebind, b: &EdgeRebind| {
            a.dependent == b.dependent
                && a.dependent_version == b.dependent_version
                && a.dependent_source == b.dependent_source
                && a.dependency == b.dependency
        };
        let mut rebinds: Vec<EdgeRebind> = Vec::new();
        for rebind in committed {
            rebinds.retain(|earlier| !same_edge(earlier, rebind));
            rebinds.push(rebind.clone());
        }
        // An `unverifiable-edges` marker makes the audit incomplete, as a corrective policy that
        // cannot verify a binding no row reports does.
        Ok(cooldown_core::EdgeNormalizationReport {
            rebinds,
            warnings: Vec::new(),
            incomplete: project.root.join("unverifiable-edges").exists(),
        })
    }
}

fn workspace(fake: FakeEco, baseline: Baseline) -> Workspace {
    workspace_with_layers(fake, baseline, vec![builtin_default_layer()])
}

fn workspace_with_layers(fake: FakeEco, baseline: Baseline, layers: Vec<PolicyLayer>) -> Workspace {
    let project = fake.project();
    let ctx = ProjectCtx {
        tool: GO,
        project,
        rel_path: Utf8PathBuf::from("."),
        policy: PolicyStack {
            layers,
            strict_native: false,
        },
        edge_policy: EdgePolicy::default(),
        single_copy: Vec::new(),
        generated_members: None,
    };
    let mut adapters = AdapterSet::new();
    std::assert_matches!(
        adapters.register_target_verified_mutator(Arc::new(fake)),
        Ok(())
    );
    Workspace::new(
        adapters,
        vec![ctx],
        now(),
        baseline,
        Utf8PathBuf::from("."),
        Vec::new(),
    )
}

/// Without a writer, `upgrade` holds the project in one warning, and `fix` names what it leaves
/// too young, which is all that makes a strict run incomplete.
/// Neither has anything to say about a selection without a package of the project.
#[tokio::test]
async fn a_tool_without_a_writer_holds_what_it_would_have_changed() {
    let held = |warnings: &[Diagnostic]| -> Vec<Option<String>> {
        assert!(warnings.iter().all(|it| it.kind == DiagnosticKind::Held));
        warnings.iter().map(|it| it.package.clone()).collect()
    };
    let old = rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None);
    let young = rel("v1.0.0", 0, Some(&now().to_string()), None);
    for (locked, left) in [
        (old, Vec::new()),
        (young, vec![Some("example.com/x".into())]),
    ] {
        let TmpRoot { guard: _g, root } = tmp_root();
        let fake = fake(
            root.clone(),
            vec![dep("example.com/x", "v1.0.0", true)],
            Vec::new(),
            HashMap::new(),
            HashMap::from([("example.com/x".to_owned(), locked)]),
        );
        let ctx = ProjectCtx {
            tool: GO,
            project: fake.project(),
            rel_path: Utf8PathBuf::from("."),
            policy: PolicyStack {
                layers: vec![builtin_default_layer()],
                strict_native: false,
            },
            edge_policy: EdgePolicy::default(),
            single_copy: Vec::new(),
            generated_members: None,
        };
        let mut adapters = AdapterSet::new();
        std::assert_matches!(adapters.register_read(Arc::new(fake)), Ok(()));
        let baseline = Baseline::default();
        let ws = Workspace::new(adapters, vec![ctx], now(), baseline, root, Vec::new());
        let strict = RunOpts {
            strict: true,
            ..opts()
        };
        let elsewhere = RunOpts {
            package: vec![PatternGlob::new("example.com/y").expect("glob")],
            ..strict.clone()
        };

        let upgrade = ws.upgrade(&strict).await;
        assert_eq!(held(&upgrade.warnings), [None]);
        assert_eq!(upgrade.exit, Exit::Ok);
        let fix = ws.fix(&strict).await;
        let exit = if left.is_empty() {
            Exit::Ok
        } else {
            Exit::Policy
        };
        assert_eq!(held(&fix.warnings), left);
        assert_eq!(fix.exit, exit);
        for outcome in [ws.upgrade(&elsewhere).await, ws.fix(&elsewhere).await] {
            assert_eq!(held(&outcome.warnings), []);
            assert_eq!(outcome.exit, Exit::Ok);
        }
    }
}

struct UnknownLockFake(FakeEco);

impl UnknownLockFake {
    fn project(&self) -> Project {
        self.0.project()
    }
}

#[async_trait]
impl ToolRead for UnknownLockFake {
    fn id(&self) -> ToolId {
        self.0.id()
    }

    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }

    fn project_marker(&self) -> cooldown_core::ProjectMarker {
        self.0.project_marker()
    }

    async fn unjudged(&self, _project: &Project) -> Result<Vec<cooldown_core::UnjudgedPackage>> {
        Ok(Vec::new())
    }

    async fn dependencies(&self, project: &Project, scope: DepScope) -> Result<Vec<Dependency>> {
        self.0.dependencies(project, scope).await
    }

    async fn native_policy(&self, project: &Project) -> Result<Option<NativePolicyLayer>> {
        self.0.native_policy(project).await
    }

    async fn verify_lock_current(&self, _project: &Project) -> Result<LockVerifyReport> {
        Ok(LockVerifyReport {
            status: LockStatus::Unknown,
            detail: "fake lock currency is unknown".into(),
        })
    }
}

#[async_trait]
impl ReleaseFetcher for UnknownLockFake {
    async fn releases(
        &self,
        dep: &Dependency,
        fetch: &FetchContext<'_>,
        candidates: CandidateScope,
    ) -> Result<Vec<Release>> {
        self.0.releases(dep, fetch, candidates).await
    }

    async fn locked_release(&self, dep: &Dependency, fetch: &FetchContext<'_>) -> Result<Release> {
        self.0.locked_release(dep, fetch).await
    }
}

#[async_trait]
impl ToolWrite for UnknownLockFake {
    fn mutation_tool(&self) -> ToolId {
        GO
    }

    async fn mutation_journal(&self, p: &Project, plan: &Plan) -> Result<ProjectMutationJournal> {
        self.0.mutation_journal(p, plan).await
    }

    async fn apply(&self, mutation: &PreparedMutation) -> Result<ApplyReport> {
        self.0.apply(mutation).await
    }

    async fn apply_with_observer(
        &self,
        mutation: &PreparedMutation,
        observer: &dyn ApplyObserver,
    ) -> Result<ApplyAttempt> {
        self.0.apply_with_observer(mutation, observer).await
    }

    async fn build(&self, p: &Project) -> Result<VerifyReport> {
        self.0.build(p).await
    }
}

fn unknown_lock_workspace(fake: FakeEco, baseline: Baseline) -> Workspace {
    let fake = UnknownLockFake(fake);
    let project = fake.project();
    let ctx = ProjectCtx {
        tool: GO,
        project,
        rel_path: Utf8PathBuf::from("."),
        policy: PolicyStack {
            layers: vec![builtin_default_layer()],
            strict_native: false,
        },
        edge_policy: EdgePolicy::default(),
        single_copy: Vec::new(),
        generated_members: None,
    };
    let mut adapters = AdapterSet::new();
    std::assert_matches!(
        adapters.register_target_verified_mutator(Arc::new(fake)),
        Ok(())
    );
    Workspace::new(
        adapters,
        vec![ctx],
        now(),
        baseline,
        Utf8PathBuf::from("."),
        Vec::new(),
    )
}

fn opts() -> RunOpts {
    RunOpts {
        concurrency: 4,
        ..Default::default()
    }
}

/// A fresh temp-dir project root for one fake ecosystem.
struct TmpRoot {
    /// Owns the temporary directory; dropping it deletes the tree.
    guard: tempfile::TempDir,
    /// The directory's UTF-8 path, handed to the fake as its project root.
    root: Utf8PathBuf,
}

fn tmp_root() -> TmpRoot {
    let dir = tempfile::tempdir().unwrap();
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
    TmpRoot { guard: dir, root }
}

fn fake(
    root: Utf8PathBuf,
    direct: Vec<Dependency>,
    transitive: Vec<Dependency>,
    releases: HashMap<String, Vec<Release>>,
    locked: HashMap<String, Release>,
) -> FakeEco {
    FakeEco {
        direct,
        transitive,
        fresh_transitive: None,
        releases,
        locked,
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    }
}

#[tokio::test]
async fn mutation_recovery_precedes_dependency_discovery() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut adapter = fake(
        root.clone(),
        Vec::new(),
        Vec::new(),
        HashMap::new(),
        HashMap::new(),
    );
    adapter.state.get_mut().require_recovery_before_read = true;

    let outcome = workspace(adapter, Baseline::default())
        .upgrade(&opts())
        .await;

    assert_eq!(outcome.errors, []);
    // An empty error list alone would also pass if the pipeline never reached discovery at all;
    // the marker proves the recovery hook genuinely ran (and therefore ran before the discovery
    // that would otherwise have errored).
    assert!(
        root.join("recovery-invoked").exists(),
        "the mutation recovery hook must run during a real upgrade"
    );
}

#[tokio::test]
async fn dry_run_refuses_pending_source_state_without_recovering_it() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut adapter = fake(
        root.clone(),
        Vec::new(),
        Vec::new(),
        HashMap::new(),
        HashMap::new(),
    );
    adapter.state.get_mut().require_recovery_before_read = true;

    let outcome = workspace(adapter, Baseline::default())
        .upgrade(&RunOpts {
            dry_run: true,
            ..opts()
        })
        .await;

    assert_eq!(outcome.errors.len(), 1);
    // The refusal must be the adapter's own pending-mutation diagnostic — not some incidental
    // failure that happens to leave one error behind.
    let error = outcome.errors.first().expect("one refusal diagnostic");
    assert_eq!(error.kind, DiagnosticKind::StaleLock);
    assert!(
        error.message.contains("pending fake mutation"),
        "the refusal must surface the adapter's pending-mutation detail, got: {}",
        error.message
    );
    assert_eq!(outcome.items, []);
    // Refusing means refusing: the read-side dry run must never invoke the mutating recovery hook.
    assert!(
        !root.join("recovery-invoked").exists(),
        "--dry-run must not recover the pending state it refuses"
    );
}

/// The non-Git coordination fallback (docs/content/docs/security.md): a project with no Git
/// metadata anywhere above it must still coordinate its mutation lifecycle, rendezvousing in an
/// owner-private `.cooldown/locks` directory under the canonical project root instead of a Git
/// common directory. The Git-anchored default fixture is the in-test contrast: the same pipeline
/// leaves its lease state under `.git/cooldown/locks` and never creates `.cooldown`.
#[tokio::test]
async fn non_git_project_coordinates_under_repo_root_cooldown_locks() {
    let fixture = support::Fixture::new_non_git();
    let root =
        Utf8PathBuf::from_path_buf(fixture.root().to_path_buf()).expect("UTF-8 fixture root");
    assert!(
        !root.join(".git").exists(),
        "the opt-out fixture must carry no Git anchor"
    );

    let outcome = workspace(
        edge_reporting_fake(root.clone(), Vec::new()),
        Baseline::default(),
    )
    .upgrade(&opts())
    .await;

    assert!(outcome.errors.is_empty(), "errors: {:?}", outcome.errors);
    assert_eq!(outcome.summary.applied, 1);
    // Coordination hashes the canonical root (a symlinked temp dir resolves), so assert there.
    let canonical = Utf8PathBuf::from_path_buf(
        std::fs::canonicalize(fixture.root()).expect("canonicalize fixture root"),
    )
    .expect("UTF-8 canonical root");
    let locks = canonical.join(".cooldown/locks");
    assert!(
        locks.is_dir(),
        "a non-Git run must coordinate under the repo-root `.cooldown/locks` fallback"
    );
    assert!(
        locks.join(".maintenance.lock").is_file(),
        "the shared maintenance lock lives in the fallback namespace"
    );
    // The lease is the one of the family the fake declares, its marker's manifest rather than
    // the fixture's recorded `go.mod`, keyed by the canonical root.
    // This is the one end-to-end check that the run's lease sites read the adapter's family
    // rather than the recorded manifest's name.
    let project_lease = locks.join(cooldown_core::fs::project_lease_name(
        &canonical,
        &cooldown_core::fs::ManifestFamily::named("fake.toml"),
    ));
    assert!(
        project_lease.is_file(),
        "the project lease must land in the fallback namespace: {project_lease}"
    );

    // Contrast: the default Git-anchored fixture rendezvouses in the Git common directory and
    // must not scatter a `.cooldown` directory into the working tree.
    let git_fixture = support::Fixture::new();
    let git_root =
        Utf8PathBuf::from_path_buf(git_fixture.root().to_path_buf()).expect("UTF-8 fixture root");
    let outcome = workspace(
        edge_reporting_fake(git_root, Vec::new()),
        Baseline::default(),
    )
    .upgrade(&opts())
    .await;
    assert!(outcome.errors.is_empty(), "errors: {:?}", outcome.errors);
    let git_canonical = Utf8PathBuf::from_path_buf(
        std::fs::canonicalize(git_fixture.root()).expect("canonicalize fixture root"),
    )
    .expect("UTF-8 canonical root");
    assert!(
        git_canonical.join(".git/cooldown/locks").is_dir(),
        "a Git-anchored run coordinates in the Git common directory"
    );
    assert!(
        !git_canonical.join(".cooldown").exists(),
        "a Git-anchored run must not create the non-Git fallback directory"
    );
}

#[tokio::test]
async fn isolated_staging_failure_preserves_completed_recovery_notice() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("Cargo.lock"), "source lock")?;
    std::fs::write(root.join("use-isolated-mutation"), "")?;
    std::fs::write(root.join("fail-isolated-staging"), "")?;
    let mut adapter = fake(root, Vec::new(), Vec::new(), HashMap::new(), HashMap::new());
    adapter.state.get_mut().require_recovery_before_read = true;

    let outcome = workspace(adapter, Baseline::default())
        .upgrade(&opts())
        .await;

    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.kind == DiagnosticKind::Recovery)
    );
    assert!(
        outcome
            .errors
            .iter()
            .any(|error| error.message.contains("injected isolated staging failure"))
    );
    Ok(())
}

#[tokio::test]
async fn restore_conflict_stops_before_a_later_lock_batch() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("fake.lock"), b"original lock")?;
    std::fs::write(root.join("record-apply-batches"), b"")?;
    let runtime = dep("runtime", "1.0.0", true);
    let build_tool = dep("build-tool", "1.0.0", true);
    let mut adapter = fake(
        root.clone(),
        vec![runtime],
        Vec::new(),
        HashMap::from([
            (
                "runtime".to_string(),
                vec![
                    rel("1.0.0", 1, Some("2025-01-01T00:00:00Z"), None),
                    rel(
                        "1.1.0",
                        2,
                        Some("2025-02-01T00:00:00Z"),
                        Some(UpdateKind::Minor),
                    ),
                ],
            ),
            (
                "build-tool".to_string(),
                vec![
                    rel("1.0.0", 1, Some("2025-01-01T00:00:00Z"), None),
                    rel(
                        "1.1.0",
                        2,
                        Some("2025-02-01T00:00:00Z"),
                        Some(UpdateKind::Minor),
                    ),
                ],
            ),
        ]),
        HashMap::from([
            (
                "runtime".to_string(),
                rel("1.0.0", 1, Some("2025-01-01T00:00:00Z"), None),
            ),
            (
                "build-tool".to_string(),
                rel("1.0.0", 1, Some("2025-01-01T00:00:00Z"), None),
            ),
        ]),
    );
    adapter.fail_graph_after_apply = true;
    // The manifest-only batch mutates first, then a simulated editor changes its lock before the
    // failing graph probe asks cooldown to roll the batch back.
    let state = adapter.state.get_mut();
    state.manifest_constraints = vec![build_tool];
    state.drift_lock_before_graph_failure = true;
    state.write_lock_on_apply = true;

    let outcome = workspace(adapter, Baseline::default())
        .upgrade(&opts())
        .await;

    // The editor's bytes survive and the later runtime lock batch never reaches the adapter.
    assert_ne!(outcome.errors, []);
    assert_eq!(
        std::fs::read_to_string(root.join("record-apply-batches"))?,
        "build-tool\n"
    );
    assert_eq!(std::fs::read(root.join("fake.lock"))?, b"external edit");
    Ok(())
}

#[tokio::test]
async fn isolated_mutation_publishes_once_then_builds_the_source() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("Cargo.lock"), "source lock")?;
    std::fs::write(root.join("use-isolated-mutation"), "")?;
    let adapter = fake(
        root.clone(),
        vec![dep("a", "v1.0.0", true)],
        Vec::new(),
        HashMap::from([(
            "a".to_string(),
            vec![
                rel("v1.0.0", 1, Some("2025-01-01T00:00:00Z"), None),
                rel(
                    "v1.1.0",
                    2,
                    Some("2025-02-01T00:00:00Z"),
                    Some(UpdateKind::Minor),
                ),
            ],
        )]),
        HashMap::from([(
            "a".to_string(),
            rel("v1.0.0", 1, Some("2025-01-01T00:00:00Z"), None),
        )]),
    );
    let mut options = opts();
    options.build = true;

    let outcome = workspace(adapter, Baseline::default())
        .upgrade(&options)
        .await;

    assert!(outcome.errors.is_empty(), "errors: {:?}", outcome.errors);
    assert_eq!(
        std::fs::read_to_string(root.join("Cargo.lock"))?,
        "accepted lock"
    );
    assert!(root.join("build-invoked").exists());
    assert_eq!(outcome.summary.applied, 1);
    Ok(())
}

#[tokio::test]
async fn published_pending_recovery_keeps_applied_rows_and_suppresses_build() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("Cargo.lock"), "source lock")?;
    std::fs::write(root.join("use-isolated-mutation"), "")?;
    std::fs::write(root.join("publish-pending-recovery"), "")?;
    let adapter = fake(
        root.clone(),
        vec![dep("a", "v1.0.0", true)],
        Vec::new(),
        HashMap::from([(
            "a".to_string(),
            vec![
                rel("v1.0.0", 1, Some("2025-01-01T00:00:00Z"), None),
                rel(
                    "v1.1.0",
                    2,
                    Some("2025-02-01T00:00:00Z"),
                    Some(UpdateKind::Minor),
                ),
            ],
        )]),
        HashMap::from([(
            "a".to_string(),
            rel("v1.0.0", 1, Some("2025-01-01T00:00:00Z"), None),
        )]),
    );
    let mut options = opts();
    options.build = true;

    let outcome = workspace(adapter, Baseline::default())
        .upgrade(&options)
        .await;

    assert_eq!(
        std::fs::read_to_string(root.join("Cargo.lock"))?,
        "accepted lock"
    );
    assert!(!root.join("build-invoked").exists());
    assert_eq!(outcome.summary.applied, 1);
    assert!(
        outcome
            .errors
            .iter()
            .any(|error| error.kind == DiagnosticKind::PendingRecovery)
    );
    Ok(())
}

#[tokio::test]
async fn pending_adapter_recovery_prevents_outer_rollback_and_build() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("fake.lock"), b"original lock")?;
    std::fs::write(root.join("pending-recovery-on-apply"), b"")?;
    let mut adapter = fake(
        root.clone(),
        vec![dep("a", "v1.0.0", true)],
        Vec::new(),
        HashMap::from([(
            "a".to_string(),
            vec![
                rel("v1.0.0", 1, Some("2025-01-01T00:00:00Z"), None),
                rel(
                    "v1.1.0",
                    2,
                    Some("2025-02-01T00:00:00Z"),
                    Some(UpdateKind::Minor),
                ),
            ],
        )]),
        HashMap::from([(
            "a".to_string(),
            rel("v1.0.0", 1, Some("2025-01-01T00:00:00Z"), None),
        )]),
    );
    adapter.state.get_mut().write_lock_on_apply = true;
    let mut options = opts();
    options.build = true;

    let outcome = workspace(adapter, Baseline::default())
        .upgrade(&options)
        .await;

    assert_eq!(std::fs::read(root.join("fake.lock"))?, b"mutated lock");
    assert!(!root.join("build-invoked").exists());
    assert_eq!(outcome.summary.applied, 0);
    assert!(
        outcome
            .errors
            .iter()
            .chain(
                outcome
                    .items
                    .iter()
                    .filter_map(UpgradeRow::change)
                    .filter_map(|item| item.error.as_ref())
            )
            .any(|error| error.kind == DiagnosticKind::PendingRecovery)
    );
    Ok(())
}

#[tokio::test]
async fn edge_normalization_failure_stops_before_final_build() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("edge.snapshot"), b"run-start edge state")?;
    std::fs::write(root.join("fail-edge-normalization"), b"")?;
    let mut options = opts();
    options.build = true;

    let outcome = workspace(
        fake(
            root.clone(),
            Vec::new(),
            Vec::new(),
            HashMap::new(),
            HashMap::new(),
        ),
        Baseline::default(),
    )
    .upgrade(&options)
    .await;

    assert!(!root.join("build-invoked").exists());
    assert!(
        outcome
            .errors
            .iter()
            .any(|error| error.kind == DiagnosticKind::PendingRecovery)
    );
    Ok(())
}

fn too_fresh_fix_releases() -> Vec<Release> {
    vec![
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
        rel(
            "v1.0.1",
            1,
            Some("2026-06-01T00:00:00Z"),
            Some(UpdateKind::Patch),
        ),
        rel(
            "v1.0.2",
            2,
            Some("2026-06-16T00:00:00Z"),
            Some(UpdateKind::Patch),
        ),
    ]
}

/// `fix` has older versions dated that the listing left without a date, and only those of a
/// package that is too young and that it may move (#475).
#[tokio::test]
async fn fix_dates_the_older_versions_of_what_it_may_move() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("older-date"), "2026-01-01T00:00:00Z").unwrap();
    let listed = |locked_at| {
        vec![
            rel("v1.0.0", 0, None, None),
            rel("v1.0.1", 1, Some(locked_at), Some(UpdateKind::Patch)),
        ]
    };
    let (young, old) = ("2026-06-16T00:00:00Z", "2026-02-01T00:00:00Z");
    let releases = HashMap::from(
        [("young", young), ("pinned", young), ("old", old)]
            .map(|(name, locked_at)| (name.to_string(), listed(locked_at))),
    );
    let locked = releases
        .iter()
        .map(|(name, releases)| (name.clone(), release_named(releases, "v1.0.1")))
        .collect();
    let mut pinned = dep("pinned", "v1.0.1", true);
    pinned.pinned = true;
    let direct = vec![
        dep("young", "v1.0.1", true),
        pinned,
        dep("old", "v1.0.1", true),
    ];
    let eco = fake(root.clone(), direct, Vec::new(), releases, locked);

    let out = workspace(eco, Baseline::default()).fix(&opts()).await;

    let applied: Vec<_> = changes(&out.items)
        .into_iter()
        .filter(|item| item.applied)
        .map(|item| (item.name, item.to))
        .collect();
    assert_eq!(applied, [("young".to_string(), "v1.0.0".to_string())]);
    let dated = std::fs::read_to_string(root.join("dated-packages")).unwrap();
    assert_eq!(dated, "young\n");
}

/// The first pages already have a matured older version, but a later page has a newer one.
#[tokio::test]
async fn fix_picks_from_the_full_history() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("later-page"), "v1.0.1").unwrap();
    let releases = too_fresh_fix_releases();
    let locked = release_named(&releases, "v1.0.2");
    let name = "young".to_string();
    let eco = fake(
        root.clone(),
        vec![dep("young", "v1.0.2", true)],
        Vec::new(),
        HashMap::from([(name.clone(), releases)]),
        HashMap::from([(name, locked)]),
    );

    let out = workspace(eco, Baseline::default()).fix(&opts()).await;

    let moved: Vec<_> = changes(&out.items)
        .into_iter()
        .map(|item| (item.to, item.applied))
        .collect();
    assert_eq!(moved, [("v1.0.1".to_string(), true)]);
}

fn release_named(releases: &[Release], version: &str) -> Release {
    releases
        .iter()
        .find(|release| release.version == Version::new(version))
        .unwrap()
        .clone()
}

#[tokio::test]
async fn outdated_splits_adoptable_and_in_cooldown() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    // `a`: the newest (v1.2.0) is still cooling, but v1.1.0 has matured → adoptable (you can update).
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ), // mature
            rel(
                "v1.2.0",
                2,
                Some("2026-06-16T00:00:00Z"),
                Some(UpdateKind::Minor),
            ), // fresh
        ],
    );
    // `b`: the only newer version is fresh and nothing has matured → in cooldown (cannot update yet).
    releases.insert(
        "b".to_string(),
        vec![
            rel("v2.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v2.1.0",
                1,
                Some("2026-06-16T00:00:00Z"),
                Some(UpdateKind::Minor),
            ), // fresh
        ],
    );
    // The locked releases let `outdated`'s `upgrade` dry run judge the graph it starts from.
    let locked = HashMap::from([
        ("a".to_string(), release_named(&releases["a"], "v1.0.0")),
        ("b".to_string(), release_named(&releases["b"], "v2.0.0")),
    ]);
    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true), dep("b", "v2.0.0", true)],
        transitive: vec![],
        fresh_transitive: None,
        releases,
        locked,
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    };
    let ws = workspace(fake, Baseline::default());
    let out = ws.outdated(&opts()).await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.items.len(), 2);
    let a = out.items.iter().find(|i| i.name == "a").expect("a");
    let b = out.items.iter().find(|i| i.name == "b").expect("b");
    // `a` has a matured version, so it is adoptable even though its newest is still cooling.
    assert_eq!(a.status, OutdatedStatus::Adoptable);
    assert_eq!(a.adoptable_target.as_deref(), Some("v1.1.0"));
    assert_eq!(a.latest.as_ref().unwrap().version, "v1.2.0");
    assert_eq!(a.candidate_age_days, Some(1.0));
    // `b` has nothing matured, so it genuinely cannot update yet.
    assert_eq!(b.status, OutdatedStatus::InCooldown);
    assert_eq!(b.adoptable_target, None);
    assert_eq!(b.candidate_age_days, Some(1.0));
    assert_eq!(out.summary.adoptable, 1);
    assert_eq!(out.summary.in_cooldown, 1);
}

#[tokio::test]
async fn outdated_countdown_tracks_latest_or_soonest_maturing() {
    // The ruff scenario: locked at 0.15.15 with three newer patches under the default 7-day window
    // (now = 2026-06-17, cutoff 2026-06-10). 0.15.16 has matured (adoptable); 0.15.17 and 0.15.18 are
    // still cooling. 0.15.18 is the freshest (newest), but 0.15.17 unlocks three days sooner.
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "ruff".to_string(),
        vec![
            rel("0.15.15", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "0.15.16",
                1,
                Some("2026-06-05T00:00:00Z"),
                Some(UpdateKind::Patch),
            ), // matured
            rel(
                "0.15.17",
                2,
                Some("2026-06-13T00:00:00Z"),
                Some(UpdateKind::Patch),
            ), // cooling, matures soonest
            rel(
                "0.15.18",
                3,
                Some("2026-06-16T00:00:00Z"),
                Some(UpdateKind::Patch),
            ), // cooling, the newest
        ],
    );
    // The locked release lets `outdated`'s `upgrade` dry run judge the graph it starts from.
    let locked = HashMap::from([(
        "ruff".to_string(),
        release_named(&releases["ruff"], "0.15.15"),
    )]);
    let make = || {
        workspace(
            fake(
                root.clone(),
                vec![dep("ruff", "0.15.15", true)],
                vec![],
                releases.clone(),
                locked.clone(),
            ),
            Baseline::default(),
        )
    };

    // Latest horizon (explicit, now that `soonest` is the default): the Cooldown column tracks the
    // freshest version, 0.15.18 (age 1d). It needs no version label because that is exactly what the
    // Latest column already shows.
    let latest_opts = RunOpts {
        cooldown_horizon: CooldownHorizon::Latest,
        ..opts()
    };
    let latest = make().outdated(&latest_opts).await;
    let item = latest
        .items
        .iter()
        .find(|i| i.name == "ruff")
        .expect("ruff");
    assert_eq!(item.status, OutdatedStatus::Adoptable);
    assert_eq!(item.adoptable_target.as_deref(), Some("0.15.16"));
    assert_eq!(item.latest.as_ref().unwrap().version, "0.15.18");
    assert_eq!(item.candidate_age_days, Some(1.0));
    assert_eq!(item.cooldown_version, None);

    // Soonest horizon: the Cooldown column tracks 0.15.17 (age 4d) — the next version to mature —
    // while adoptable/latest are unchanged, because the choice is display-only. Because 0.15.17 is
    // not the latest version, it is labelled so the cell reads `4d/7d (0.15.17)`.
    let soonest_opts = RunOpts {
        cooldown_horizon: CooldownHorizon::Soonest,
        ..opts()
    };
    let soonest = make().outdated(&soonest_opts).await;
    let item = soonest
        .items
        .iter()
        .find(|i| i.name == "ruff")
        .expect("ruff");
    assert_eq!(item.status, OutdatedStatus::Adoptable);
    assert_eq!(item.adoptable_target.as_deref(), Some("0.15.16"));
    assert_eq!(item.latest.as_ref().unwrap().version, "0.15.18");
    assert_eq!(item.candidate_age_days, Some(4.0));
    assert_eq!(item.cooldown_version.as_deref(), Some("0.15.17"));
}

#[tokio::test]
async fn outdated_latest_view_never_labels_even_with_an_unclassifiable_newest() {
    // Regression: the `latest` view must never append a `(version)` label.
    // Here the newest eligible release 0.15.18 is unclassifiable (`kind_from_current = None`), so
    // it is `verdict.latest` yet never becomes a candidate; the shown candidate is the next one
    // down, 0.15.17.
    // The `latest` view tracks the newest *candidate*, so the cell stays bare, byte-identical to
    // the pre-feature output.
    // Only `--countdown soonest` labels a shown version that differs from Latest.
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "ruff".to_string(),
        vec![
            rel("0.15.15", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "0.15.16",
                1,
                Some("2026-06-05T00:00:00Z"),
                Some(UpdateKind::Patch),
            ), // adoptable
            rel(
                "0.15.17",
                2,
                Some("2026-06-13T00:00:00Z"),
                Some(UpdateKind::Patch),
            ), // cooling, the newest *candidate*
            rel("0.15.18", 3, Some("2026-06-16T00:00:00Z"), None), // newest eligible, but unclassifiable → skipped as a candidate
        ],
    );
    let ws = workspace(
        fake(
            root,
            vec![dep("ruff", "0.15.15", true)],
            vec![],
            releases,
            HashMap::new(),
        ),
        Baseline::default(),
    );
    let latest_opts = RunOpts {
        cooldown_horizon: CooldownHorizon::Latest,
        ..opts()
    };
    let out = ws.outdated(&latest_opts).await;
    let item = out.items.iter().find(|i| i.name == "ruff").expect("ruff");
    // `latest` reports the unclassifiable newest; the cooldown tracks the newest candidate, unlabelled.
    assert_eq!(item.latest.as_ref().unwrap().version, "0.15.18");
    assert_eq!(item.candidate_age_days, Some(4.0));
    assert_eq!(
        item.cooldown_version, None,
        "the latest view must not label the cooldown version"
    );
}

#[tokio::test]
async fn upgrade_dedupes_a_planned_transitive_with_its_mvs_collateral_while_fix_leaves_it() {
    // `upgrade` plans the whole resolved graph, so the indirect `t` is a first-class candidate for
    // its newest matured release — and the same move also arrives as adapter collateral when the
    // direct `a` bump drags it (MVS promotion). The two provenances must dedupe into one applied
    // row, never double-report. `fix` (downgrade-only) never advances anything.
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v2.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            // Newer and matured past the 7-day window (cutoff 2026-06-10).
            rel(
                "v2.0.1",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Patch),
            ),
        ],
    );
    releases.insert(
        "t".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            // The indirect's newer release, also matured; carried up by the `a` bump, not planned.
            rel(
                "v1.0.1",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Patch),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v2.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert(
        "t".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );

    // The indirect `t` is dragged from v1.0.0 to v1.0.1 by the whole-graph re-resolve when `a` moves.
    let collateral_t = Change {
        package: PackageId::new(GO, "t", Some("proxy.example".into())),
        from: Version::new("v1.0.0"),
        to: Version::new("v1.0.1"),
        kind: UpdateKind::Patch,
        downgrade: false,
        direct: false,
        members: Vec::new(),
    };

    let make = || {
        let mut eco = fake(
            root.clone(),
            vec![dep("a", "v2.0.0", true)],
            vec![dep("t", "v1.0.0", false)],
            releases.clone(),
            locked.clone(),
        );
        eco.collateral_on_apply = vec![collateral_t.clone()];
        workspace(eco, Baseline::default())
    };

    // `fix` never moves a dep forward — both pins are already matured, so nothing is touched.
    let fixed = make().fix(&opts()).await;
    assert_eq!(fixed.summary.applied, 0);
    assert_eq!(fixed.items, []);

    // `upgrade` plans both; `t`'s planned advance and its MVS-collateral report collapse into one
    // applied row (never silent, never doubled).
    let upgraded = make().upgrade(&opts()).await;
    assert_eq!(upgraded.summary.applied, 2);
    let a = upgraded
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "a")
        .expect("a advanced");
    assert_eq!(a.to, "v2.0.1");
    let t = upgraded
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "t")
        .expect("t carried forward as collateral");
    assert_eq!(t.to, "v1.0.1");
    assert!(!t.downgrade);
}

/// `--transitive allow` and `hide` waive the window of a package the project does not declare, never
/// that of one it does (#463).
#[tokio::test]
async fn upgrade_holds_what_drags_a_declared_package_past_its_window() {
    use cooldown::app::TransitiveGate;

    let TmpRoot { guard: _g, root } = tmp_root();
    let start = || rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None);
    let next = |published| rel("v1.0.1", 1, Some(published), Some(UpdateKind::Patch));
    let releases = HashMap::from([
        ("a".to_string(), vec![start(), next("2026-06-01T00:00:00Z")]),
        ("t".to_string(), vec![start(), next("2026-06-16T00:00:00Z")]),
    ]);
    let locked = HashMap::from([("a".to_string(), start()), ("t".to_string(), start())]);

    for (declared, mode, applied) in [
        (true, TransitiveGate::Enforce, false),
        (true, TransitiveGate::Allow, false),
        (true, TransitiveGate::Hide, false),
        (false, TransitiveGate::Enforce, false),
        (false, TransitiveGate::Allow, true),
        (false, TransitiveGate::Hide, true),
    ] {
        let mut direct = vec![dep("a", "v1.0.0", true)];
        let mut transitive = Vec::new();
        let list = if declared {
            &mut direct
        } else {
            &mut transitive
        };
        list.push(dep("t", "v1.0.0", declared));
        let mut eco = fake(
            root.clone(),
            direct,
            transitive,
            releases.clone(),
            locked.clone(),
        );
        // Each upgrade of `a` drags `t` to its fresh release.
        eco.collateral_on_apply = vec![Change {
            package: PackageId::new(GO, "t", Some("proxy.example".into())),
            from: Version::new("v1.0.0"),
            to: Version::new("v1.0.1"),
            kind: UpdateKind::Patch,
            downgrade: false,
            direct: declared,
            members: Vec::new(),
        }];
        let options = RunOpts {
            transitive_mode: mode,
            ..opts()
        };

        let out = workspace(eco, Baseline::default()).upgrade(&options).await;

        let case = format!("declared: {declared}, {mode:?}: {:?}", out.items);
        assert!(out.errors.is_empty(), "{case}");
        let rows = changes(&out.items);
        let a = rows
            .iter()
            .find(|item| item.name == "a")
            .expect("a row for a");
        assert_eq!(a.applied, applied, "{case}");
        let hold = a
            .skipped
            .as_ref()
            .map(|skip| (skip.reason, skip.offending.as_deref()));
        let offending = Some("t from proxy.example");
        let expected = (!applied).then_some((SkipReason::TransitiveInCooldown, offending));
        assert_eq!(hold, expected, "{case}");
        let left = "t@v1.0.1 from proxy.example is younger than its cooldown; left in place by \
                    --transitive allow";
        let warnings = out
            .warnings
            .iter()
            .filter(|warning| warning.message == left)
            .count();
        let warned = applied && mode == TransitiveGate::Allow;
        assert_eq!(warnings, usize::from(warned), "{case}");
    }
}

/// A `fix` that drags another package to a fresh release keeps the batch only when a later round
/// downgrades that package too, which `--package` can prevent.
#[tokio::test]
async fn fix_rejects_a_fresh_release_outside_its_scope() {
    for scoped in [false, true] {
        let TmpRoot { guard: _g, root } = tmp_root();
        std::fs::write(root.join("collateral-once"), b"").unwrap();
        let fresh = too_fresh_fix_releases();
        let releases = ["a", "b"].map(|name| (name.to_string(), fresh.clone()));
        let locked = [("a", "v1.0.2"), ("b", "v1.0.0")]
            .map(|(name, version)| (name.to_string(), release_named(&fresh, version)));
        let mut dragged = dep("b", "v1.0.0", true);
        dragged.graph_floor = Some(Version::new("v1.0.0"));
        let mut eco = fake(
            root,
            vec![dep("a", "v1.0.2", true), dragged],
            Vec::new(),
            HashMap::from(releases),
            HashMap::from(locked),
        );
        eco.collateral_on_apply = vec![Change {
            package: PackageId::new(GO, "b", Some("proxy.example".into())),
            from: Version::new("v1.0.0"),
            to: Version::new("v1.0.2"),
            kind: UpdateKind::Patch,
            downgrade: false,
            direct: true,
            members: Vec::new(),
        }];
        let mut options = opts();
        if scoped {
            options.package = vec![PatternGlob::new("a").unwrap()];
        }

        let out = workspace(eco, Baseline::default()).fix(&options).await;

        assert!(out.errors.is_empty(), "{:?}", out.errors);
        let rows = changes(&out.items);
        let holds: Vec<_> = rows
            .iter()
            .filter_map(|item| {
                Some((
                    item.name.as_str(),
                    item.skipped.as_ref()?.offending.as_deref(),
                ))
            })
            .collect();
        let hold = scoped.then_some(("a", Some("b from proxy.example")));
        assert_eq!(holds, hold.into_iter().collect::<Vec<_>>());
        let landed: Vec<_> = rows
            .into_iter()
            .filter(|item| item.applied)
            .map(|item| (item.name, item.to))
            .collect();
        let expected = if scoped {
            Vec::new()
        } else {
            [("a", "v1.0.1"), ("b", "v1.0.2"), ("b", "v1.0.1")]
                .map(|(name, version)| (name.to_string(), version.to_string()))
                .to_vec()
        };
        assert_eq!(landed, expected, "scoped: {scoped}, {:?}", out.items);
    }
}

#[tokio::test]
async fn upgrade_advances_a_matured_in_range_transitive_no_direct_pin_drags() {
    // The quinn-proto/dompurify class: a transitive's newer matured release exists, but no direct
    // candidate drags it, and a resolver promotes only the minimum a requirement forces — without
    // graph-wide planning it sits unadopted forever.
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![rel("v2.0.0", 0, Some("2026-01-01T00:00:00Z"), None)],
    );
    releases.insert(
        "t".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.0.1",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Patch),
            ),
        ],
    );
    // A transitive capped by an exact requirer pin (graph ceiling at its current version): the
    // resolver would reject the advance, so it must not even be planned.
    releases.insert(
        "capped".to_string(),
        vec![
            rel("v3.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v3.0.1",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Patch),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v2.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert(
        "t".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert(
        "capped".to_string(),
        rel("v3.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    let mut capped = dep("capped", "v3.0.0", false);
    capped.graph_ceiling = Some(Version::new("v3.0.0"));
    let make = || {
        workspace(
            fake(
                root.clone(),
                vec![dep("a", "v2.0.0", true)],
                vec![dep("t", "v1.0.0", false), capped.clone()],
                releases.clone(),
                locked.clone(),
            ),
            Baseline::default(),
        )
    };

    let out = make().upgrade(&opts()).await;
    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 1, "only the free transitive advances");
    let t = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "t")
        .expect("the transitive is planned and applied on its own");
    assert_eq!(t.to, "v1.0.1");
    assert!(!t.direct);
    assert!(
        !out.items
            .iter()
            .filter_map(UpgradeRow::change)
            .any(|item| item.name == "capped" && item.applied),
        "a ceiling-capped transitive is not advanced"
    );

    // `--transitive hide` narrows upgrade planning to direct deps: nothing to do here.
    let mut hide = opts();
    hide.transitive_mode = cooldown::app::TransitiveGate::Hide;
    let out = make().upgrade(&hide).await;
    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 0);
    assert_eq!(out.items, []);

    // An engine that cannot pin an undeclared package (`supports_transitive_advance` false, the
    // npm/yarn/bun family) keeps direct-only upgrade planning even under the default gate —
    // planning the candidate would only produce a not-eligible skip per run.
    std::fs::write(root.join("no-transitive-advance"), b"").expect("write capability marker");
    let out = make().upgrade(&opts()).await;
    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 0);
    assert!(
        out.items.is_empty(),
        "a capability-less engine must not plan transitives: {:?}",
        out.items
            .iter()
            .filter_map(UpgradeRow::change)
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>()
    );
    std::fs::remove_file(root.join("no-transitive-advance")).expect("remove capability marker");
}

#[tokio::test]
async fn outdated_transitive_scopes_in_indirect_deps() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    // Both a direct and a transitive dep have a matured newer version → both are adoptable.
    for name in ["a", "t"] {
        releases.insert(
            name.to_string(),
            vec![
                rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
                rel(
                    "v1.1.0",
                    1,
                    Some("2026-06-01T00:00:00Z"),
                    Some(UpdateKind::Minor),
                ),
            ],
        );
    }
    let make = || {
        let fake = FakeEco {
            direct: vec![dep("a", "v1.0.0", true)],
            transitive: vec![dep("t", "v1.0.0", false)],
            fresh_transitive: None,
            releases: releases.clone(),
            locked: HashMap::new(),
            inject_fresh_on_apply: false,
            collateral_on_apply: Vec::new(),
            edge_rebinds_on_apply: Vec::new(),
            stale_lock: false,
            fail_graph_after_apply: false,
            fail_locked_release_after_apply_for: None,
            stale_lock_after_apply: false,
            build_fails_after_apply: false,
            confirm_strips: None,
            widens_declared_bounds: true,
            repins_exact_pins: true,
            state: Mutex::new(State::default()),
            root: root.clone(),
        };
        workspace(fake, Baseline::default())
    };

    // Default: direct-only — the transitive dep is not in the report.
    let out = make().outdated(&opts()).await;
    assert_eq!(out.items.len(), 1);
    assert_eq!(out.items[0].name, "a");

    // `--transitive`: the indirect dep is scoped in too.
    let mut transitive = opts();
    transitive.transitive = true;
    let out = make().outdated(&transitive).await;
    assert_eq!(out.items.len(), 2);
    assert!(out.items.iter().any(|item| item.name == "t"));
}

/// A run that finds nothing to evaluate says so and names the lock it read, in both reports.
#[tokio::test]
async fn a_run_without_packages_names_the_lock() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("unpaired-lock"), "").expect("marker");
    let fake = FakeEco {
        direct: Vec::new(),
        transitive: Vec::new(),
        fresh_transitive: None,
        releases: HashMap::new(),
        locked: HashMap::new(),
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    };
    let ws = workspace(fake, Baseline::default());

    let outdated = ws.outdated(&opts()).await;
    let check = ws.check(&opts()).await;

    assert_eq!(outdated.summary.total, 0);
    for warnings in [outdated.warnings, check.warnings] {
        assert!(
            warnings.iter().any(|warning| warning
                .message
                .starts_with("found nothing to evaluate in fake.lock:")),
            "{warnings:?}"
        );
    }
}

#[tokio::test]
async fn per_tool_exclude_prunes_workspace_member_dependencies() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut kept = dep("kept", "v1.0.0", true);
    kept.members = vec![MemberRef {
        name: "kept-app".into(),
        path: "apps/kept".into(),
    }];
    let mut dropped = dep("dropped", "v1.0.0", true);
    dropped.members = vec![MemberRef {
        name: "dropped-app".into(),
        path: "apps/dropped".into(),
    }];
    let mut releases = HashMap::new();
    for name in ["kept", "dropped"] {
        releases.insert(
            name.to_string(),
            vec![
                rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
                rel(
                    "v1.1.0",
                    1,
                    Some("2026-06-01T00:00:00Z"),
                    Some(UpdateKind::Minor),
                ),
            ],
        );
    }
    let fake = FakeEco {
        direct: vec![kept, dropped],
        transitive: vec![],
        fresh_transitive: None,
        releases,
        locked: HashMap::new(),
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::default(),
        root: root.clone(),
    };
    let ws = workspace(fake, Baseline::default());
    let mut opts = opts();
    // Folder globs are matched against member locations relative to the scan root.
    opts.scope = RunScope::new(&root, &root);
    opts.excludes = MemberExcludes::compile(
        &[],
        &[],
        &BTreeMap::from([(GO.as_str().to_string(), vec!["apps/dropped".to_string()])]),
        &BTreeMap::new(),
    )
    .unwrap();

    let out = ws.outdated(&opts).await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(
        out.items
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        vec!["kept"]
    );
    assert_eq!(out.items[0].members[0].path, "apps/kept");
}

#[tokio::test]
async fn per_tool_exclude_packages_prunes_workspace_member_dependencies() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut kept = dep("kept", "v1.0.0", true);
    kept.members = vec![MemberRef {
        name: "@app/kept".into(),
        path: "apps/kept".into(),
    }];
    let mut dropped = dep("dropped", "v1.0.0", true);
    dropped.members = vec![MemberRef {
        name: "@internal/dropped".into(),
        path: "apps/dropped".into(),
    }];
    let mut releases = HashMap::new();
    for name in ["kept", "dropped"] {
        releases.insert(
            name.to_string(),
            vec![
                rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
                rel(
                    "v1.1.0",
                    1,
                    Some("2026-06-01T00:00:00Z"),
                    Some(UpdateKind::Minor),
                ),
            ],
        );
    }
    let fake = FakeEco {
        direct: vec![kept, dropped],
        transitive: vec![],
        fresh_transitive: None,
        releases,
        locked: HashMap::new(),
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::default(),
        root,
    };
    let ws = workspace(fake, Baseline::default());
    let mut opts = opts();
    // `@internal/*` matches the member's package NAME (`@internal/dropped`); it does NOT match the
    // member's path (`apps/dropped`), so this proves exclusion is name-based, not path-based. Keyed
    // by the canonical tool id.
    opts.excludes = MemberExcludes::compile(
        &[],
        &[],
        &BTreeMap::new(),
        &BTreeMap::from([(GO.as_str().to_string(), vec!["@internal/*".to_string()])]),
    )
    .unwrap();

    let out = ws.outdated(&opts).await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(
        out.items
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        vec!["kept"]
    );
    assert_eq!(out.items[0].members[0].name, "@app/kept");
}

#[tokio::test]
async fn global_exclude_packages_prunes_workspace_member_dependencies() {
    // Coverage for the global/command `opts.exclude_packages` branch (set from `[global]`/
    // `[<command>]` or `--exclude-packages`), distinct from the per-tool map: `dependencies_in_scope`
    // seeds its package matcher from `opts.exclude_packages` before extending with the per-tool list.
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut kept = dep("kept", "v1.0.0", true);
    kept.members = vec![MemberRef {
        name: "@app/kept".into(),
        path: "apps/kept".into(),
    }];
    let mut dropped = dep("dropped", "v1.0.0", true);
    dropped.members = vec![MemberRef {
        name: "@internal/dropped".into(),
        path: "apps/dropped".into(),
    }];
    let mut releases = HashMap::new();
    for name in ["kept", "dropped"] {
        releases.insert(
            name.to_string(),
            vec![
                rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
                rel(
                    "v1.1.0",
                    1,
                    Some("2026-06-01T00:00:00Z"),
                    Some(UpdateKind::Minor),
                ),
            ],
        );
    }
    let fake = FakeEco {
        direct: vec![kept, dropped],
        transitive: vec![],
        fresh_transitive: None,
        releases,
        locked: HashMap::new(),
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::default(),
        root,
    };
    let ws = workspace(fake, Baseline::default());
    let mut opts = opts();
    opts.excludes = MemberExcludes::compile(
        &[],
        &["@internal/*".to_string()],
        &BTreeMap::new(),
        &BTreeMap::new(),
    )
    .unwrap();

    let out = ws.outdated(&opts).await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(
        out.items
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        vec!["kept"]
    );
}

#[tokio::test]
async fn check_flags_fresh_transitive_and_baseline_acknowledges() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    ); // mature
    locked.insert(
        "t".to_string(),
        rel("v0.5.0", 0, Some("2026-06-16T00:00:00Z"), None),
    ); // fresh → violation

    let make = || FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![dep("t", "v0.5.0", false)],
        fresh_transitive: None,
        releases: HashMap::new(),
        locked: locked.clone(),
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root: root.clone(),
    };

    // Without a baseline → the fresh transitive is a violation, exit 1.
    let ws = workspace(make(), Baseline::default());
    let out = ws.check(&opts()).await;
    assert_eq!(out.exit, Exit::Policy);
    assert_eq!(out.summary.violations, 1);
    assert_eq!(out.summary.checked, 2);
    assert_eq!(out.summary.direct, 1);
    assert_eq!(out.items[0].name, "t");
    assert_eq!(out.items[0].status, CheckStatus::Violation);

    // With an exact-scope baseline entry → acknowledged, exit 0.
    let ws = workspace(make(), acknowledging("t", "v0.5.0"));
    let out = ws.check(&opts()).await;
    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.violations, 0);
    assert_eq!(out.summary.acknowledged, 1);
}

/// An entry is stale only when the run read its project and found the version gone from the lock or
/// old enough, and a pin that cannot be looked up fails the run, since it is neither.
#[tokio::test]
async fn a_baseline_drops_only_the_entries_the_run_judged() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    let entry = |project: &str, package: &str, version: &str| cooldown::app::baseline::AckEntry {
        tool: "go".into(),
        project: project.into(),
        package: package.into(),
        version: version.into(),
        registry: Some("proxy.example".into()),
        published_at: None,
        window_days: Some(7.0),
        reason: Some("reviewed".into()),
        until: None,
    };
    let baseline = Baseline {
        entries: vec![
            entry(".", "old", "v1.0.0"),
            entry(".", "young", "v1.0.0"),
            entry(".", "undated", "v1.0.0"),
            entry(".", "young", "v0.9.0"),
            entry("elsewhere", "old", "v1.0.0"),
        ],
    };
    let workspace = |published: &[(&str, Option<&str>)]| {
        let fake = FakeEco {
            direct: ["old", "young", "undated"]
                .map(|name| dep(name, "v1.0.0", true))
                .to_vec(),
            transitive: Vec::new(),
            fresh_transitive: None,
            releases: HashMap::new(),
            locked: published
                .iter()
                .map(|(name, published)| ((*name).to_string(), rel("v1.0.0", 0, *published, None)))
                .collect(),
            inject_fresh_on_apply: false,
            collateral_on_apply: Vec::new(),
            edge_rebinds_on_apply: Vec::new(),
            stale_lock: false,
            fail_graph_after_apply: false,
            fail_locked_release_after_apply_for: None,
            stale_lock_after_apply: false,
            build_fails_after_apply: false,
            confirm_strips: None,
            widens_declared_bounds: true,
            repins_exact_pins: true,
            state: Mutex::new(State::default()),
            root: root.clone(),
        };
        workspace(fake, baseline.clone())
    };
    let kept = |scan: &cooldown::app::baseline::BaselineScan, prune: bool| -> Vec<String> {
        baseline
            .updated(scan, prune)
            .entries
            .iter()
            .map(|entry| format!("{} {} {}", entry.project, entry.package, entry.version))
            .collect()
    };
    let old = ("old", Some("2026-01-01T00:00:00Z"));
    let young = ("young", Some("2026-06-16T00:00:00Z"));
    let ws = workspace(&[old, young, ("undated", None)]);

    let scan = ws.baseline_entries(&opts()).await?;
    assert_eq!(
        kept(&scan, true),
        [". young v1.0.0", ". undated v1.0.0", "elsewhere old v1.0.0"]
    );
    assert_eq!(kept(&scan, false).len(), 5);
    let pruned = baseline.updated(&scan, true);
    assert_eq!(pruned.entries[0].reason.as_deref(), Some("reviewed"));

    // A run for one package drops no entry of another
    for (package, dropped) in [("young", 1), ("undated", 0)] {
        let selected = RunOpts {
            package: vec![PatternGlob::new(package)?],
            ..opts()
        };
        let scan = ws.baseline_entries(&selected).await?;
        assert_eq!(kept(&scan, true).len(), 5 - dropped, "{package}");
    }

    let unreachable = workspace(&[old, young]);
    assert!(unreachable.baseline_entries(&opts()).await.is_err());
    Ok(())
}

/// A locked package that no registry dates is named beside the verdicts and does not change them.
#[tokio::test]
async fn check_names_the_packages_it_does_not_judge() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(
        root.join("unjudged"),
        indoc! {"
            kit git+https://user:secret@git.example/kit#0123abc
            other https://files.example/other.tgz
        "},
    )?;
    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: Vec::new(),
        fresh_transitive: None,
        releases: HashMap::new(),
        locked: HashMap::from([(
            "a".to_string(),
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
        )]),
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    };
    let ws = workspace(fake, Baseline::default());

    let all = ws.check(&opts()).await;
    let selected = ws
        .check(&RunOpts {
            package: vec![PatternGlob::new("kit")?],
            ..opts()
        })
        .await;

    assert_eq!(all.exit, Exit::Ok);
    assert_eq!(all.summary.checked, 1);
    let names: Vec<&str> = all
        .meta
        .unjudged
        .iter()
        .map(|package| package.name.as_str())
        .collect();
    assert_eq!(names, ["kit", "other"]);
    let source = &all.meta.unjudged[0].source;
    assert!(
        source.contains("git.example/kit") && !source.contains("secret"),
        "{source}"
    );
    assert_eq!(selected.meta.unjudged.len(), 1);
    Ok(())
}

#[tokio::test]
async fn check_transitive_allow_and_hide_modes() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    ); // direct, mature
    locked.insert(
        "t".to_string(),
        rel("v0.5.0", 0, Some("2026-06-16T00:00:00Z"), None),
    ); // transitive, fresh → would be a violation

    let make = || FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![dep("t", "v0.5.0", false)],
        fresh_transitive: None,
        releases: HashMap::new(),
        locked: locked.clone(),
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root: root.clone(),
    };

    // `--transitive allow`: the fresh transitive is still evaluated and reported, but as a non-fatal
    // `allowed` finding (distinct from a baselined `acknowledged`), so the gate passes.
    let mut allow = opts();
    allow.transitive_mode = cooldown::app::TransitiveGate::Allow;
    let out = workspace(make(), Baseline::default()).check(&allow).await;
    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.violations, 0);
    assert_eq!(out.summary.allowed, 1);
    assert_eq!(out.summary.acknowledged, 0);
    assert_eq!(out.summary.checked, 2, "the transitive is still evaluated");
    let allowed_item = out
        .items
        .iter()
        .find(|item| item.name == "t")
        .expect("the fresh transitive is reported");
    assert_eq!(allowed_item.status, CheckStatus::Allowed);

    // `--transitive hide`: the transitive is not evaluated at all (direct-only), gate passes.
    let mut hide = opts();
    hide.transitive_mode = cooldown::app::TransitiveGate::Hide;
    let out = workspace(make(), Baseline::default()).check(&hide).await;
    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.violations, 0);
    assert_eq!(out.summary.allowed, 0);
    assert_eq!(out.summary.acknowledged, 0);
    assert_eq!(out.summary.checked, 1, "only the direct dep is evaluated");
}

#[tokio::test]
async fn check_fails_closed_on_stale_lock() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![],
        fresh_transitive: None,
        releases: HashMap::new(),
        locked: HashMap::new(),
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: true,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    };
    let ws = workspace(fake, Baseline::default());
    let out = ws.check(&opts()).await;
    assert_eq!(out.exit, Exit::Environment);
    assert_eq!(out.errors.len(), 1);
    assert_eq!(out.errors[0].kind, DiagnosticKind::StaleLock);

    let mut allowed = opts();
    allowed.allow_stale_lock = true;
    let out = ws.check(&allowed).await;
    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.checked, 0);
    assert_eq!(out.summary.skipped_stale_projects, 1);
    assert!(
        out.warnings
            .iter()
            .any(|warning| warning.message.contains("evaluation was skipped"))
    );
}

#[tokio::test]
async fn upgrade_applies_clean_change() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("warn-on-apply"), b"")?;
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![],
        fresh_transitive: None,
        releases,
        locked,
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    };
    let ws = workspace(fake, Baseline::default());
    let out = ws.upgrade(&opts()).await;
    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 1);
    assert!(changes(&out.items)[0].applied);
    assert_eq!(changes(&out.items)[0].to, "v1.1.0");
    assert!(
        out.warnings
            .iter()
            .any(|warning| warning.message == "committed correction durability is uncertain")
    );
    Ok(())
}

#[tokio::test]
async fn upgrade_warns_when_final_lock_currency_is_unknown() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![],
        fresh_transitive: None,
        releases,
        locked,
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    };
    let ws = unknown_lock_workspace(fake, Baseline::default());
    let out = ws.upgrade(&opts()).await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 1);
    assert_eq!(out.summary.errors, 0);
    assert_eq!(out.meta.lock_status, Some(LockStatus::Unknown));
    assert!(
        out.warnings
            .iter()
            .any(|diag| diag.kind == DiagnosticKind::LockUnknown)
    );
}

#[tokio::test]
async fn upgrade_honors_allow_stale_lock_after_apply() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![],
        fresh_transitive: None,
        releases,
        locked,
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: true,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root: root.clone(),
    };
    let ws = workspace(fake, Baseline::default());
    let mut opts = opts();
    opts.allow_stale_lock = true;
    let out = ws.upgrade(&opts).await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 1);
    assert_eq!(out.summary.errors, 0);
    assert_eq!(out.meta.lock_status, Some(LockStatus::Stale));
    assert!(
        out.warnings
            .iter()
            .any(|diag| diag.kind == DiagnosticKind::StaleLock)
    );
}

/// A dry run probes the lock in a throwaway copy, whose temp path is gone by the time the report
/// prints; the stale-lock detail must name the source project the reader can act on.
#[tokio::test]
async fn a_dry_run_stale_lock_names_the_source_project_not_the_copy() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    let fake = FakeEco {
        stale_lock_after_apply: true,
        ..fake(
            root.clone(),
            vec![dep("a", "v1.0.0", true)],
            Vec::new(),
            releases,
            locked,
        )
    };
    let ws = workspace(fake, Baseline::default());

    let out = ws
        .upgrade(&RunOpts {
            dry_run: true,
            ..opts()
        })
        .await;

    let stale = out
        .errors
        .iter()
        .find(|diag| diag.kind == DiagnosticKind::StaleLock)
        .expect("the post-apply probe reports the stale lock");
    assert_eq!(
        stale.message,
        format!("fake.lock is stale in {root}"),
        "the detail names the source root, not the copy the dry run resolved in"
    );
    // The structured path is project-relative, so neither the copy's nor the source's location
    // reaches `--json` readers, and it names the same manifest the source project has.
    assert_eq!(
        stale.path.as_deref(),
        Some("go.mod"),
        "the path names the project's manifest relative to its root"
    );
}

/// A project whose upgrade of the planned candidate `a` makes the whole-graph re-resolve move `b`,
/// a package the plan never named, backward for consistency.
fn forced_downgrade_fake(root: Utf8PathBuf) -> FakeEco {
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    // `b` only has its current and an older release; the resolve forces it to the older one.
    releases.insert(
        "b".to_string(),
        vec![
            rel("v2.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel("v2.1.0", 1, Some("2026-06-01T00:00:00Z"), None),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert(
        "b".to_string(),
        rel("v2.1.0", 1, Some("2026-06-01T00:00:00Z"), None),
    );
    let forced_b_downgrade = Change {
        package: PackageId::new(GO, "b", Some("proxy.example".into())),
        from: Version::new("v2.1.0"),
        to: Version::new("v2.0.0"),
        kind: UpdateKind::Minor,
        downgrade: true,
        direct: false,
        members: Vec::new(),
    };
    FakeEco {
        // `b` is a transitive in the graph but never planned (its newest is already current, so the
        // upgrade planner does not move it); only the resolve's consistency requirement moves it.
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![dep("b", "v2.1.0", false)],
        fresh_transitive: None,
        releases,
        locked,
        inject_fresh_on_apply: false,
        collateral_on_apply: vec![forced_b_downgrade],
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    }
}

#[tokio::test]
async fn upgrade_surfaces_a_forced_non_candidate_downgrade_never_silent() {
    // The reviewer fixture in adapter terms: upgrading the planned candidate `a` forces the
    // whole-graph re-resolve to move `b` — a package the plan never named — backward for consistency
    // (`b` is not a cooldown candidate; it is dragged along). That collateral move is part of the
    // committed lock, so it MUST appear in the report. The silent-non-candidate-downgrade bug was
    // exactly this move being applied to the lock yet omitted from the report, which let it ping-pong
    // back on the next run. Here the forced `b` downgrade is asserted to surface as its own applied row,
    // proven by the lock's own requirement of `b`.
    let TmpRoot { guard: _g, root } = tmp_root();
    let fake = forced_downgrade_fake(root);
    pair_the_lock(&fake);
    let ws = workspace(fake, Baseline::default());
    let out = ws.upgrade(&opts()).await;

    assert_eq!(out.exit, Exit::Ok);
    // Both the planned `a` upgrade and the forced `b` downgrade are reported — nothing silent.
    let a = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "a")
        .expect("a row");
    assert!(a.applied);
    assert_eq!(a.to, "v1.1.0");
    let b = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "b")
        .expect("the forced non-candidate downgrade must be reported, never silent");
    assert!(b.applied);
    assert_eq!(b.from, "v2.1.0");
    assert_eq!(b.to, "v2.0.0");
    assert!(b.downgrade);
}

/// A writer that cannot pair its lock reports no forced collateral move, which it cannot prove,
/// and says once for its lock that collateral changes are unavailable, so the move is still not
/// silent; the planned move it verified keeps its row.
#[tokio::test]
async fn an_unpaired_lock_reports_its_collateral_as_unavailable() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("unpaired-lock"), b"").unwrap();
    let ws = workspace(forced_downgrade_fake(root), Baseline::default());

    let out = ws.upgrade(&opts()).await;

    assert_eq!(out.exit, Exit::Ok);
    let moved: Vec<(&str, &str, &str)> = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter(|item| item.applied)
        .map(|item| (item.name.as_str(), item.from.as_str(), item.to.as_str()))
        .collect();
    assert_eq!(moved, [("a", "v1.0.0", "v1.1.0")]);
    let unavailable: Vec<Option<&str>> = out
        .warnings
        .iter()
        .filter(|warning| warning.kind == DiagnosticKind::UnpairedMove)
        .map(|warning| warning.path.as_deref())
        .collect();
    assert_eq!(unavailable, [Some("fake.lock")]);
}

/// A build that puts back the lock the run started from leaves no batch spanning the run, so the
/// planned move gets no row, and the unchanged lock no warning; a preview, which ends at the lock
/// its copy holds, reports the same.
#[tokio::test]
async fn an_unpaired_lock_a_build_restored_reports_nothing() {
    for dry_run in [false, true] {
        let TmpRoot { guard: _g, root } = tmp_root();
        std::fs::write(root.join("unpaired-lock"), b"").unwrap();
        let eco = forced_downgrade_fake(root.clone());
        eco.write_paired_lock(&root, &State::default()).unwrap();
        std::fs::copy(root.join("fake.lock"), root.join("build-writes-lock")).unwrap();

        let out = workspace(eco, Baseline::default())
            .upgrade(&RunOpts {
                build: true,
                dry_run,
                ..opts()
            })
            .await;

        assert!(out.errors.is_empty(), "dry run {dry_run}: {:?}", out.errors);
        assert!(
            out.items
                .iter()
                .filter_map(UpgradeRow::change)
                .all(|item| !item.applied),
            "dry run {dry_run}: {:?}",
            out.items
        );
        assert!(
            out.warnings
                .iter()
                .all(|warning| warning.kind != DiagnosticKind::UnpairedMove),
            "dry run {dry_run}: {:?}",
            out.warnings
        );
        assert!(!out.meta.applied, "dry run {dry_run}");
    }
}

/// A build is the only step that changes a lock no batch touched: the run captured the lock
/// before it, so the changed lock warns once and counts as applied, though no row credits its
/// moves, whether or not the writer pairs its lock.
#[tokio::test]
async fn a_build_that_writes_an_untouched_lock_is_the_runs_change() {
    for marker in ["unpaired-lock", "paired-lock"] {
        let TmpRoot { guard: _g, root } = tmp_root();
        std::fs::write(root.join(marker), b"").unwrap();
        let mut eco = forced_downgrade_fake(root.clone());
        // `a` is already at its newest release, so no batch runs.
        eco.direct = vec![dep("a", "v1.1.0", true)];
        eco.locked.insert(
            "a".to_string(),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        );
        eco.write_paired_lock(&root, &State::default()).unwrap();
        std::fs::write(root.join("build-writes-lock"), br#"{"a":"v1.0.0"}"#).unwrap();

        let out = workspace(eco, Baseline::default())
            .upgrade(&RunOpts {
                build: true,
                ..opts()
            })
            .await;

        assert!(out.errors.is_empty(), "{marker}: {:?}", out.errors);
        assert!(
            out.items
                .iter()
                .filter_map(UpgradeRow::change)
                .all(|item| !item.applied),
            "{marker}: {:?}",
            out.items
        );
        let lock_warnings = out
            .warnings
            .iter()
            .filter(|warning| warning.path.as_deref() == Some("fake.lock"))
            .count();
        assert_eq!(lock_warnings, 1, "{marker}: {:?}", out.warnings);
        assert!(out.meta.applied, "{marker}");
    }
}

/// The source the fake's edges bind through, spelled as a lock records one.
const PROXY_SOURCE: &str = "registry+https://proxy.example/index";

fn diesel_rebind(dependent_source: Option<String>, action: EdgeBindingAction) -> EdgeRebind {
    EdgeRebind {
        dependent: "diesel".to_string(),
        dependent_version: Version::new("2.3.11"),
        dependent_source,
        dependency: PackageId::new(GO, "uuid", Some(PROXY_SOURCE.into())),
        from: Version::new("v0.8.2"),
        from_source: Some(PROXY_SOURCE.into()),
        to: Version::new("v1.24.0"),
        action,
        reason: None,
    }
}

/// A fake whose applies report `edge_rebinds_on_apply`, whose edges its lock keeps, and whose
/// final edge audit reports the latest outcome of each.
fn edge_reporting_fake(root: Utf8PathBuf, edge_rebinds_on_apply: Vec<EdgeRebind>) -> FakeEco {
    std::fs::write(root.join("edge.snapshot"), b"").unwrap();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    let eco = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![],
        fresh_transitive: None,
        releases,
        locked,
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply,
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    };
    pair_the_lock(&eco);
    eco
}

fn assert_source_distinct_restorations(items: &[UpgradeRow]) {
    let restored: Vec<_> = items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter(|item| item.name == "uuid")
        .collect();
    assert_eq!(
        restored.len(),
        2,
        "source-distinct twins must not deduplicate"
    );
    let dependent_sources: std::collections::BTreeSet<_> = restored
        .iter()
        .map(|item| {
            item.edge
                .as_ref()
                .and_then(|edge| edge.dependent_source.as_deref())
        })
        .collect();
    assert_eq!(
        dependent_sources,
        std::collections::BTreeSet::from([Some("crates.io"), Some("git:example.com")])
    );
    for restored in restored {
        assert!(
            restored.edge.is_some(),
            "restored row must carry an edge block"
        );
        let Some(edge) = restored.edge.as_ref() else {
            continue;
        };
        assert_eq!(edge.dependent, "diesel");
        assert_eq!(edge.dependent_version, "2.3.11");
        assert_eq!(edge.action, EdgeBindingAction::Restored);
        assert_eq!(restored.from, "v0.8.2");
        assert_eq!(restored.to, "v1.24.0");
        assert!(restored.applied, "a committed edge correction was applied");
        assert!(restored.skipped.is_none() && restored.error.is_none());
    }
}

fn incomplete_edge_fake(root: Utf8PathBuf, action: EdgeBindingAction) -> FakeEco {
    let mut rebind = diesel_rebind(None, action);
    rebind.reason = Some(EdgeReason::WouldOrphan {
        version: Version::new("v0.8.2"),
    });
    edge_reporting_fake(root, vec![rebind])
}

#[tokio::test]
async fn invalid_edge_outcomes_fail_at_the_apply_boundary() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let fake = edge_reporting_fake(root, vec![diesel_rebind(None, EdgeBindingAction::Held)]);

    let out = workspace(fake, Baseline::default()).upgrade(&opts()).await;

    assert_eq!(out.exit, Exit::Environment);
    assert_eq!(out.summary.errors, 1);
    assert!(
        out.items
            .iter()
            .filter_map(UpgradeRow::change)
            .all(|item| item.edge.is_none())
    );
}

#[tokio::test]
async fn upgrade_surfaces_adapter_edge_rebinds_as_rows_beside_the_version_counts() {
    // An adapter's apply can report lock-edge binding moves beside the version changes.
    // Each rebind must surface as its own report row — carrying the dependent and the policy outcome
    // — while the version counts remain separate.
    let TmpRoot { guard: _g, root } = tmp_root();
    let fake = edge_reporting_fake(
        root,
        vec![
            diesel_rebind(
                Some("registry+https://github.com/rust-lang/crates.io-index".to_string()),
                EdgeBindingAction::Restored,
            ),
            diesel_rebind(
                Some("git+https://example.com/diesel#abcdef".to_string()),
                EdgeBindingAction::Restored,
            ),
            EdgeRebind {
                dependent: "arboard".to_string(),
                dependent_version: Version::new("3.6.1"),
                dependent_source: None,
                dependency: PackageId::new(GO, "windows-sys", Some(PROXY_SOURCE.into())),
                from: Version::new("v0.60.2"),
                from_source: Some(PROXY_SOURCE.into()),
                to: Version::new("v0.52.0"),
                action: EdgeBindingAction::Rebound,
                reason: None,
            },
        ],
    );
    let out = workspace(fake, Baseline::default()).upgrade(&opts()).await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 1);
    assert_eq!(out.summary.skipped, 0);
    assert_eq!(out.summary.errors, 0);
    assert_eq!(out.summary.edges_corrected, 2);
    assert_eq!(out.summary.edges_rebound, 1);
    assert_eq!(out.summary.edges_held, 0);
    assert_eq!(out.summary.edges_unaddressable, 0);
    assert_source_distinct_restorations(&out.items);

    let rebound = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "windows-sys")
        .expect("the uncorrected rebind must surface too — never silent");
    assert_eq!(
        rebound.edge.as_ref().expect("edge block").action,
        EdgeBindingAction::Rebound
    );
    assert!(
        rebound.applied,
        "the resolver-produced binding was committed"
    );

    // Edge rows sort after the applied rows: footnotes to the version changes above them.
    // Unwrap both positions first: `None < Some(_)` holds for Options, so comparing them raw
    // would pass vacuously with the applied row missing entirely.
    let a_position = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .position(|item| item.name == "a")
        .expect("the applied version row for `a` must be present");
    let uuid_position = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .position(|item| item.name == "uuid")
        .expect("an edge rebind row for `uuid` must be present");
    assert!(a_position < uuid_position);
}

/// Edge rebinds whose sources carry credentials in their user information, path, query and
/// fragment: a dependent from a Git remote whose edge moved in a sparse index with a token path,
/// a dependent from an index on an IPv6 host whose edge moved in crates.io, the same edge move in
/// two indexes on one host, and an edge that moved from one of those indexes to the Git remote.
fn secret_bearing_rebinds() -> Vec<EdgeRebind> {
    let crates_io = "registry+https://github.com/rust-lang/crates.io-index";
    let git = concat!(
        "git+https://user:USER-SECRET@git.example/GIT-TOKEN/diesel.git",
        "?branch=main#0123456789abcdef0123456789abcdef01234567"
    );
    let first_twin = "registry+https://twins.example/TWIN-A-TOKEN/index";
    let rebind =
        |dependent: &str, dependent_source: &str, dependency: &str, registry: &str| EdgeRebind {
            dependent: dependent.to_string(),
            dependent_version: Version::new("1.0.0"),
            dependent_source: Some(dependent_source.to_string()),
            dependency: PackageId::new(GO, dependency, Some(registry.to_string())),
            from: Version::new("v1.0.0"),
            from_source: Some(registry.to_string()),
            to: Version::new("v1.1.0"),
            action: EdgeBindingAction::Rebound,
            reason: None,
        };
    let source_move = EdgeRebind {
        dependent_source: None,
        from: Version::new("v1.0.0"),
        from_source: Some(first_twin.to_string()),
        to: Version::new("v2.0.0"),
        action: EdgeBindingAction::Unaddressable,
        reason: Some(EdgeReason::OutsideCratesIo),
        ..rebind("app", crates_io, "foo", git)
    };
    vec![
        rebind(
            "diesel",
            git,
            "uuid",
            "sparse+https://index.example/SPARSE-TOKEN/index/",
        ),
        rebind(
            "arboard",
            "sparse+https://[fd00::1]/IPV6-TOKEN/index/",
            "windows-sys",
            crates_io,
        ),
        rebind("serde_json", crates_io, "itoa", first_twin),
        rebind(
            "serde_json",
            crates_io,
            "itoa",
            "registry+https://twins.example/TWIN-B-TOKEN/index",
        ),
        source_move,
    ]
}

/// Edge rows name every source by a path-free label, in their JSON and in the rendered reason
/// alike, so a credential a private index or Git remote carries in its URL path never shows.
/// Two indexes on one host stay apart by report-local numbers, and crates.io stays `crates.io`.
#[tokio::test]
async fn edge_rows_name_sources_by_path_free_labels() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    let fake = edge_reporting_fake(root, secret_bearing_rebinds());

    let out = workspace(fake, Baseline::default()).upgrade(&opts()).await;

    // Each row names the dependency's and the dependent's source by its label.
    let mut rows: Vec<_> = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter_map(|item| {
            let edge = item.edge.as_ref()?;
            Some((
                item.name.as_str(),
                item.registry.as_deref(),
                edge.dependent_source.as_deref(),
                edge.detail.as_deref(),
            ))
        })
        .collect();
    rows.sort_unstable();
    assert_eq!(
        rows,
        [
            (
                "foo",
                Some("git:git.example"),
                None,
                Some(
                    r#"the edge resolves outside crates.io, which the edge policy does not correct; the binding target changed: "foo v1.0.0 (registry:twins.example#1)" → "foo v2.0.0 (git:git.example)""#
                ),
            ),
            (
                "itoa",
                Some("registry:twins.example#1"),
                Some("crates.io"),
                Some(
                    r#"the binding target changed: "itoa v1.0.0 (registry:twins.example#1)" → "itoa v1.1.0 (registry:twins.example#1)""#
                ),
            ),
            (
                "itoa",
                Some("registry:twins.example#2"),
                Some("crates.io"),
                Some(
                    r#"the binding target changed: "itoa v1.0.0 (registry:twins.example#2)" → "itoa v1.1.0 (registry:twins.example#2)""#
                ),
            ),
            (
                "uuid",
                Some("sparse:index.example"),
                Some("git:git.example"),
                Some(
                    r#"the binding target changed: "uuid v1.0.0 (sparse:index.example)" → "uuid v1.1.0 (sparse:index.example)""#
                ),
            ),
            (
                "windows-sys",
                Some("crates.io"),
                Some("sparse:[fd00::1]"),
                None
            ),
        ]
    );

    // Neither the serialized rows nor the rendered report show any part of a source's path,
    // user information, query or fragment.
    let json = serde_json::to_string(&out.items)?;
    let rendered = cooldown_render::tty::render_upgrade(
        &out.meta,
        &out.summary,
        &out.items,
        &out.warnings,
        &out.errors,
        &cooldown_render::tty::RenderOptions::default(),
    );
    assert!(
        rendered.contains(
            r#""foo v1.0.0 (registry:twins.example#1)" → "foo v2.0.0 (git:git.example)""#
        ),
        "{rendered}"
    );
    for secret in [
        "TOKEN",
        "USER-SECRET",
        "index/",
        "diesel.git",
        "branch",
        "0123456789abcdef",
        "https://",
    ] {
        assert!(!json.contains(secret), "{secret} in {json}");
        assert!(!rendered.contains(secret), "{secret} in {rendered}");
    }
    Ok(())
}

/// A binding that moves between two versions within one private index still names that index in
/// the terminal report, by its label: two members rebinding `foo` 1.x → 2.x, each in its own
/// private index, read as two moves in two indexes, and neither index's token shows.
#[tokio::test]
async fn the_terminal_report_names_the_private_index_a_binding_moved_within() {
    let rebind = |member: &str, index: &str| EdgeRebind {
        dependent: member.to_string(),
        dependent_version: Version::new("0.1.0"),
        dependent_source: None,
        dependency: PackageId::new(GO, "foo", Some(index.to_string())),
        from: Version::new("v1.0.0"),
        from_source: Some(index.to_string()),
        to: Version::new("v2.0.0"),
        action: EdgeBindingAction::Rebound,
        reason: None,
    };
    let TmpRoot { guard: _g, root } = tmp_root();
    let fake = edge_reporting_fake(
        root,
        vec![
            rebind("api", "sparse+https://first.example/FIRST-TOKEN/index/"),
            rebind("web", "sparse+https://second.example/SECOND-TOKEN/index/"),
        ],
    );

    let out = workspace(fake, Baseline::default()).upgrade(&opts()).await;
    let rendered = cooldown_render::tty::render_upgrade(
        &out.meta,
        &out.summary,
        &out.items,
        &out.warnings,
        &out.errors,
        &cooldown_render::tty::RenderOptions::default(),
    );

    for moved in [
        r#""foo v1.0.0 (sparse:first.example)" → "foo v2.0.0 (sparse:first.example)""#,
        r#""foo v1.0.0 (sparse:second.example)" → "foo v2.0.0 (sparse:second.example)""#,
    ] {
        assert!(rendered.contains(moved), "{moved} in {rendered}");
    }
    assert!(!rendered.contains("TOKEN"), "{rendered}");
}

/// The run's last audit, whose corrective policy could not verify a binding no row reports,
/// leaves the run incomplete under `--strict`, with one warning and no edge row.
#[tokio::test]
async fn an_unverifiable_edge_audit_fails_strict_without_a_row() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("unverifiable-edges"), b"").unwrap();
    let fake = edge_reporting_fake(root, Vec::new());

    let out = workspace(fake, Baseline::default())
        .upgrade(&RunOpts {
            strict: true,
            ..opts()
        })
        .await;

    assert!(
        out.items
            .iter()
            .filter_map(UpgradeRow::change)
            .all(|item| item.edge.is_none()),
        "{:?}",
        out.items
    );
    let unverified = out
        .warnings
        .iter()
        .filter(|warning| {
            warning
                .message
                .starts_with("the edge policy could not verify")
        })
        .count();
    assert_eq!(unverified, 1, "{:?}", out.warnings);
    assert_eq!(out.exit, Exit::Policy);
}

#[tokio::test]
async fn upgrade_fails_strict_when_an_edge_policy_is_incomplete() {
    // A withheld target or an unaddressable corrective-policy move makes the mutation incomplete
    // under `--strict`; without `--strict` either remains a truthful row with its reason.
    let TmpRoot { guard: _g, root } = tmp_root();
    let ws = workspace(
        incomplete_edge_fake(root, EdgeBindingAction::Held),
        Baseline::default(),
    );
    let out = ws.upgrade(&opts()).await;
    assert_eq!(
        out.exit,
        Exit::Ok,
        "without --strict a held edge only reports"
    );
    assert_eq!(out.summary.edges_held, 1);
    assert_eq!(out.summary.edges_corrected, 0);
    assert_eq!(out.summary.edges_unaddressable, 0);
    let held = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.edge.is_some())
        .expect("held row");
    assert!(!held.applied, "a withheld target was not committed");

    let TmpRoot {
        guard: _g2,
        root: strict_root,
    } = tmp_root();
    let strict_ws = workspace(
        incomplete_edge_fake(strict_root, EdgeBindingAction::Held),
        Baseline::default(),
    );
    let strict_out = strict_ws
        .upgrade(&RunOpts {
            strict: true,
            ..opts()
        })
        .await;
    assert_eq!(
        strict_out.exit,
        Exit::Policy,
        "a withheld correction is an incomplete mutation under --strict"
    );

    let TmpRoot {
        guard: _g3,
        root: unaddressable_root,
    } = tmp_root();
    let unaddressable_ws = workspace(
        incomplete_edge_fake(unaddressable_root, EdgeBindingAction::Unaddressable),
        Baseline::default(),
    );
    let unaddressable_out = unaddressable_ws
        .upgrade(&RunOpts {
            strict: true,
            ..opts()
        })
        .await;
    assert_eq!(unaddressable_out.exit, Exit::Policy);
    assert_eq!(unaddressable_out.summary.edges_held, 0);
    assert_eq!(unaddressable_out.summary.edges_unaddressable, 1);
    let unaddressable = unaddressable_out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.edge.is_some())
        .expect("unaddressable row");
    assert!(
        unaddressable.applied,
        "the resolver's observed edge move was committed even though policy could not address it"
    );
}

/// A move only the final edge normalization makes is the run's own, from the lock the run
/// started with to the one the normalization hands back, though no batch changed anything.
#[tokio::test]
async fn a_move_only_the_edge_normalization_made_is_reported() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("edge.snapshot"), b"run start").unwrap();
    std::fs::write(root.join("normalization-moves"), b"t v1.0.1").unwrap();
    let current = || rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None);
    let eco = fake(
        root,
        vec![dep("a", "v1.0.0", true)],
        vec![dep("t", "v1.0.0", false)],
        HashMap::from([
            ("a".to_string(), vec![current()]),
            ("t".to_string(), vec![current()]),
        ]),
        HashMap::from([("a".to_string(), current()), ("t".to_string(), current())]),
    );
    pair_the_lock(&eco);

    let out = workspace(eco, Baseline::default()).upgrade(&opts()).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    let moved: Vec<(&str, &str, &str)> = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter(|item| item.applied && item.edge.is_none())
        .map(|item| (item.name.as_str(), item.from.as_str(), item.to.as_str()))
        .collect();
    assert_eq!(moved, [("t", "v1.0.0", "v1.0.1")]);
}

/// A change no move proves is a removal of the version that left and an addition of the one that
/// arrived, with no `unpaired_move` warning: the summary counts them apart from the applied
/// version changes, and the run counts as having applied something.
#[tokio::test]
async fn a_change_no_move_proves_is_a_removal_and_an_addition() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("edge.snapshot"), b"run start").unwrap();
    std::fs::write(root.join("normalization-moves"), b"t v1.0.1").unwrap();
    std::fs::write(root.join("unproven-moves"), b"").unwrap();
    let current = || rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None);
    let eco = fake(
        root,
        vec![dep("a", "v1.0.0", true)],
        vec![dep("t", "v1.0.0", false)],
        HashMap::from([
            ("a".to_string(), vec![current()]),
            ("t".to_string(), vec![current()]),
        ]),
        HashMap::from([("a".to_string(), current()), ("t".to_string(), current())]),
    );
    pair_the_lock(&eco);

    let out = workspace(eco, Baseline::default()).upgrade(&opts()).await;

    let entry = |version: &str| LockEntry {
        name: "t".to_owned(),
        tool: "go".to_owned(),
        project: ".".to_owned(),
        registry: Some("proxy.example".to_owned()),
        version: version.to_owned(),
    };
    assert_eq!(
        out.items,
        [
            UpgradeRow::Removed(entry("v1.0.0")),
            UpgradeRow::Added(entry("v1.0.1")),
        ]
    );
    assert_eq!(
        (out.summary.applied, out.summary.added, out.summary.removed),
        (0, 1, 1)
    );
    assert!(out.meta.applied);
    assert!(
        out.warnings
            .iter()
            .all(|warning| warning.kind != DiagnosticKind::UnpairedMove),
        "{:?}",
        out.warnings
    );
}

#[tokio::test]
async fn final_edge_audit_replaces_superseded_batch_history() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("edge.snapshot"), b"run start").expect("edge snapshot");
    let mut held = diesel_rebind(None, EdgeBindingAction::Held);
    held.reason = Some(EdgeReason::VerificationFailed);
    let corrected = diesel_rebind(None, EdgeBindingAction::Canonicalized);
    let fake = edge_reporting_fake(root, vec![held, corrected]);

    let out = workspace(fake, Baseline::default())
        .upgrade(&RunOpts {
            strict: true,
            ..opts()
        })
        .await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.edges_held, 0);
    assert_eq!(out.summary.edges_corrected, 1);
    let edges: Vec<_> = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter_map(|item| item.edge.as_ref())
        .collect();
    std::assert_matches!(edges.as_slice(),
    [edge] if edge.action == EdgeBindingAction::Canonicalized);
}

/// A lock written after the final edge audit leaves the audit describing another lock: no edge
/// row reports it, the lock's one warning says its changes could not be compared, and a corrective
/// policy is incomplete under `--strict`.
#[tokio::test]
async fn a_lock_written_after_the_edge_audit_reports_no_edge_row() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("build-writes-lock"), br#"{"a":"v1.0.1"}"#).unwrap();
    let fake = edge_reporting_fake(root, vec![diesel_rebind(None, EdgeBindingAction::Rebound)]);

    let out = workspace(fake, Baseline::default())
        .upgrade(&RunOpts {
            strict: true,
            build: true,
            ..opts()
        })
        .await;

    assert!(
        out.items
            .iter()
            .filter_map(UpgradeRow::change)
            .all(|item| item.edge.is_none()),
        "{:?}",
        out.items
    );
    assert_eq!(out.summary.edges_rebound, 0);
    let warnings: Vec<&str> = out
        .warnings
        .iter()
        .filter(|warning| warning.path.as_deref() == Some("fake.lock"))
        .map(|warning| warning.message.as_str())
        .collect();
    assert_eq!(
        warnings,
        [
            "the changes to fake.lock could not be compared (it changed outside cooldown's checked writes), so no row reports them"
        ]
    );
    assert_eq!(out.exit, Exit::Policy);
}

/// A lock that cannot be compared reports none of its edge rows either, so no edge row stands
/// beside rows of a lock the report cannot describe, but a correction its audit withheld still
/// fails `--strict`, as the row would have.
#[tokio::test]
async fn an_uncompared_lock_withholds_its_edge_rows_but_not_their_strict_verdict() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("garbled-lock"), b"").unwrap();
    let mut held = diesel_rebind(None, EdgeBindingAction::Held);
    held.reason = Some(EdgeReason::VerificationFailed);
    let fake = edge_reporting_fake(root, vec![held]);

    let out = workspace(fake, Baseline::default())
        .upgrade(&RunOpts {
            strict: true,
            ..opts()
        })
        .await;

    assert!(
        out.items
            .iter()
            .filter_map(UpgradeRow::change)
            .all(|item| item.edge.is_none()),
        "{:?}",
        out.items
    );
    assert_eq!(out.summary.edges_held, 0);
    assert_eq!(out.exit, Exit::Policy);
}

/// A lock whose images do not parse gets one warning in fixed words: the parser's own message,
/// which quotes a source and the credential in its path, reaches no warning.
#[tokio::test]
async fn an_unparsable_lock_warns_without_quoting_its_parser() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("garbled-lock"), b"").unwrap();
    let fake = edge_reporting_fake(root, Vec::new());

    let out = workspace(fake, Baseline::default()).upgrade(&opts()).await;

    let warnings: Vec<&str> = out
        .warnings
        .iter()
        .filter(|warning| warning.path.as_deref() == Some("fake.lock"))
        .map(|warning| warning.message.as_str())
        .collect();
    assert_eq!(
        warnings,
        [
            "the changes to fake.lock could not be compared (one of its images could not be read), so no row reports them"
        ]
    );
    assert!(
        out.warnings
            .iter()
            .chain(&out.errors)
            .all(|diagnostic| !diagnostic.message.contains("bearer-secret")),
        "{:?}",
        out.warnings
    );
}

/// A failed edge normalization keeps what it wrote through the checked state the run owns, so
/// the moves the run made before it still have their rows.
#[tokio::test]
async fn a_failed_edge_normalization_keeps_the_runs_earlier_rows() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("normalization-moves"), b"t v1.0.1").unwrap();
    std::fs::write(root.join("fail-edge-normalization"), b"").unwrap();
    let fake = edge_reporting_fake(root, Vec::new());

    let out = workspace(fake, Baseline::default()).upgrade(&opts()).await;

    assert!(!out.errors.is_empty(), "the failure is reported");
    let moved: Vec<(&str, &str, &str)> = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter(|item| item.applied)
        .map(|item| (item.name.as_str(), item.from.as_str(), item.to.as_str()))
        .collect();
    assert_eq!(moved, [("a", "v1.0.0", "v1.1.0")]);
    assert!(
        out.warnings
            .iter()
            .all(|warning| !warning.message.contains("could not be compared")),
        "{:?}",
        out.warnings
    );
}

/// Releases for package "a": the current v1.0.0 plus a long-matured cross-major v2.0.0. `kind =
/// Major` makes v2.0.0 ineligible under a default (major-off) run yet adoptable under `--major`.
fn a_v1_and_matured_v2() -> Vec<Release> {
    vec![
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
        rel(
            "v2.0.0",
            1,
            Some("2026-01-15T00:00:00Z"),
            Some(UpdateKind::Major),
        ),
    ]
}

/// A fixture for package "a" locked at v1.0.0 with `a_releases`, placed as a direct dep (`direct`)
/// or a transitive one. Mirrors the dogfooding `fs4`/`toml_edit` case where `outdated` shows a
/// cross-major update but a default `upgrade` skips it.
fn major_update_fake(root: camino::Utf8PathBuf, direct: bool, a_releases: Vec<Release>) -> FakeEco {
    let mut releases = HashMap::new();
    releases.insert("a".to_string(), a_releases);
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    let (direct, transitive) = if direct {
        (vec![dep("a", "v1.0.0", true)], vec![])
    } else {
        (vec![], vec![dep("a", "v1.0.0", false)])
    };
    FakeEco {
        direct,
        transitive,
        fresh_transitive: None,
        releases,
        locked,
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    }
}

#[tokio::test]
async fn upgrade_surfaces_adoptable_major_update_held_back_by_default() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let ws = workspace(
        major_update_fake(root, true, a_v1_and_matured_v2()),
        Baseline::default(),
    );
    let out = ws.upgrade(&opts()).await;
    // Nothing is applied; the held-back cross-major counts as a skip (a `skipped` row whose Result is
    // `needs --major`)…
    assert_eq!(out.summary.applied, 0);
    assert_eq!(out.summary.skipped, 1);
    // …recorded as a held-back item the user can act on with `--major`.
    let held: Vec<_> = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter(|it| {
            it.skipped
                .as_ref()
                .is_some_and(|s| s.reason == SkipReason::NeedsMajor)
        })
        .collect();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].name, "a");
    assert_eq!(held[0].from, "v1.0.0");
    assert_eq!(held[0].to, "v2.0.0");
}

#[tokio::test]
async fn upgrade_major_adopts_the_update_instead_of_hinting() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let ws = workspace(
        major_update_fake(root, true, a_v1_and_matured_v2()),
        Baseline::default(),
    );
    let out = ws
        .upgrade(&RunOpts {
            allow_major: true,
            ..opts()
        })
        .await;
    // With `--major` the same update is adopted, not held back — so no `needs --major` item.
    assert_eq!(out.summary.applied, 1);
    assert_eq!(changes(&out.items)[0].to, "v2.0.0");
    assert!(
        !out.items.iter().filter_map(UpgradeRow::change).any(|it| {
            it.skipped
                .as_ref()
                .is_some_and(|s| s.reason == SkipReason::NeedsMajor)
        }),
        "no held-back item when --major adopts the update"
    );
}

#[tokio::test]
async fn upgrade_reports_a_matured_target_held_by_a_declared_bound() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = a_v1_and_matured_v2();
    releases[1].beyond_declared_bound = true;
    let mut fake = major_update_fake(root, true, releases);
    fake.direct[0].declared_bound = Some(">=1, <2".to_string());
    let out = workspace(fake, Baseline::default())
        .upgrade(&RunOpts {
            allow_major: true,
            strict: true,
            ..opts()
        })
        .await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 0);
    assert_eq!(out.summary.skipped, 1);
    let held = out
        .items
        .first()
        .and_then(UpgradeRow::change)
        .expect("bound-held row");
    assert_eq!(held.to, "v2.0.0");
    assert_eq!(
        held.skipped.as_ref().map(|skip| skip.reason),
        Some(SkipReason::DeclaredBoundHeld)
    );
    assert!(
        !out.items.iter().filter_map(UpgradeRow::change).any(|item| {
            item.skipped
                .as_ref()
                .is_some_and(|skip| skip.reason == SkipReason::NeedsMajor)
        })
    );
}

#[tokio::test]
async fn upgrade_applies_an_in_bound_update_and_reports_the_bound_held_major() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = vec![
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
        rel(
            "v1.1.0",
            1,
            Some("2026-01-10T00:00:00Z"),
            Some(UpdateKind::Minor),
        ),
        rel(
            "v2.0.0",
            2,
            Some("2026-01-15T00:00:00Z"),
            Some(UpdateKind::Major),
        ),
    ];
    releases[2].beyond_declared_bound = true;
    let mut fake = major_update_fake(root, true, releases);
    fake.direct[0].declared_bound = Some(">=1, <2".to_string());
    let out = workspace(fake, Baseline::default())
        .upgrade(&RunOpts {
            allow_major: true,
            ..opts()
        })
        .await;

    assert!(
        out.items
            .iter()
            .filter_map(UpgradeRow::change)
            .any(|item| item.applied && item.to == "v1.1.0")
    );
    assert!(out.items.iter().filter_map(UpgradeRow::change).any(|item| {
        item.to == "v2.0.0"
            && item
                .skipped
                .as_ref()
                .is_some_and(|skip| skip.reason == SkipReason::DeclaredBoundHeld)
    }));
}

/// A fake whose direct gems the real Bundler adapter reads from the Gemfile `lock`, whose
/// candidate `releases` the adapter's own declared-bound hook classifies, and whose writer
/// abilities are the real Bundler writer's.
async fn bundler_fake(
    root: Utf8PathBuf,
    lock: &str,
    mut releases: HashMap<String, Vec<Release>>,
    locked: HashMap<String, Release>,
) -> eyre::Result<FakeEco> {
    std::fs::write(root.join("Gemfile.lock"), lock)?;
    let cache = tempfile::tempdir()?;
    let bundler = cooldown_rubygems::BundlerTool::from_http(cooldown_registry::SharedHttp::new(
        cache.path(),
        cooldown_registry::HttpOptions::default(),
    )?);
    let project = Project {
        root: root.clone(),
        kind: cooldown_rubygems::BUNDLER_ID,
        manifest: root.join("Gemfile"),
        exclude_newer: None,
        exclude_newer_package: BTreeMap::new(),
        generated_members: GeneratedMembers::undeclared(),
    };
    let direct = bundler.dependencies(&project, DepScope::Direct).await?;
    for dependency in &direct {
        if let Some(candidates) = releases.get_mut(&dependency.package.name) {
            bundler.classify_for_project(dependency, &project, candidates);
        }
    }
    Ok(FakeEco {
        widens_declared_bounds: bundler.widens_declared_bounds(),
        repins_exact_pins: bundler.repins_exact_pins(),
        ..fake(root, direct, Vec::new(), releases, locked)
    })
}

/// A Bundler fake declaring `bounded (~> 1.8.0, != 1.8.9)` and `exact (= 1.2.3)`, with every
/// candidate matured.
async fn bundler_requirements_fake(root: Utf8PathBuf) -> eyre::Result<FakeEco> {
    let lock = indoc::indoc! {"
        GEM
          remote: https://rubygems.org/
          specs:
            bounded (1.8.0)
            exact (1.2.3)

        DEPENDENCIES
          bounded (~> 1.8.0, != 1.8.9)
          exact (= 1.2.3)
    "};
    let locked = |version| rel(version, 0, Some("2026-01-01T00:00:00Z"), None);
    let matured =
        |version, order, published, kind| rel(version, order, Some(published), Some(kind));
    let releases = HashMap::from([
        (
            "bounded".to_string(),
            vec![
                locked("1.8.0"),
                matured("1.8.5", 1, "2026-01-05T00:00:00Z", UpdateKind::Patch),
                matured("1.8.9", 2, "2026-01-10T00:00:00Z", UpdateKind::Patch),
                matured("1.14.5", 3, "2026-01-15T00:00:00Z", UpdateKind::Minor),
            ],
        ),
        (
            "exact".to_string(),
            vec![
                locked("1.2.3"),
                matured("1.3.0", 1, "2026-01-15T00:00:00Z", UpdateKind::Minor),
            ],
        ),
    ]);
    let locked = HashMap::from([
        ("bounded".to_string(), locked("1.8.0")),
        ("exact".to_string(), locked("1.2.3")),
    ]);
    bundler_fake(root, lock, releases, locked).await
}

/// A Bundler lock's `Gemfile` requirements steer planning through the adapter's own
/// declared-bound classification, with or without `--rewrite`, which cannot lift them.
/// `~> 1.8.0, != 1.8.9` plans the newest matured release inside the line, neither the excluded
/// 1.8.9 nor the 1.14.5 above the line, which the bound is reported to hold.
/// An exact pin reports its matured target as `pin_held` instead of planning it.
#[tokio::test]
async fn upgrade_plans_bundler_gems_inside_their_gemfile_requirements() -> eyre::Result<()> {
    for rewrite in [RewriteMode::Auto, RewriteMode::Always] {
        let TmpRoot { guard: _g, root } = tmp_root();
        let out = workspace(bundler_requirements_fake(root).await?, Baseline::default())
            .upgrade(&RunOpts { rewrite, ..opts() })
            .await;

        assert_eq!(out.exit, Exit::Ok, "{:?}", out.errors);
        // The bounded gem lands inside its line.
        assert!(
            out.items
                .iter()
                .filter_map(UpgradeRow::change)
                .any(|item| item.name == "bounded" && item.applied && item.to == "1.8.5"),
            "{rewrite:?}: {:?}",
            out.items
        );
        // The bound is named for the newer release, and the row tells the reader to loosen the
        // requirement rather than to pass `--rewrite`.
        let bound_held = out
            .items
            .iter()
            .filter_map(UpgradeRow::change)
            .filter(|item| item.name == "bounded" && item.to == "1.14.5")
            .find_map(|item| item.skipped.as_ref());
        assert_eq!(
            bound_held,
            Some(&SkippedInfo {
                reason: SkipReason::DeclaredBoundHeld,
                message: "held by the declared requirement `~> 1.8.0, != 1.8.9` in its manifest; \
                          loosen the requirement to adopt 1.14.5"
                    .to_string(),
                offending: None,
            }),
            "{rewrite:?}: {:?}",
            out.items
        );
        // The pinned gem is never planned, and its only row names the matured target the pin
        // holds back.
        let pinned: Vec<_> = out
            .items
            .iter()
            .filter_map(UpgradeRow::change)
            .filter(|item| item.name == "exact")
            .collect();
        let [held] = pinned.as_slice() else {
            panic!("{rewrite:?}: one pin-held row: {:?}", out.items);
        };
        assert_eq!(held.to, "1.3.0");
        assert_eq!(
            held.skipped.as_ref().map(|skip| skip.reason),
            Some(SkipReason::PinHeld)
        );

        // An offline `outdated` judges each row on its own, and reads `--rewrite` as the pass
        // would: the bound still holds the adoptable target inside it.
        let TmpRoot { guard: _g, root } = tmp_root();
        let report = workspace(bundler_requirements_fake(root).await?, Baseline::default())
            .outdated(&RunOpts {
                rewrite,
                offline: true,
                ..opts()
            })
            .await;
        let bounded = report
            .items
            .iter()
            .find(|item| item.name == "bounded")
            .ok_or_else(|| eyre::eyre!("{rewrite:?}: no bounded row: {:?}", report.items))?;
        assert_eq!(
            bounded.adoptable_target.as_deref(),
            Some("1.8.5"),
            "{rewrite:?}: {bounded:?}"
        );
    }
    Ok(())
}

/// Bundler's relock cannot repin a `Gemfile` pin, so even `fix --downgrade-pinned` leaves a
/// too-fresh `= 1.2.3` pin in place: the writer receives no downgrade, and the warning says to
/// lower the pin rather than to pass `--downgrade-pinned`.
#[tokio::test]
async fn fix_leaves_a_bundler_pin_it_cannot_repin_with_a_manual_hold_warning() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    let lock = indoc::indoc! {"
        GEM
          remote: https://rubygems.org/
          specs:
            exact (1.2.3)

        DEPENDENCIES
          exact (= 1.2.3)
    "};
    // 1.2.2 has matured; the locked 1.2.3 is a day old.
    let releases = vec![
        rel("1.2.2", 0, Some("2026-06-01T00:00:00Z"), None),
        rel(
            "1.2.3",
            1,
            Some("2026-06-16T00:00:00Z"),
            Some(UpdateKind::Patch),
        ),
    ];
    let locked = HashMap::from([("exact".to_string(), release_named(&releases, "1.2.3"))]);
    let fake = bundler_fake(
        root.clone(),
        lock,
        HashMap::from([("exact".to_string(), releases)]),
        locked,
    )
    .await?;
    std::fs::write(root.join("record-apply-batches"), b"")?;

    let out = workspace(fake, Baseline::default())
        .fix(&RunOpts {
            downgrade_pinned: true,
            ..opts()
        })
        .await;

    assert_eq!(out.summary.applied, 0, "{:?}", out.items);
    assert_eq!(
        std::fs::read_to_string(root.join("record-apply-batches"))?,
        "",
        "the writer must receive no downgrade"
    );
    let [warning] = out.warnings.as_slice() else {
        panic!("one pin warning: {:?}", out.warnings);
    };
    assert_eq!(
        warning.message,
        "exact@1.2.3 is pinned and younger than its cooldown; lower the pin in its manifest to downgrade it"
    );
    Ok(())
}

/// A fake whose dependencies the real Hex adapter reads from `mix_exs` and `mix_lock`, whose
/// candidate `releases` the adapter's own declared-bound hook classifies, and whose writer
/// abilities are the real Hex writer's.
async fn hex_fake(
    root: Utf8PathBuf,
    mix_exs: &str,
    mix_lock: &str,
    mut releases: HashMap<String, Vec<Release>>,
    locked: HashMap<String, Release>,
) -> eyre::Result<FakeEco> {
    std::fs::write(root.join("mix.exs"), mix_exs)?;
    std::fs::write(root.join("mix.lock"), mix_lock)?;
    let cache = tempfile::tempdir()?;
    let hex = cooldown_hex::HexTool::from_http(cooldown_registry::SharedHttp::new(
        cache.path(),
        cooldown_registry::HttpOptions::default(),
    )?);
    let project = Project {
        root: root.clone(),
        kind: cooldown_hex::HEX_ID,
        manifest: root.join("mix.exs"),
        exclude_newer: None,
        exclude_newer_package: BTreeMap::new(),
        generated_members: GeneratedMembers::undeclared(),
    };
    let (direct, transitive): (Vec<_>, Vec<_>) = hex
        .dependencies(&project, DepScope::Graph)
        .await?
        .into_iter()
        .partition(|dependency| dependency.direct);
    for dependency in direct.iter().chain(&transitive) {
        if let Some(candidates) = releases.get_mut(&dependency.package.name) {
            hex.classify_for_project(dependency, &project, candidates);
        }
    }
    Ok(FakeEco {
        widens_declared_bounds: hex.widens_declared_bounds(),
        repins_exact_pins: hex.repins_exact_pins(),
        ..fake(root, direct, transitive, releases, locked)
    })
}

/// A `mix.exs` whose `deps` function returns `deps`.
fn hex_mix_exs(deps: &str) -> String {
    indoc::formatdoc! {r#"
        defmodule Demo.MixProject do
          use Mix.Project
          def project do
            [app: :demo, version: "0.1.0", deps: deps()]
          end
          defp deps do
            [
              {deps}
            ]
          end
        end
    "#}
}

/// The `mix.lock` line locking the hex.pm release `app` at `version` with the dependency list
/// `deps`.
fn hex_lock_entry(app: &str, version: &str, deps: &str) -> String {
    format!(
        r#"  "{app}": {{:hex, :{app}, "{version}", "inner", [:mix], [{deps}], "hexpm", "outer"}},"#
    )
}

/// The `mix.exs` requirements hold planning: a `~> 1.1.0` dependency upgrades inside its line
/// whatever `--rewrite` says, since the relock never edits `mix.exs`, and a bare exact version
/// reads as the pin it is (#210).
#[tokio::test]
async fn upgrade_plans_hex_deps_inside_their_mix_exs_requirements() -> eyre::Result<()> {
    for rewrite in [RewriteMode::Auto, RewriteMode::Always] {
        let TmpRoot { guard: _g, root } = tmp_root();
        let lock = [
            "%{".to_string(),
            hex_lock_entry("bounded", "1.1.0", ""),
            hex_lock_entry("exact", "1.2.3", ""),
            "}".to_string(),
        ]
        .join("\n");
        let locked = |version| rel(version, 0, Some("2026-01-01T00:00:00Z"), None);
        let matured =
            |version, order, published, kind| rel(version, order, Some(published), Some(kind));
        let releases = HashMap::from([
            (
                "bounded".to_string(),
                vec![
                    locked("1.1.0"),
                    matured("1.1.2", 1, "2026-01-05T00:00:00Z", UpdateKind::Patch),
                    matured("1.2.1", 2, "2026-01-10T00:00:00Z", UpdateKind::Minor),
                ],
            ),
            (
                "exact".to_string(),
                vec![
                    locked("1.2.3"),
                    matured("1.3.0", 1, "2026-01-05T00:00:00Z", UpdateKind::Minor),
                ],
            ),
        ]);
        let locked = HashMap::from([
            ("bounded".to_string(), locked("1.1.0")),
            ("exact".to_string(), locked("1.2.3")),
        ]);
        let mix_exs = hex_mix_exs(r#"{:bounded, "~> 1.1.0"}, {:exact, "1.2.3"}"#);
        let out = workspace(
            hex_fake(root, &mix_exs, &lock, releases, locked).await?,
            Baseline::default(),
        )
        .upgrade(&RunOpts { rewrite, ..opts() })
        .await;

        assert_eq!(out.exit, Exit::Ok, "{:?}", out.errors);
        assert!(
            out.items
                .iter()
                .filter_map(UpgradeRow::change)
                .any(|item| item.name == "bounded" && item.applied && item.to == "1.1.2"),
            "{rewrite:?}: {:?}",
            out.items
        );
        let pinned: Vec<_> = out
            .items
            .iter()
            .filter_map(UpgradeRow::change)
            .filter(|item| item.name == "exact")
            .collect();
        let [held] = pinned.as_slice() else {
            panic!("{rewrite:?}: one pin-held row: {:?}", out.items);
        };
        assert_eq!(
            held.skipped.as_ref().map(|skip| skip.reason),
            Some(SkipReason::PinHeld)
        );
    }
    Ok(())
}

/// A transitive its parent pins exactly is held by that parent while the parent stays, and moves
/// with it: with only the child too fresh, the parent's `"2.0.1"` holds it, while with both too
/// fresh, `fix` matures them together rather than reading the child as held by the parent it is
/// about to move (#210).
#[tokio::test]
async fn a_hex_child_pinned_by_its_parent_moves_only_with_that_parent() -> eyre::Result<()> {
    let lock = [
        "%{".to_string(),
        hex_lock_entry("child", "2.0.1", ""),
        hex_lock_entry(
            "parent",
            "1.0.1",
            r#"{:child, "2.0.1", [hex: :child, repo: "hexpm", optional: false]}"#,
        ),
        "}".to_string(),
    ]
    .join("\n");
    let mix_exs = hex_mix_exs(r#"{:parent, "~> 1.0"}"#);
    let matured = |version| rel(version, 0, Some("2026-06-01T00:00:00Z"), None);
    let fresh = |version| {
        rel(
            version,
            1,
            Some("2026-06-16T00:00:00Z"),
            Some(UpdateKind::Patch),
        )
    };
    for parent_fresh in [false, true] {
        let TmpRoot { guard: _g, root } = tmp_root();
        let parent_locked = if parent_fresh {
            fresh("1.0.1")
        } else {
            matured("1.0.1")
        };
        let releases = HashMap::from([
            (
                "parent".to_string(),
                vec![matured("1.0.0"), parent_locked.clone()],
            ),
            ("child".to_string(), vec![matured("2.0.0"), fresh("2.0.1")]),
        ]);
        let locked = HashMap::from([
            ("parent".to_string(), parent_locked),
            ("child".to_string(), fresh("2.0.1")),
        ]);

        let out = workspace(
            hex_fake(root, &mix_exs, &lock, releases, locked).await?,
            Baseline::default(),
        )
        .fix(&opts())
        .await;

        let moved = |name: &str, to: &str| {
            out.items
                .iter()
                .filter_map(UpgradeRow::change)
                .any(|item| item.name == name && item.applied && item.to == to)
        };
        if parent_fresh {
            assert!(moved("parent", "1.0.0"), "{:?}", out.items);
            assert!(moved("child", "2.0.0"), "{:?}", out.items);
        } else {
            assert!(!moved("child", "2.0.0"), "{:?}", out.items);
            assert!(
                out.warnings
                    .iter()
                    .chain(&out.errors)
                    .any(|diagnostic| diagnostic.message.contains("parent")),
                "the parent must be named as the child's holder: {:?} {:?}",
                out.warnings,
                out.errors
            );
        }
    }
    Ok(())
}

/// Package `name` locked at `v1.0.0` with a matured in-line `v1.1.0`, declared exactly by the
/// members `app` and `cli`.
fn exactly_pinned(name: &str) -> Dependency {
    Dependency {
        pinned: true,
        members: vec![
            MemberRef {
                name: "app".to_string(),
                path: ".".to_string(),
            },
            MemberRef {
                name: "cli".to_string(),
                path: "cli".to_string(),
            },
        ],
        ..dep(name, "v1.0.0", true)
    }
}

/// A fixture of direct dependencies locked at `v1.0.0`, each with a matured minor `v1.1.0`.
fn matured_minor_fake(root: Utf8PathBuf, direct: Vec<Dependency>) -> FakeEco {
    let mut releases = HashMap::new();
    let mut locked = HashMap::new();
    for dependency in &direct {
        let name = dependency.package.name.clone();
        releases.insert(
            name.clone(),
            vec![
                rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
                rel(
                    "v1.1.0",
                    1,
                    Some("2026-01-15T00:00:00Z"),
                    Some(UpdateKind::Minor),
                ),
            ],
        );
        locked.insert(name, rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None));
    }
    fake(root, direct, Vec::new(), releases, locked)
}

/// The skip rows among `items` that report `name`.
fn skips_for<'a>(items: &'a [UpgradeRow], name: &str) -> Vec<&'a SkippedInfo> {
    items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter(|item| item.name == name)
        .filter_map(|item| item.skipped.as_ref())
        .collect()
}

/// A direct dependency its own exact pin holds below a matured target is listed, naming the pin,
/// the members declaring it and the target, instead of vanishing from the report.
/// Holding an authored pin is the author's choice, so a strict run still passes.
#[tokio::test]
async fn upgrade_reports_a_direct_dependency_its_exact_pin_holds() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let out = workspace(
        matured_minor_fake(root, vec![exactly_pinned("a")]),
        Baseline::default(),
    )
    .upgrade(&RunOpts {
        strict: true,
        ..opts()
    })
    .await;

    assert_eq!(out.exit, Exit::Ok, "{:?}", out.errors);
    assert_eq!(out.summary.applied, 0);
    assert_eq!(out.summary.skipped, 1);
    let [UpgradeRow::Change(held)] = out.items.as_slice() else {
        panic!("one pin-held row: {:?}", out.items);
    };
    assert_eq!((held.from.as_str(), held.to.as_str()), ("v1.0.0", "v1.1.0"));
    assert_eq!(
        held.skipped,
        Some(SkippedInfo {
            reason: SkipReason::PinHeld,
            message: "pinned to exactly v1.0.0 in app, cli; loosen the requirement to adopt v1.1.0"
                .to_string(),
            offending: None,
        })
    );
}

/// `--package` scopes the pin-held rows like every other row: an exact pin outside the selection
/// is not reported.
#[tokio::test]
async fn upgrade_reports_only_the_selected_packages_exact_pins() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let out = workspace(
        matured_minor_fake(root, vec![exactly_pinned("a"), exactly_pinned("b")]),
        Baseline::default(),
    )
    .upgrade(&RunOpts {
        package: vec![PatternGlob::new("a").expect("glob")],
        ..opts()
    })
    .await;

    assert_eq!(out.summary.skipped, 1, "{:?}", out.items);
    assert_eq!(
        skips_for(&out.items, "a")
            .iter()
            .map(|skip| skip.reason)
            .collect::<Vec<_>>(),
        [SkipReason::PinHeld]
    );
    assert!(skips_for(&out.items, "b").is_empty(), "{:?}", out.items);
}

/// A pin the lock does not show (npm's exact pin beside another member's range) leaves the
/// dependency movable, so the planner plans it and only the adapter's own `pin_held` row reports
/// it, once; beside it, a pin the lock shows gets the planner's row.
#[tokio::test]
async fn upgrade_reports_an_adapter_found_pin_once_beside_a_planner_found_one() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("hold-pin"), "mixed\n").expect("write hold-pin marker");
    let out = workspace(
        matured_minor_fake(
            root,
            vec![dep("mixed", "v1.0.0", true), exactly_pinned("pinned")],
        ),
        Baseline::default(),
    )
    .upgrade(&RunOpts {
        strict: true,
        ..opts()
    })
    .await;

    assert_eq!(out.exit, Exit::Ok, "{:?}", out.errors);
    assert_eq!(out.summary.applied, 0);
    let messages = |name: &str| {
        skips_for(&out.items, name)
            .iter()
            .map(|skip| (skip.reason, skip.message.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        messages("mixed"),
        [(
            SkipReason::PinHeld,
            "the exact pin v1.0.0 in devDependencies of package.json excludes v1.1.0".to_string()
        )]
    );
    assert_eq!(
        messages("pinned"),
        [(
            SkipReason::PinHeld,
            "pinned to exactly v1.0.0 in app, cli; loosen the requirement to adopt v1.1.0"
                .to_string()
        )]
    );
}

#[tokio::test]
async fn upgrade_does_not_report_a_bound_without_a_matured_target_beyond_it() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = a_v1_and_matured_v2();
    releases[1].published_at = Some(ts("2026-06-16T00:00:00Z"));
    releases[1].beyond_declared_bound = true;
    let mut fake = major_update_fake(root, true, releases);
    fake.direct[0].declared_bound = Some("<2".to_string());
    let out = workspace(fake, Baseline::default())
        .upgrade(&RunOpts {
            allow_major: true,
            ..opts()
        })
        .await;

    assert_eq!(out.items, []);
    assert_eq!(out.summary.skipped, 0);
}

#[tokio::test]
async fn upgrade_rewrite_crosses_a_declared_bound() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = a_v1_and_matured_v2();
    releases[1].beyond_declared_bound = true;
    let mut fake = major_update_fake(root, true, releases);
    fake.direct[0].declared_bound = Some("<2".to_string());
    let out = workspace(fake, Baseline::default())
        .upgrade(&RunOpts {
            allow_major: true,
            rewrite: RewriteMode::Always,
            ..opts()
        })
        .await;

    assert_eq!(out.summary.applied, 1);
    assert_eq!(changes(&out.items)[0].to, "v2.0.0");
    assert!(changes(&out.items)[0].skipped.is_none());
}

#[tokio::test]
async fn upgrade_reports_a_matured_target_held_by_max_major() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let fake = major_update_fake(root, true, a_v1_and_matured_v2());
    let mut ceiling = PolicyLayer::new(Origin::Repo("cooldown.toml".into()));
    let mut rule = Rule::new(Selector::Package {
        glob: PatternGlob::new("a").expect("glob"),
        tool: Some(GO),
    });
    rule.max_major = Some(1);
    ceiling.rules.push(rule);
    let out = workspace_with_layers(
        fake,
        Baseline::default(),
        vec![builtin_default_layer(), ceiling],
    )
    .upgrade(&RunOpts {
        allow_major: true,
        strict: true,
        ..opts()
    })
    .await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 0);
    assert_eq!(out.summary.skipped, 1);
    assert_eq!(changes(&out.items)[0].to, "v2.0.0");
    assert_eq!(
        changes(&out.items)[0]
            .skipped
            .as_ref()
            .map(|skip| skip.reason),
        Some(SkipReason::MaxMajorHeld)
    );
}

/// The releases of `a_v1_and_matured_v2` with the v2 major marked beyond the registry's `latest`
/// dist-tag — the fumadocs-core shape (a matured, stable major the registry's current `latest`
/// tag points below).
fn a_v1_and_matured_v2_above_the_tag() -> Vec<Release> {
    a_v1_and_matured_v2()
        .into_iter()
        .map(|mut release| {
            release.beyond_latest_tag = release.version == Version::new("v2.0.0");
            release
        })
        .collect()
}

#[tokio::test]
async fn upgrade_reports_a_matured_target_held_by_the_dist_tag() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let fake = major_update_fake(root, true, a_v1_and_matured_v2_above_the_tag());
    let out = workspace(fake, Baseline::default())
        .upgrade(&RunOpts {
            allow_major: true,
            strict: true,
            ..opts()
        })
        .await;

    // A dist-tag hold is conservative-correct — the maintainer's own tag says v2 is not current —
    // so it is reported, does not fail `--strict`, and nothing is applied.
    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 0);
    assert_eq!(out.summary.skipped, 1);
    assert_eq!(changes(&out.items)[0].to, "v2.0.0");
    assert_eq!(
        changes(&out.items)[0]
            .skipped
            .as_ref()
            .map(|skip| skip.reason),
        Some(SkipReason::DistTagHeld)
    );
}

#[tokio::test]
async fn upgrade_strict_passes_over_a_not_eligible_hold() {
    // The pnpm-catalog shape: the adapter holds the candidate `NotEligible` because cooldown has no
    // editable requirement to retarget (the pin lives in the catalog definition). The dep merely
    // stays on its already-matured older version — a permanent, conservative-correct hold that
    // `--strict` must not fail, or a catalog-using repo could never pass `upgrade --strict`.
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("hold-not-eligible"), "a\n").unwrap();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    let ws = workspace(
        fake(
            root.clone(),
            vec![dep("a", "v1.0.0", true)],
            Vec::new(),
            releases,
            locked,
        ),
        Baseline::default(),
    );

    let out = ws
        .upgrade(&RunOpts {
            strict: true,
            ..opts()
        })
        .await;

    assert_eq!(
        out.exit,
        Exit::Ok,
        "a NotEligible hold is a statement that cooldown cannot act, not an incomplete upgrade"
    );
    assert_eq!(out.summary.applied, 0);
    assert_eq!(out.summary.skipped, 1);
    assert_eq!(
        changes(&out.items)[0]
            .skipped
            .as_ref()
            .map(|skip| skip.reason),
        Some(SkipReason::NotEligible)
    );
}

#[tokio::test]
async fn fix_strict_still_fails_on_a_not_eligible_hold() {
    // Under `fix` the same NotEligible hold leaves a live cooldown violation in the graph — the
    // too-fresh pin stays — so strict keeps failing, consistent with fix's other unfixable holds
    // (graph-held, no matured older release).
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("hold-not-eligible"), "a\n").unwrap();
    let package_releases = too_fresh_fix_releases();
    let mut releases = HashMap::new();
    releases.insert("a".to_string(), package_releases.clone());
    let mut locked = HashMap::new();
    locked.insert("a".to_string(), release_named(&package_releases, "v1.0.2"));
    let ws = workspace(
        fake(
            root.clone(),
            vec![dep("a", "v1.0.2", true)],
            Vec::new(),
            releases,
            locked,
        ),
        Baseline::default(),
    );

    let out = ws
        .fix(&RunOpts {
            strict: true,
            ..opts()
        })
        .await;

    assert_eq!(out.exit, Exit::Policy);
    assert_eq!(out.summary.applied, 0);
    assert_eq!(
        changes(&out.items)[0]
            .skipped
            .as_ref()
            .map(|skip| skip.reason),
        Some(SkipReason::NotEligible)
    );
}

#[tokio::test]
async fn upgrade_ignoring_dist_tags_crosses_the_tag() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let fake = major_update_fake(root, true, a_v1_and_matured_v2_above_the_tag());
    let out = workspace(fake, Baseline::default())
        .upgrade(&RunOpts {
            allow_major: true,
            ignore_dist_tags: true,
            ..opts()
        })
        .await;

    assert_eq!(out.summary.applied, 1);
    assert_eq!(changes(&out.items)[0].to, "v2.0.0");
    assert!(changes(&out.items)[0].skipped.is_none());
}

#[tokio::test]
async fn outdated_holds_a_major_above_the_tag_with_the_dist_tag_named() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let fake = major_update_fake(root, true, a_v1_and_matured_v2_above_the_tag());
    let out = workspace(fake, Baseline::default())
        .outdated(&RunOpts {
            allow_major: true,
            ..opts()
        })
        .await;

    let row = out.items.first().expect("the held row");
    assert_eq!(row.status, OutdatedStatus::Held);
    // The hold names the version the registry's `latest` tag recommends (the current pin here), and
    // the newest existing version stays visible as context.
    assert_eq!(
        row.held_by.as_ref().map(|held| held.reason().clone()),
        Some(HeldReason::DistTag("v1.0.0".to_string()))
    );
    assert_eq!(
        row.latest.as_ref().map(|latest| latest.version.as_str()),
        Some("v2.0.0")
    );
    assert!(row.adoptable_target.is_none());
}

#[tokio::test]
async fn upgrade_major_crosses_a_direct_but_not_a_transitive() {
    // `--major` rewrites a *direct* dep's manifest constraint across a major boundary, but a
    // transitive dep has no editable constraint and the resolver would reject an independent
    // cross-major bump — so it is capped to its current major. Tool-agnostic: proven on the fake
    // adapter, so it holds for every tool that reports `direct` correctly.
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert("a".to_string(), a_v1_and_matured_v2());
    releases.insert("t".to_string(), a_v1_and_matured_v2());
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert(
        "t".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );

    let ws = workspace(
        fake(
            root,
            vec![dep("a", "v1.0.0", true)],
            vec![dep("t", "v1.0.0", false)],
            releases,
            locked,
        ),
        Baseline::default(),
    );
    let out = ws
        .upgrade(&RunOpts {
            allow_major: true,
            ..opts()
        })
        .await;

    // The direct dep crosses the major boundary.
    let a = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|it| it.name == "a")
        .expect("a planned");
    assert_eq!(a.to, "v2.0.0");
    assert!(a.applied);
    // The transitive dep is not carried across the major — it produces no item at all.
    assert!(
        !out.items
            .iter()
            .filter_map(UpgradeRow::change)
            .any(|it| it.name == "t"),
        "a transitive must not be cross-major'd under --major: {:?}",
        out.items
    );
}

#[tokio::test]
async fn upgrade_does_not_hint_a_transitive_major_update() {
    // Only a directly-declared dep can be adopted by `--major` (it rewrites a manifest constraint),
    // so a transitive cross-major must never be hinted — `cooldown upgrade --major -p <transitive>`
    // would do nothing. The dep is in scope (graph) but `dep.direct` is false.
    let TmpRoot { guard: _g, root } = tmp_root();
    let ws = workspace(
        major_update_fake(root, false, a_v1_and_matured_v2()),
        Baseline::default(),
    );
    let out = ws.upgrade(&opts()).await;
    assert!(
        !out.items.iter().filter_map(UpgradeRow::change).any(|it| {
            it.skipped
                .as_ref()
                .is_some_and(|s| s.reason == SkipReason::NeedsMajor)
        }),
        "a transitive major update must not be flagged"
    );
}

#[tokio::test]
async fn upgrade_applies_the_in_range_update_and_still_hints_the_major() {
    // A dep with both a matured in-range minor (v1.1.0) and a matured cross-major (v2.0.0): the
    // default run adopts the minor and still surfaces the major as a separate hint. The hint's `to`
    // is the major (not the just-applied minor) — the `!=` guard keeps them distinct.
    let TmpRoot { guard: _g, root } = tmp_root();
    let releases = vec![
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
        rel(
            "v1.1.0",
            1,
            Some("2026-01-10T00:00:00Z"),
            Some(UpdateKind::Minor),
        ),
        rel(
            "v2.0.0",
            2,
            Some("2026-01-15T00:00:00Z"),
            Some(UpdateKind::Major),
        ),
    ];
    let ws = workspace(major_update_fake(root, true, releases), Baseline::default());
    let out = ws.upgrade(&opts()).await;
    assert_eq!(out.summary.applied, 1);
    assert!(
        out.items
            .iter()
            .filter_map(UpgradeRow::change)
            .any(|it| it.applied && it.to == "v1.1.0")
    );
    // The major is still flagged as `needs --major` (to = the major, not the just-applied minor),
    // and is informational — not counted in the skipped tally.
    let held: Vec<_> = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter(|it| {
            it.skipped
                .as_ref()
                .is_some_and(|s| s.reason == SkipReason::NeedsMajor)
        })
        .collect();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].from, "v1.0.0");
    assert_eq!(held[0].to, "v2.0.0");
    // The held-back major counts as a skip (the renderer breaks out the "need --major" subset).
    assert_eq!(out.summary.skipped, 1);
}

#[tokio::test]
async fn fix_downgrades_too_fresh_direct_to_newest_matured() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let package_releases = too_fresh_fix_releases();
    let mut releases = HashMap::new();
    releases.insert("a".to_string(), package_releases.clone());
    let mut locked = HashMap::new();
    locked.insert("a".to_string(), release_named(&package_releases, "v1.0.2"));
    let ws = workspace(
        fake(
            root,
            vec![dep("a", "v1.0.2", true)],
            Vec::new(),
            releases,
            locked,
        ),
        Baseline::default(),
    );

    let out = ws.fix(&opts()).await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 1);
    assert_eq!(out.summary.skipped, 0);
    assert_eq!(out.warnings, []);
    assert_eq!(changes(&out.items)[0].name, "a");
    assert_eq!(changes(&out.items)[0].from, "v1.0.2");
    assert_eq!(changes(&out.items)[0].to, "v1.0.1");
    assert!(changes(&out.items)[0].applied);
    // The rollback is flagged a downgrade (so the report says "downgraded", not "upgraded").
    assert!(changes(&out.items)[0].downgrade);
}

#[tokio::test]
async fn fix_downgrades_two_simultaneously_too_fresh_deps_in_one_batch() {
    // Both direct deps are younger than the window, so a single `fix` round plans both and applies
    // them as one batch (the joint, ceiling-constrained resolve). Each is a legitimate downgrade of a
    // too-fresh dep; neither must be reported as a conflict because the other also moved backward —
    // the regression the earlier collateral-downgrade guard introduced, where a fix that matured two
    // deps together was rolled back as a false conflict.
    let TmpRoot { guard: _g, root } = tmp_root();
    let package_releases = too_fresh_fix_releases();
    let mut releases = HashMap::new();
    releases.insert("a".to_string(), package_releases.clone());
    releases.insert("b".to_string(), package_releases.clone());
    let mut locked = HashMap::new();
    locked.insert("a".to_string(), release_named(&package_releases, "v1.0.2"));
    locked.insert("b".to_string(), release_named(&package_releases, "v1.0.2"));
    let ws = workspace(
        fake(
            root,
            vec![dep("a", "v1.0.2", true), dep("b", "v1.0.2", true)],
            Vec::new(),
            releases,
            locked,
        ),
        Baseline::default(),
    );

    let out = ws.fix(&opts()).await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 2);
    assert_eq!(out.summary.skipped, 0);
    assert_eq!(out.warnings, []);
    for name in ["a", "b"] {
        let item = out
            .items
            .iter()
            .filter_map(UpgradeRow::change)
            .find(|item| item.name == name)
            .expect(name);
        assert_eq!(item.from, "v1.0.2");
        assert_eq!(item.to, "v1.0.1");
        assert!(item.applied);
        assert!(item.downgrade);
    }
}

#[tokio::test]
async fn fix_warns_and_leaves_exact_pin_unless_opted_in() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let package_releases = too_fresh_fix_releases();
    let mut releases = HashMap::new();
    releases.insert("a".to_string(), package_releases.clone());
    let mut locked = HashMap::new();
    locked.insert("a".to_string(), release_named(&package_releases, "v1.0.2"));
    let mut pinned = dep("a", "v1.0.2", true);
    pinned.pinned = true;
    let ws = workspace(
        fake(root, vec![pinned], Vec::new(), releases, locked),
        Baseline::default(),
    );

    let out = ws.fix(&opts()).await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 0);
    assert_eq!(out.items, []);
    assert_eq!(out.warnings.len(), 1);
    assert_eq!(out.warnings[0].kind, DiagnosticKind::Held);
    assert!(out.warnings[0].message.contains("--downgrade-pinned"));
}

#[tokio::test]
async fn fix_strict_fails_when_a_violation_is_left_unresolved() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let package_releases = too_fresh_fix_releases();
    let mut releases = HashMap::new();
    releases.insert("a".to_string(), package_releases.clone());
    let mut locked = HashMap::new();
    locked.insert("a".to_string(), release_named(&package_releases, "v1.0.2"));
    let mut pinned = dep("a", "v1.0.2", true);
    pinned.pinned = true;
    let ws = workspace(
        fake(root, vec![pinned], Vec::new(), releases, locked),
        Baseline::default(),
    );
    let mut opts = opts();
    opts.strict = true;

    let out = ws.fix(&opts).await;

    assert_eq!(out.exit, Exit::Policy);
    assert_eq!(out.summary.applied, 0);
    assert_eq!(out.items, []);
    assert_eq!(out.warnings.len(), 1);
    assert_eq!(out.warnings[0].kind, DiagnosticKind::Held);
}

/// The lock can date a package that no registry lists for cooldown, such as a private one. `check`
/// rejects it when it is too young, so `fix` holds it instead of finding nothing to do.
#[tokio::test]
async fn fix_holds_a_violation_whose_releases_nobody_lists() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let young = release_named(&too_fresh_fix_releases(), "v1.0.2");
    let locked = HashMap::from([("a".to_string(), young)]);
    let ws = workspace(
        fake(
            root,
            vec![dep("a", "v1.0.2", true)],
            Vec::new(),
            HashMap::new(),
            locked,
        ),
        Baseline::default(),
    );
    let mut opts = opts();
    opts.strict = true;

    let out = ws.fix(&opts).await;

    assert_eq!(out.exit, Exit::Policy);
    assert_eq!(out.items, []);
    assert_eq!(out.warnings.len(), 1);
    assert_eq!(out.warnings[0].kind, DiagnosticKind::Held);
    assert_eq!(out.warnings[0].package.as_deref(), Some("a"));
}

#[tokio::test]
async fn fix_downgrades_exact_pin_when_opted_in() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let package_releases = too_fresh_fix_releases();
    let mut releases = HashMap::new();
    releases.insert("a".to_string(), package_releases.clone());
    let mut locked = HashMap::new();
    locked.insert("a".to_string(), release_named(&package_releases, "v1.0.2"));
    let mut pinned = dep("a", "v1.0.2", true);
    pinned.pinned = true;
    let ws = workspace(
        fake(root, vec![pinned], Vec::new(), releases, locked),
        Baseline::default(),
    );
    let mut opts = opts();
    opts.downgrade_pinned = true;

    let out = ws.fix(&opts).await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 1);
    assert_eq!(changes(&out.items)[0].to, "v1.0.1");
}

#[tokio::test]
async fn fix_warns_and_leaves_graph_held_violation() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let package_releases = too_fresh_fix_releases();
    let mut releases = HashMap::new();
    releases.insert("a".to_string(), package_releases.clone());
    let mut locked = HashMap::new();
    locked.insert("a".to_string(), release_named(&package_releases, "v1.0.2"));
    let mut held = dep("a", "v1.0.2", true);
    held.graph_floor = Some(Version::new("v1.0.2"));
    let ws = workspace(
        fake(root, vec![held], Vec::new(), releases, locked),
        Baseline::default(),
    );

    let out = ws.fix(&opts()).await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 0);
    assert_eq!(out.items, []);
    assert_eq!(out.warnings.len(), 1);
    assert_eq!(out.warnings[0].kind, DiagnosticKind::Held);
    assert!(
        out.warnings[0]
            .message
            .contains("the resolved graph excludes v1.0.1"),
        "{}",
        out.warnings[0].message
    );
}

/// The circular-hold discount through the `fix` planning entry: two violations flooring each
/// other at their fresh versions are a family holding itself in place — the hold is conditioned
/// on the resolution being fixed, so both must be planned and downgraded, where the collapsed
/// floors alone would warn each member graph-held (the previous test's shape, member by member).
#[tokio::test]
async fn fix_plans_a_mutually_held_family_through_the_discount() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let package_releases = too_fresh_fix_releases();
    let mut releases = HashMap::new();
    releases.insert("a".to_string(), package_releases.clone());
    releases.insert("b".to_string(), package_releases.clone());
    let mut locked = HashMap::new();
    locked.insert("a".to_string(), release_named(&package_releases, "v1.0.2"));
    locked.insert("b".to_string(), release_named(&package_releases, "v1.0.2"));
    let mut a = dep("a", "v1.0.2", true);
    a.graph_floor = Some(Version::new("v1.0.2"));
    a.hold_edges = vec![floor_edge("b", "v1.0.2", "~1.0.2", "v1.0.2")];
    let mut b = dep("b", "v1.0.2", true);
    b.graph_floor = Some(Version::new("v1.0.2"));
    b.hold_edges = vec![floor_edge("a", "v1.0.2", "~1.0.2", "v1.0.2")];
    let ws = workspace(
        fake(root, vec![a, b], Vec::new(), releases, locked),
        Baseline::default(),
    );

    let out = ws.fix(&opts()).await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 2, "both family members move");
    assert!(
        out.warnings.is_empty(),
        "no member may be reported graph-held: {:?}",
        out.warnings
    );
    for name in ["a", "b"] {
        let item = out
            .items
            .iter()
            .filter_map(UpgradeRow::change)
            .find(|item| item.name == name)
            .expect(name);
        assert_eq!(
            item.to, "v1.0.1",
            "{name} matures to the newest matured release"
        );
    }
}

/// Release line for the discount/advisory seam: the locked `v1.0.2` and its predecessor `v1.0.1`
/// both carry the advisory's patch, and `v1.0.1` sits in the gap between the two windows — older
/// than the 1-day security window, younger than the ordinary 7-day one. Which of them a rollback
/// can reach is therefore decided entirely by which window the verdict was judged under.
fn advised_fix_releases() -> Vec<Release> {
    vec![
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
        rel(
            "v1.0.1",
            1,
            Some("2026-06-14T00:00:00Z"),
            Some(UpdateKind::Patch),
        ),
        rel(
            "v1.0.2",
            2,
            Some("2026-06-16T12:00:00Z"),
            Some(UpdateKind::Patch),
        ),
    ]
}

/// The circular-hold discount and the security window meet here, and the seam between them is the
/// re-judged verdict: discounting a family's mutual floors forces `fix` to evaluate each member a
/// second time, and that second pass must carry the same advisory context as the first.
///
/// Both members are locked on `v1.0.2`, a patched release too fresh even for the shortened window,
/// so both are violations that hold each other at their fresh versions. Under the security window
/// the rollback reaches `v1.0.1` — the other patched release, and itself compliant once judged
/// under that same window. Judged under the ordinary 7-day window instead, `v1.0.1` is invisible
/// and the rollback falls through to `v1.0.0`, the one release the advisory still affects: losing
/// the context on the second pass would quietly downgrade a security fix into a vulnerable
/// version.
#[tokio::test]
async fn fix_discounting_a_family_keeps_the_security_window_on_the_re_judged_verdict() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let package_releases = advised_fix_releases();
    let mut releases = HashMap::new();
    releases.insert("a".to_string(), package_releases.clone());
    releases.insert("b".to_string(), package_releases.clone());
    let mut locked = HashMap::new();
    locked.insert("a".to_string(), release_named(&package_releases, "v1.0.2"));
    locked.insert("b".to_string(), release_named(&package_releases, "v1.0.2"));
    let mut a = dep("a", "v1.0.2", true);
    a.graph_floor = Some(Version::new("v1.0.2"));
    a.hold_edges = vec![floor_edge("b", "v1.0.2", "~1.0.2", "v1.0.2")];
    let mut b = dep("b", "v1.0.2", true);
    b.graph_floor = Some(Version::new("v1.0.2"));
    b.hold_edges = vec![floor_edge("a", "v1.0.2", "~1.0.2", "v1.0.2")];
    let feed = Arc::new(StaticAdvisories {
        advisories: vec![
            (
                "a".to_string(),
                ghsa_fixed_by_either("GHSA-A", "v1.0.1", "v1.0.2"),
            ),
            (
                "b".to_string(),
                ghsa_fixed_by_either("GHSA-B", "v1.0.1", "v1.0.2"),
            ),
        ],
        stale: false,
        unreachable: false,
    });
    let ws = workspace_with_layers(
        fake(root, vec![a, b], Vec::new(), releases, locked),
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(feed);

    let out = ws.fix(&opts()).await;

    assert_eq!(out.exit, Exit::Ok);
    assert!(out.errors.is_empty(), "errors: {:?}", out.errors);
    assert_eq!(
        out.summary.applied, 2,
        "both family members move: {:?}",
        out.items
    );
    assert!(
        out.warnings.is_empty(),
        "no member may be reported graph-held: {:?}",
        out.warnings
    );
    for name in ["a", "b"] {
        let item = out
            .items
            .iter()
            .filter_map(UpgradeRow::change)
            .find(|item| item.name == name)
            .expect(name);
        assert_eq!(
            item.to, "v1.0.1",
            "{name} rolls back to the other patched release, not past the advisory's fix"
        );
    }
}

/// A genuine hold through the `fix` planning entry: the floor comes from a *compliant* requirer
/// (absent from the violation set), so the violation stays in place and the warning names that
/// requirer and its requirement instead of the generic graph-held text.
#[tokio::test]
async fn fix_warning_names_the_compliant_holder() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let package_releases = too_fresh_fix_releases();
    let mut releases = HashMap::new();
    releases.insert("a".to_string(), package_releases.clone());
    let mut locked = HashMap::new();
    locked.insert("a".to_string(), release_named(&package_releases, "v1.0.2"));
    let mut held = dep("a", "v1.0.2", true);
    held.graph_floor = Some(Version::new("v1.0.2"));
    held.hold_edges = vec![floor_edge("anchor", "v2.0.0", "^1.0.2", "v1.0.2")];
    let ws = workspace(
        fake(root, vec![held], Vec::new(), releases, locked),
        Baseline::default(),
    );

    let out = ws.fix(&opts()).await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 0);
    assert_eq!(out.items, []);
    assert_eq!(out.warnings.len(), 1);
    assert_eq!(out.warnings[0].kind, DiagnosticKind::Held);
    assert!(
        out.warnings[0]
            .message
            .contains("anchor v2.0.0 requires `^1.0.2`"),
        "the warning names the compliant holder: {}",
        out.warnings[0].message
    );
}

/// The discount set holds only *movable* violations: a transitive `--transitive allow` leaves in
/// place keeps flooring its dependents exactly like a compliant requirer — discounting it would
/// plan changes whose only landing path is moving the very node the flag promised to keep.
#[tokio::test]
async fn fix_transitive_allow_keeps_the_allow_gated_hold() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let package_releases = too_fresh_fix_releases();
    let mut releases = HashMap::new();
    releases.insert("d".to_string(), package_releases.clone());
    releases.insert("t".to_string(), package_releases.clone());
    let mut locked = HashMap::new();
    locked.insert("d".to_string(), release_named(&package_releases, "v1.0.2"));
    locked.insert("t".to_string(), release_named(&package_releases, "v1.0.2"));
    // Direct violation `d` is held at its fresh version by transitive violation `t`.
    let mut held = dep("d", "v1.0.2", true);
    held.graph_floor = Some(Version::new("v1.0.2"));
    held.hold_edges = vec![floor_edge("t", "v1.0.2", "~1.0.2", "v1.0.2")];
    let ws = workspace(
        fake(
            root,
            vec![held],
            vec![dep("t", "v1.0.2", false)],
            releases,
            locked,
        ),
        Baseline::default(),
    );
    let mut allow = opts();
    allow.transitive_mode = cooldown::app::TransitiveGate::Allow;

    let out = ws.fix(&allow).await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 0, "nothing may move: {:?}", out.items);
    // `t` is reported left-in-place by the flag; `d` stays held — and the hold is genuine now
    // (its requirer is excluded from the discount), so the warning names `t`.
    assert_eq!(out.warnings.len(), 2);
    assert!(
        out.warnings.iter().any(|warning| warning
            .message
            .contains("left in place by --transitive allow")),
        "{:?}",
        out.warnings
    );
    assert!(
        out.warnings
            .iter()
            .any(|warning| warning.message.contains("t v1.0.2 requires `~1.0.2`")),
        "{:?}",
        out.warnings
    );
}

/// The other direction of the movable-violations rule: a violation with no matured older release
/// stays in the discount set — whether it can move is the resolver's call, and the fresh-era-only
/// crate that simply drops out once its family moves (the `icu_locale_fallback` shape) depends on
/// its edges being discounted.
#[tokio::test]
async fn fix_discounts_a_hold_from_an_untargetable_violation() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let package_releases = too_fresh_fix_releases();
    let mut releases = HashMap::new();
    // `x` exists only at its fresh version: a violation with no matured target.
    releases.insert(
        "x".to_string(),
        vec![rel("v1.0.2", 0, Some("2026-06-16T00:00:00Z"), None)],
    );
    releases.insert("y".to_string(), package_releases.clone());
    let mut locked = HashMap::new();
    locked.insert(
        "x".to_string(),
        rel("v1.0.2", 0, Some("2026-06-16T00:00:00Z"), None),
    );
    locked.insert("y".to_string(), release_named(&package_releases, "v1.0.2"));
    let mut held = dep("y", "v1.0.2", true);
    held.graph_floor = Some(Version::new("v1.0.2"));
    held.hold_edges = vec![floor_edge("x", "v1.0.2", "~1.0.2", "v1.0.2")];
    let ws = workspace(
        fake(
            root,
            vec![dep("x", "v1.0.2", true), held],
            Vec::new(),
            releases,
            locked,
        ),
        Baseline::default(),
    );

    let out = ws.fix(&opts()).await;

    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(
        out.summary.applied, 1,
        "the held violation moves: {:?}",
        out.items
    );
    let unblocked = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "y")
        .expect("y");
    assert_eq!(unblocked.to, "v1.0.1");
    // `x` itself remains: no matured release exists for it.
    assert!(
        out.warnings.iter().any(|warning| warning
            .message
            .contains("no older version is known to have matured")),
        "{:?}",
        out.warnings
    );
}

/// The pinned half of the movable-violations rule: a pin left alone without `--downgrade-pinned`
/// keeps flooring its dependents like a compliant requirer (the held dep's warning names it),
/// while `--downgrade-pinned` puts the pin into the discount set and both violations plan.
#[tokio::test]
async fn fix_pinned_hold_follows_the_downgrade_pinned_flag() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let package_releases = too_fresh_fix_releases();
    let mut releases = HashMap::new();
    releases.insert("p".to_string(), package_releases.clone());
    releases.insert("v".to_string(), package_releases.clone());
    let mut locked = HashMap::new();
    locked.insert("p".to_string(), release_named(&package_releases, "v1.0.2"));
    locked.insert("v".to_string(), release_named(&package_releases, "v1.0.2"));
    let make = || {
        let mut pinned = dep("p", "v1.0.2", true);
        pinned.pinned = true;
        let mut held = dep("v", "v1.0.2", true);
        held.graph_floor = Some(Version::new("v1.0.2"));
        held.hold_edges = vec![floor_edge("p", "v1.0.2", "~1.0.2", "v1.0.2")];
        workspace(
            fake(
                root.clone(),
                vec![pinned, held],
                Vec::new(),
                releases.clone(),
                locked.clone(),
            ),
            Baseline::default(),
        )
    };

    // Default: the pin is not movable, so its floor on `v` is a genuine hold — nothing moves,
    // `p` warns as pinned, and `v`'s warning names `p` as the holder.
    let out = make().fix(&opts()).await;
    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 0, "{:?}", out.items);
    assert_eq!(out.warnings.len(), 2);
    assert!(
        out.warnings
            .iter()
            .any(|warning| warning.message.contains("rerun with --downgrade-pinned")),
        "{:?}",
        out.warnings
    );
    assert!(
        out.warnings
            .iter()
            .any(|warning| warning.message.contains("p v1.0.2 requires `~1.0.2`")),
        "{:?}",
        out.warnings
    );

    // --downgrade-pinned: the pin joins the discount set, unblocking `v`; both mature.
    let mut with_pinned = opts();
    with_pinned.downgrade_pinned = true;
    let out = make().fix(&with_pinned).await;
    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 2, "{:?}", out.items);
    for name in ["p", "v"] {
        let item = out
            .items
            .iter()
            .filter_map(UpgradeRow::change)
            .find(|item| item.name == name)
            .expect(name);
        assert_eq!(item.to, "v1.0.1");
    }
}

/// Only `fix --downgrade-pinned` hands the adapter the permission to rewrite pins: a plain `fix`
/// and an `upgrade` plan their moves without it, so an adapter holds a move off a manifest pin the
/// lock does not show instead of rewriting the pin.
#[tokio::test]
async fn only_fix_downgrade_pinned_lets_the_adapter_rewrite_pins() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let package_releases = too_fresh_fix_releases();
    let mut releases = HashMap::new();
    releases.insert("a".to_string(), package_releases.clone());
    let mut locked = HashMap::new();
    locked.insert("a".to_string(), release_named(&package_releases, "v1.0.2"));
    let recorder = root.join("record-rewrite-pins");
    let run = |downgrade_pinned: bool| {
        let root = root.clone();
        let releases = releases.clone();
        let locked = locked.clone();
        let recorder = recorder.clone();
        async move {
            std::fs::write(&recorder, b"").unwrap();
            let ws = workspace(
                fake(
                    root,
                    vec![dep("a", "v1.0.2", true)],
                    Vec::new(),
                    releases,
                    locked,
                ),
                Baseline::default(),
            );
            let mut opts = opts();
            opts.downgrade_pinned = downgrade_pinned;
            let out = ws.fix(&opts).await;
            assert_eq!(out.summary.applied, 1, "{:?}", out.items);
            std::fs::read_to_string(&recorder).unwrap()
        }
    };

    assert_eq!(run(false).await, "false\n");
    assert_eq!(run(true).await, "true\n");

    // An upgrade never carries the permission, whatever the shared options say.
    std::fs::write(&recorder, b"").unwrap();
    let releases = vec![
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
        rel(
            "v1.1.0",
            1,
            Some("2026-01-10T00:00:00Z"),
            Some(UpdateKind::Minor),
        ),
    ];
    let out = workspace(
        major_update_fake(root.clone(), true, releases),
        Baseline::default(),
    )
    .upgrade(&RunOpts {
        downgrade_pinned: true,
        ..opts()
    })
    .await;
    assert!(
        out.items
            .iter()
            .filter_map(UpgradeRow::change)
            .any(|item| item.applied),
        "{:?}",
        out.items
    );
    assert_eq!(std::fs::read_to_string(&recorder).unwrap(), "false\n");
}

/// The round-budget backstop: when the final round still applied changes (and its re-lock floated
/// in fresh work), the exhaustion exit must not report a silent clean success — one plan-only pass
/// surfaces the residual violation as a "rerun fix" warning that marks the run incomplete
/// (`Exit::Policy` under `--strict`).
#[tokio::test]
async fn fix_round_budget_exhaustion_warns_about_residual_violations() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let package_releases = too_fresh_fix_releases();
    let mut releases = HashMap::new();
    releases.insert("d".to_string(), package_releases.clone());
    releases.insert("t".to_string(), package_releases.clone());
    let mut locked = HashMap::new();
    locked.insert("d".to_string(), release_named(&package_releases, "v1.0.2"));
    locked.insert("t".to_string(), release_named(&package_releases, "v1.0.2"));
    // The re-lock of round 1's downgrade floats in a fresh, reconcilable transitive — work that
    // would need round 2, which the budget denies.
    let mut floated = dep("t", "v1.0.2", false);
    floated.graph_floor = Some(Version::new("v1.0.0"));
    let fake = FakeEco {
        direct: vec![dep("d", "v1.0.2", true)],
        transitive: vec![],
        fresh_transitive: Some(floated),
        releases,
        locked,
        inject_fresh_on_apply: true,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    };
    let mut strict = opts();
    strict.strict = true;
    strict.fix_round_budget = Some(1);

    let out = workspace(fake, Baseline::default()).fix(&strict).await;

    assert_eq!(
        out.summary.applied, 1,
        "round 1's downgrade lands: {:?}",
        out.items
    );
    assert!(
        out.warnings.iter().any(|warning| {
            warning.message.contains(
                "t@v1.0.2 is still younger than its cooldown after 1 fix rounds; rerun fix",
            )
        }),
        "{:?}",
        out.warnings
    );
    assert_eq!(
        out.exit,
        Exit::Policy,
        "the exhausted budget marks a strict run incomplete"
    );
}

#[tokio::test]
async fn fix_downgrades_transitive_deps_by_default_with_modes_to_relax() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let package_releases = too_fresh_fix_releases();
    let mut releases = HashMap::new();
    releases.insert("t".to_string(), package_releases.clone());
    let mut locked = HashMap::new();
    locked.insert(
        "b".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert("t".to_string(), release_named(&package_releases, "v1.0.2"));

    // A fresh workspace per case: the fake records applied versions across a `fix` run.
    let make = || {
        workspace(
            fake(
                root.clone(),
                vec![dep("b", "v1.0.0", true)],
                vec![dep("t", "v1.0.2", false)],
                releases.clone(),
                locked.clone(),
            ),
            Baseline::default(),
        )
    };

    // Default (Enforce): the whole resolved graph is fixed, so the too-fresh transitive `t` is
    // downgraded to its newest matured version — no opt-in needed.
    let out = make().fix(&opts()).await;
    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 1);
    assert_eq!(changes(&out.items)[0].name, "t");
    assert_eq!(changes(&out.items)[0].to, "v1.0.1");

    // `--transitive hide`: direct-only, so the transitive is neither evaluated nor touched.
    let mut hide = opts();
    hide.transitive_mode = cooldown::app::TransitiveGate::Hide;
    let out = make().fix(&hide).await;
    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 0);
    assert_eq!(out.items, []);

    // `--transitive allow`: the transitive is evaluated and reported, but left in place; only direct
    // deps would be downgraded.
    let mut allow = opts();
    allow.transitive_mode = cooldown::app::TransitiveGate::Allow;
    let out = make().fix(&allow).await;
    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(out.summary.applied, 0);
    assert!(
        out.warnings.iter().any(|warning| warning
            .message
            .contains("left in place by --transitive allow")),
        "the allowed transitive is reported"
    );
}

/// A `fix` whose round 1 downgrades the too-fresh direct `a` while the joint re-resolve floats the
/// transitive `t` up to a fresh v2.0.0 as collateral, which round 2 then matures down to v1.0.5.
fn float_then_mature_fake(root: &Utf8Path) -> FakeEco {
    // The float happens only on the first re-resolve; the round-2 downgrade must not re-drag it.
    std::fs::write(root.join("collateral-once"), b"").unwrap();
    let mut releases = HashMap::new();
    releases.insert("a".to_string(), too_fresh_fix_releases());
    releases.insert(
        "t".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.0.5",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Patch),
            ),
            // Fresh: the round-1 collateral parks `t` here, making it round 2's fix candidate.
            rel(
                "v2.0.0",
                2,
                Some("2026-06-16T00:00:00Z"),
                Some(UpdateKind::Major),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        release_named(&too_fresh_fix_releases(), "v1.0.2"),
    );
    locked.insert(
        "t".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    let mut floated = dep("t", "v1.0.0", false);
    // A graph floor below the floated version proves the violation reducible, so the conservative
    // fix gate lets round 2 mature it down instead of rolling round 1 back.
    floated.graph_floor = Some(Version::new("v1.0.0"));
    // `a` is the root member's own declaration, which the graph the run leaves can show.
    let mut declared = dep("a", "v1.0.2", true);
    declared.members = vec![MemberRef {
        name: "root".to_owned(),
        path: ".".to_owned(),
    }];
    let mut eco = fake(
        root.to_owned(),
        vec![declared],
        vec![floated],
        releases,
        locked,
    );
    eco.collateral_on_apply = vec![Change {
        package: PackageId::new(GO, "t", Some("proxy.example".into())),
        from: Version::new("v1.0.0"),
        to: Version::new("v2.0.0"),
        kind: UpdateKind::Major,
        downgrade: false,
        direct: false,
        members: Vec::new(),
    }];
    eco
}

#[tokio::test]
async fn fix_reports_a_round_one_float_and_its_round_two_downgrade_as_one_net_row() {
    // The report compares the lock before round 1 with the one round 2 leaves, so `t`'s two
    // steps (v1.0.0 → v2.0.0, then v2.0.0 → v1.0.5) are the one move between their ends — this
    // drives the real `fix_to_fixpoint` wiring.
    let TmpRoot { guard: _g, root } = tmp_root();
    let eco = float_then_mature_fake(&root);
    pair_the_lock(&eco);

    let out = workspace(eco, Baseline::default()).fix(&opts()).await;

    assert_eq!(out.exit, Exit::Ok);
    let a = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "a")
        .expect("a downgraded");
    assert_eq!((a.from.as_str(), a.to.as_str()), ("v1.0.2", "v1.0.1"));
    assert!(a.downgrade);
    let t_rows: Vec<_> = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter(|item| item.name == "t")
        .collect();
    assert_eq!(
        t_rows.len(),
        1,
        "the collateral float and its round-2 downgrade are one net move, got: {t_rows:?}"
    );
    assert_eq!(
        (t_rows[0].from.as_str(), t_rows[0].to.as_str()),
        ("v1.0.0", "v1.0.5")
    );
    assert!(
        !t_rows[0].downgrade,
        "the net move (v1.0.0 → v1.0.5) is forward"
    );
}

/// A writer that cannot pair its lock reports no row once two batches changed it, `a`'s
/// downgrade beside `t`'s float, then `t`'s own downgrade: no batch found the lock the user had
/// and left the one the run leaves, so the lock's one warning alone says its changes are
/// unavailable, and the run still counts as having applied something.
#[tokio::test]
async fn fix_reports_no_row_of_two_batches_on_an_unpaired_lock() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("unpaired-lock"), b"").unwrap();

    let out = workspace(float_then_mature_fake(&root), Baseline::default())
        .fix(&opts())
        .await;

    assert_eq!(out.exit, Exit::Ok);
    let moved: Vec<(&str, &str, &str)> = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter(|item| item.applied)
        .map(|item| (item.name.as_str(), item.from.as_str(), item.to.as_str()))
        .collect();
    assert_eq!(moved, []);
    let unavailable = out
        .warnings
        .iter()
        .filter(|warning| warning.kind == DiagnosticKind::UnpairedMove)
        .count();
    assert_eq!(unavailable, 1);
    assert!(out.meta.applied);
}

#[tokio::test]
async fn upgrade_rolls_back_when_change_introduces_fresh_transitive() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("warn-on-apply"), b"")?;
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    // The fresh transitive's locked release is younger than the window.
    locked.insert(
        "t".to_string(),
        rel("v0.5.0", 0, Some("2026-06-16T00:00:00Z"), None),
    );

    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![],
        fresh_transitive: Some(dep("t", "v0.5.0", false)),
        releases,
        locked,
        inject_fresh_on_apply: true, // applying the change drags in `t`
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    };
    let ws = workspace(fake, Baseline::default());
    let out = ws.upgrade(&opts()).await;

    // The optimistic upgrade keeps the lock and tries to mature the floated-up transitive down, but
    // `t` has no older release to fall back to, so the reconcile pass cannot clear it. The final gate
    // restores the pre-lock snapshot and reports the change held, naming `t` — never committing a
    // graph `check` would reject.
    assert_eq!(out.summary.applied, 0);
    assert_eq!(out.summary.skipped, 1);
    let sk = out
        .items
        .first()
        .and_then(UpgradeRow::change)
        .and_then(|item| item.skipped.as_ref())
        .ok_or_else(|| eyre::eyre!("expected a skipped upgrade row"))?;
    assert_eq!(sk.reason, SkipReason::TransitiveInCooldown);
    assert_eq!(sk.offending.as_deref(), Some("t from proxy.example"));
    assert!(
        out.warnings
            .iter()
            .all(|warning| warning.message != "committed correction durability is uncertain")
    );
    Ok(())
}

#[tokio::test]
async fn upgrade_keeps_earlier_singleton_holds_when_later_selection_aborts() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    for name in ["a", "b"] {
        releases.insert(
            name.to_string(),
            vec![
                rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
                rel(
                    "v1.1.0",
                    1,
                    Some("2026-06-01T00:00:00Z"),
                    Some(UpdateKind::Minor),
                ),
            ],
        );
    }
    let mut locked = HashMap::new();
    for name in ["a", "b"] {
        locked.insert(
            name.to_string(),
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
        );
    }
    locked.insert(
        "t".to_string(),
        rel("v0.5.0", 0, Some("2026-06-16T00:00:00Z"), None),
    );
    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true), dep("b", "v1.0.0", true)],
        transitive: Vec::new(),
        fresh_transitive: Some(dep("t", "v0.5.0", false)),
        releases,
        locked,
        inject_fresh_on_apply: true,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: true,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State {
            fail_graph_after_attempt: Some(3),
            ..State::default()
        }),
        root,
    };

    let outcome = workspace(fake, Baseline::default()).upgrade(&opts()).await;

    assert_eq!(outcome.exit, Exit::Environment);
    assert_eq!(outcome.summary.applied, 0);
    assert_eq!(outcome.summary.skipped, 1);
    assert_eq!(outcome.summary.errors, 1);
    let held = outcome
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.skipped.is_some())
        .ok_or_else(|| eyre::eyre!("earlier rejected singleton was not reported"))?;
    assert_eq!(held.name, "a");
    assert_eq!(
        held.skipped.as_ref().map(|skipped| skipped.reason),
        Some(SkipReason::TransitiveInCooldown)
    );
    Ok(())
}

#[tokio::test]
async fn upgrade_restores_once_when_reconcile_metadata_fetch_fails() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("fake.lock"), b"baseline lock").expect("seed fake lock");
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let t_releases = too_fresh_fix_releases();
    releases.insert("t".to_string(), t_releases.clone());
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert("t".to_string(), release_named(&t_releases, "v1.0.2"));
    locked.insert(
        "x".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );

    let mut floated = dep("t", "v1.0.2", false);
    floated.graph_floor = Some(Version::new("v1.0.0"));

    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![dep("x", "v1.0.0", false)],
        fresh_transitive: Some(floated),
        releases,
        locked,
        inject_fresh_on_apply: true,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State {
            // `t` enters the graph only after apply (the injected fresh transitive), so its
            // release probe is the one fetch reconciliation performs cold — graph-wide upgrade
            // planning has already fetched (and the run cache retains) every pre-apply package.
            fail_releases_after_apply_for: Some("t".to_string()),
            write_lock_on_apply: true,
            ..State::default()
        }),
        root: root.clone(),
    };
    let out = workspace(fake, Baseline::default()).upgrade(&opts()).await;

    assert_eq!(out.exit, Exit::Environment);
    assert_eq!(out.summary.applied, 0);
    assert_eq!(out.summary.skipped, 0);
    assert_eq!(out.summary.errors, 1);
    assert_eq!(out.items, []);
    assert_eq!(
        out.errors.len(),
        1,
        "the provisional error must not leak twice"
    );
    assert_eq!(out.errors[0].kind, DiagnosticKind::Transient);
    assert_eq!(out.errors[0].package.as_deref(), Some("t"));
    assert!(
        out.errors[0]
            .message
            .contains("reconcile release probe failed for t")
    );
    assert_eq!(
        std::fs::read(root.join("fake.lock")).expect("read restored fake lock"),
        b"baseline lock"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn partial_outer_restore_reports_no_applied_rows() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::create_dir_all(root.join("restored"))?;
    std::fs::create_dir_all(root.join("blocked"))?;
    std::fs::write(root.join("restored/state"), b"original first")?;
    std::fs::write(root.join("blocked/state"), b"original second")?;

    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let t_releases = too_fresh_fix_releases();
    releases.insert("t".to_string(), t_releases.clone());
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert("t".to_string(), release_named(&t_releases, "v1.0.2"));
    locked.insert(
        "x".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    let mut floated = dep("t", "v1.0.2", false);
    floated.graph_floor = Some(Version::new("v1.0.0"));
    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![dep("x", "v1.0.0", false)],
        fresh_transitive: Some(floated),
        releases,
        locked,
        inject_fresh_on_apply: true,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State {
            // Like the reconcile-fetch test above: only the injected fresh transitive `t` is
            // fetch-cold after apply, now that graph-wide upgrade planning pre-fetches (and the
            // run cache retains) every pre-apply package.
            fail_releases_after_apply_for: Some("t".to_string()),
            force_partial_restore_failure: true,
            ..State::default()
        }),
        root: root.clone(),
    };

    let outcome = workspace(fake, Baseline::default()).upgrade(&opts()).await;
    std::fs::set_permissions(root.join("blocked"), std::fs::Permissions::from_mode(0o700))?;

    // The rollback restored only its first file, so neither previously verified row is authoritative.
    assert_eq!(
        std::fs::read(root.join("restored/state"))?,
        b"original first"
    );
    assert_eq!(std::fs::read(root.join("blocked/state"))?, b"candidate");
    assert_eq!(outcome.exit, Exit::Environment);
    assert_eq!(outcome.summary.applied, 0);
    assert!(!outcome.meta.applied);
    assert!(
        outcome
            .items
            .iter()
            .filter_map(UpgradeRow::change)
            .all(|item| !item.applied)
    );
    assert!(
        outcome
            .errors
            .iter()
            .any(|error| error.message.contains("mutation state is indeterminate"))
    );
    Ok(())
}

#[tokio::test]
async fn upgrade_reconciles_a_floated_up_transitive_instead_of_rolling_back() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let t_releases = too_fresh_fix_releases(); // v1.0.1 matured, v1.0.2 too fresh
    releases.insert("t".to_string(), t_releases.clone());

    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert("t".to_string(), release_named(&t_releases, "v1.0.2"));

    // Upgrading `a` floats `t` up to a too-fresh v1.0.2, but the graph still permits a lower version
    // (floor v1.0.0), so the transitive is *reconcilable* rather than forced.
    let mut floated = dep("t", "v1.0.2", false);
    floated.graph_floor = Some(Version::new("v1.0.0"));

    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![],
        fresh_transitive: Some(floated),
        releases,
        locked,
        inject_fresh_on_apply: true, // applying the `a` upgrade drags in `t`
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    };
    // The fake writes a lock the run pairs, so a package that joined it has no move.
    pair_the_lock(&fake);
    let out = workspace(fake, Baseline::default()).upgrade(&opts()).await;

    // The forward move is kept (not rolled back) and the floated-up transitive is reconciled down to
    // its newest matured version — one `upgrade` leaves a gate-clean lock, no separate `fix` needed.
    // The residual gate would roll `a` back if `t` were still too fresh, so `a`'s row proves the
    // reconcile.
    assert_eq!(out.exit, Exit::Ok);
    let upgraded = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "a")
        .expect("a");
    assert_eq!(upgraded.to, "v1.1.0");
    // `t` joined the lock during this run, so its reconcile from a version the user never had gets
    // no row (#189): it would read as `v1.0.2 → v1.0.1 downgraded`.
    assert_eq!(out.summary.applied, 1);
    assert!(
        out.items
            .iter()
            .filter_map(UpgradeRow::change)
            .all(|item| item.name != "t"),
        "a package the run added has no version-move row: {:?}",
        out.items
    );
}

/// A build backend the manifest alone declares, which a re-lock then drags into the lock too fresh
/// and the reconcile matures down, gets no floor row for that downgrade: the reconcile moved it
/// in the lock, and only the lock's own comparison may claim a lock move.
/// The lock the run started from never held it, so no row reports it at all.
#[tokio::test]
async fn a_build_backend_the_lock_drags_in_gets_no_floor_row_for_its_reconcile() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let t_releases = too_fresh_fix_releases(); // v1.0.1 matured, v1.0.2 too fresh
    releases.insert("t".to_string(), t_releases.clone());
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert("t".to_string(), release_named(&t_releases, "v1.0.2"));
    let mut floated = dep("t", "v1.0.2", false);
    floated.graph_floor = Some(Version::new("v1.0.0"));
    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![],
        fresh_transitive: Some(floated),
        releases,
        locked,
        inject_fresh_on_apply: true, // applying the `a` upgrade drags in `t`
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State {
            // `t` starts as a build backend whose floor already names its newest matured release,
            // so the run plans no floor raise for it.
            manifest_constraints: vec![dep("t", "v1.0.1", true)],
            ..State::default()
        }),
        root,
    };
    pair_the_lock(&fake);

    let out = workspace(fake, Baseline::default()).upgrade(&opts()).await;

    // `a` moved; `t`'s reconcile from the floated v1.0.2 is no floor raise, so it has no row.
    assert_eq!(out.exit, Exit::Ok);
    let applied: Vec<(&str, &str, &str)> = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter(|item| item.applied)
        .map(|item| (item.name.as_str(), item.from.as_str(), item.to.as_str()))
        .collect();
    assert_eq!(applied, [("a", "v1.0.0", "v1.1.0")], "{:?}", out.items);
}

/// The circular-hold discount through the reconcile entry (`reconcile_to_fixpoint`): the floated
/// transitive `t` arms the reconcile, whose planning also sees the pre-existing violation `u` —
/// held at its fresh version only by `t`, itself in the violation set. The discount plans `u`
/// beside `t`; with collapsed floors alone `u` would stay held while only `t` reconciled.
#[tokio::test]
async fn upgrade_reconcile_discounts_a_hold_from_a_co_violating_requirer() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let t_releases = too_fresh_fix_releases(); // v1.0.1 matured, v1.0.2 too fresh
    releases.insert("t".to_string(), t_releases.clone());
    releases.insert("u".to_string(), t_releases.clone());

    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert("t".to_string(), release_named(&t_releases, "v1.0.2"));
    locked.insert("u".to_string(), release_named(&t_releases, "v1.0.2"));

    // The floated transitive is reconcilable in the gate's collapsed view (floor below current).
    let mut floated = dep("t", "v1.0.2", false);
    floated.graph_floor = Some(Version::new("v1.0.0"));
    // The pre-existing violation is held at its fresh version, but only by `t` — a co-violating
    // requirer the reconcile's planning discounts.
    let mut held = dep("u", "v1.0.2", false);
    held.graph_floor = Some(Version::new("v1.0.2"));
    held.hold_edges = vec![floor_edge("t", "v1.0.2", "~1.0.2", "v1.0.2")];

    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![held],
        fresh_transitive: Some(floated),
        releases,
        locked,
        inject_fresh_on_apply: true, // applying the `a` upgrade drags in `t`
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    };
    // The fake writes a lock the run pairs, so a package that joined it has no move.
    pair_the_lock(&fake);
    let out = workspace(fake, Baseline::default()).upgrade(&opts()).await;

    assert_eq!(out.exit, Exit::Ok);
    // `t` joined the lock during this run, so its reconcile has no row (#189); `u` was in the
    // user's lock at the fresh version, so its maturing is a real downgrade row.
    assert_eq!(
        out.summary.applied, 2,
        "forward move plus the pre-existing violation"
    );
    let upgraded = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "a")
        .expect("a");
    assert_eq!(upgraded.to, "v1.1.0");
    assert!(
        out.items
            .iter()
            .filter_map(UpgradeRow::change)
            .all(|item| item.name != "t")
    );
    let unblocked = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "u")
        .expect("u");
    assert_eq!(
        unblocked.to, "v1.0.1",
        "the discount plans the violation its co-violating requirer held"
    );
}

/// A baseline that acknowledges `name` at `version`.
fn acknowledging(name: &str, version: &str) -> Baseline {
    Baseline {
        entries: vec![cooldown::app::baseline::AckEntry {
            tool: "go".into(),
            project: ".".into(),
            package: name.into(),
            version: version.into(),
            registry: Some("proxy.example".into()),
            published_at: None,
            window_days: Some(7.0),
            reason: None,
            until: None,
        }],
    }
}

/// The version changes that landed, each as name, start and end.
fn landed(rows: &[UpgradeRow]) -> BTreeSet<(&str, &str, &str)> {
    rows.iter()
        .filter_map(UpgradeRow::change)
        .filter(|item| item.applied)
        .map(|item| (item.name.as_str(), item.from.as_str(), item.to.as_str()))
        .collect()
}

/// A lock with `a`, whose update to v1.0.1 drags `t` from v1.0.0 to the fresh v1.0.2, and with `c`
/// at the fresh v1.0.2 from the start.
fn dragging_fixture(root: Utf8PathBuf) -> FakeEco {
    let fresh = too_fresh_fix_releases(); // v1.0.1 matured, v1.0.2 too fresh
    let old = rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None);
    let new = rel(
        "v1.0.1",
        1,
        Some("2026-06-01T00:00:00Z"),
        Some(UpdateKind::Patch),
    );
    // Only the update itself drags `t` in, not the downgrade after it.
    std::fs::write(root.join("collateral-once"), b"").unwrap();
    let mut eco = fake(
        root,
        vec![dep("a", "v1.0.0", true), dep("c", "v1.0.2", true)],
        vec![dep("t", "v1.0.0", false)],
        HashMap::from([
            ("a".to_string(), vec![old.clone(), new]),
            ("c".to_string(), fresh.clone()),
            ("t".to_string(), fresh.clone()),
        ]),
        HashMap::from([
            ("a".to_string(), old),
            ("c".to_string(), release_named(&fresh, "v1.0.2")),
            ("t".to_string(), release_named(&fresh, "v1.0.0")),
        ]),
    );
    eco.collateral_on_apply = vec![Change {
        package: PackageId::new(GO, "t", Some("proxy.example".into())),
        from: Version::new("v1.0.0"),
        to: Version::new("v1.0.2"),
        kind: UpdateKind::Patch,
        downgrade: false,
        direct: false,
        members: Vec::new(),
    }];
    pair_the_lock(&eco);
    eco
}

/// Reconciling the fresh `t` that an update drags in also repairs `c`, which was too fresh before
/// the run, unless the baseline acknowledges it or `--package` leaves it out (#467).
#[tokio::test]
async fn upgrade_reconcile_leaves_acknowledged_and_unselected_packages_alone() {
    let updated = [("a", "v1.0.0", "v1.0.1"), ("t", "v1.0.0", "v1.0.1")];
    let repaired = Some(("c", "v1.0.2", "v1.0.1"));
    for (case, options, baseline, repair) in [
        ("plain", opts(), Baseline::default(), repaired),
        ("acknowledged", opts(), acknowledging("c", "v1.0.2"), None),
        ("unselected", upgrade_only_a(), Baseline::default(), None),
    ] {
        let TmpRoot { guard: _g, root } = tmp_root();

        let out = workspace(dragging_fixture(root), baseline)
            .upgrade(&options)
            .await;

        let expected = updated.into_iter().chain(repair).collect();
        assert_eq!(landed(&out.items), expected, "{case}: {:?}", out.items);
    }
}

/// `fix` moves what `check` rejects, and `check` passes what the baseline acknowledges, an exact
/// pin too (#467).
#[tokio::test]
async fn fix_leaves_an_acknowledged_version_in_place() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let fresh = too_fresh_fix_releases();
    let releases = ["c", "d"].map(|name| (name.to_string(), fresh.clone()));
    let locked = ["c", "d"].map(|name| (name.to_string(), release_named(&fresh, "v1.0.2")));
    let mut pinned = dep("c", "v1.0.2", true);
    pinned.pinned = true;
    let eco = fake(
        root,
        vec![pinned, dep("d", "v1.0.2", true)],
        Vec::new(),
        HashMap::from(releases),
        HashMap::from(locked),
    );
    pair_the_lock(&eco);
    let options = RunOpts {
        strict: true,
        downgrade_pinned: true,
        ..opts()
    };
    let ws = workspace(eco, acknowledging("c", "v1.0.2"));

    let out = ws.fix(&options).await;

    assert_eq!(landed(&out.items), [("d", "v1.0.2", "v1.0.1")].into());
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    assert_eq!(out.exit, Exit::Ok);
    let checked = ws.check(&options).await;
    assert_eq!(checked.exit, Exit::Ok, "{:?}", checked.items);
}

#[tokio::test]
async fn upgrade_attempts_reconcile_without_a_known_floor_prediction() {
    // The optimistic upgrade gate does not roll back solely because the first graph probe lacks a
    // per-node floor prediction. It keeps the forward move, lets the adapter try the reconcile
    // downgrade, and rolls back only if the final graph still has a newly introduced violation.
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let t_releases = too_fresh_fix_releases(); // v1.0.1 matured, v1.0.2 too fresh
    releases.insert("t".to_string(), t_releases.clone());

    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert("t".to_string(), release_named(&t_releases, "v1.0.2"));

    // No `graph_floor` is set on the floated-up transitive — the old pessimistic gate would have
    // treated it as irreducible before giving the writer a chance to place a valid downgrade.
    let floated = dep("t", "v1.0.2", false);
    assert!(floated.graph_floor.is_none());

    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![],
        fresh_transitive: Some(floated),
        releases,
        locked,
        inject_fresh_on_apply: true,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    };
    // The fake writes a lock the run pairs, so a package that joined it has no move.
    pair_the_lock(&fake);
    let out = workspace(fake, Baseline::default()).upgrade(&opts()).await;

    assert_eq!(out.exit, Exit::Ok);
    let upgraded = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "a")
        .expect("a");
    assert_eq!(upgraded.to, "v1.1.0");
    // `t` joined the lock during this run, so its reconcile has no row (#189).
    assert_eq!(out.summary.applied, 1);
    assert!(
        out.items
            .iter()
            .filter_map(UpgradeRow::change)
            .all(|item| item.name != "t")
    );
}

#[tokio::test]
async fn upgrade_checks_full_graph_even_when_package_filtered() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert(
        "t".to_string(),
        rel("v0.5.0", 0, Some("2026-06-16T00:00:00Z"), None),
    );

    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![],
        fresh_transitive: Some(dep("t", "v0.5.0", false)),
        releases,
        locked,
        inject_fresh_on_apply: true,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    };
    let ws = workspace(fake, Baseline::default());
    let mut opts = opts();
    opts.package = vec![PatternGlob::new("a").expect("valid glob")];

    let out = ws.upgrade(&opts).await;

    assert_eq!(out.summary.applied, 0);
    assert_eq!(out.summary.skipped, 1);
    let changes = changes(&out.items);
    let skipped = changes[0].skipped.as_ref().expect("skip recorded");
    assert_eq!(skipped.reason, SkipReason::TransitiveInCooldown);
    assert_eq!(skipped.offending.as_deref(), Some("t from proxy.example"));
}

#[tokio::test]
async fn upgrade_rejects_a_replacement_of_a_pre_existing_violating_version() {
    // The repo is already dirty: `t@v0.5.0` is an unacknowledged too-fresh transitive before the run
    // (a standing `check` violation). Upgrading unrelated `a` re-resolves `t` to another fresh version
    // `v0.6.0` that the reconcile pass cannot mature down.
    // The standing violation acknowledges only v0.5.0; its replacement must reject the trial.
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    // Both `t` versions are too fresh and there is no matured older release, so reconcile cannot fix it.
    releases.insert(
        "t".to_string(),
        vec![
            rel("v0.5.0", 0, Some("2026-06-16T00:00:00Z"), None),
            rel("v0.6.0", 1, Some("2026-06-18T00:00:00Z"), None),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert(
        "t".to_string(),
        rel("v0.5.0", 0, Some("2026-06-16T00:00:00Z"), None),
    );

    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![],
        fresh_transitive: Some(dep("t", "v0.5.0", false)),
        releases,
        locked,
        inject_fresh_on_apply: true,
        // The re-resolve floats the already-violating `t` from v0.5.0 to v0.6.0 (still too fresh).
        collateral_on_apply: vec![Change {
            package: PackageId::new(GO, "t", None),
            from: Version::new("v0.5.0"),
            to: Version::new("v0.6.0"),
            kind: UpdateKind::Minor,
            downgrade: false,
            direct: false,
            members: Vec::new(),
        }],
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        // `t@v0.5.0` is a violation already present in the baseline graph, before any apply.
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State {
            fresh_transitive_present: true,
            ..State::default()
        }),
        root,
    };
    let out = workspace(fake, Baseline::default()).upgrade(&opts()).await;

    // The new violating identity prevents the forward upgrade from committing.
    let a = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "a")
        .expect("a row");
    assert!(!a.applied);
    assert_eq!(out.summary.applied, 0);
    assert_eq!(
        a.skipped.as_ref().map(|skip| skip.reason),
        Some(SkipReason::TransitiveInCooldown)
    );
}

#[tokio::test]
async fn upgrade_fails_closed_when_post_apply_validation_errors() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![],
        fresh_transitive: None,
        releases,
        locked,
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: true,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    };
    let ws = workspace(fake, Baseline::default());
    let out = ws.upgrade(&opts()).await;

    assert_eq!(out.exit, Exit::Environment);
    assert_eq!(out.summary.applied, 0);
    assert_eq!(out.summary.errors, 1);
    assert!(changes(&out.items)[0].error.is_some());
}

#[tokio::test]
async fn upgrade_fails_closed_when_post_apply_locked_release_errors() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![],
        fresh_transitive: None,
        releases,
        locked,
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: Some("a".into()),
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    };
    let ws = workspace(fake, Baseline::default());
    let out = ws.upgrade(&opts()).await;

    assert_eq!(out.exit, Exit::Environment);
    assert_eq!(out.summary.applied, 0);
    assert_eq!(out.summary.errors, 1);
    assert!(changes(&out.items)[0].error.is_some());
}

#[tokio::test]
async fn upgrade_stops_before_build_when_the_final_lock_is_stale() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![],
        fresh_transitive: None,
        releases,
        locked,
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: true,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root: root.clone(),
    };
    let ws = workspace(fake, Baseline::default());
    let mut opts = opts();
    opts.build = true;
    let out = ws.upgrade(&opts).await;

    assert_eq!(out.exit, Exit::Environment);
    assert_eq!(out.summary.applied, 1);
    assert_eq!(out.summary.errors, 1);
    assert!(
        out.errors
            .iter()
            .any(|d| d.kind == DiagnosticKind::StaleLock)
    );
    assert!(!root.join("build-invoked").exists());
}

#[tokio::test]
async fn upgrade_reports_a_failed_requested_build() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![],
        fresh_transitive: None,
        releases,
        locked,
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: true,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root: root.clone(),
    };
    let ws = workspace(fake, Baseline::default());
    let mut opts = opts();
    opts.build = true;

    let out = ws.upgrade(&opts).await;

    assert_eq!(out.exit, Exit::Environment);
    assert_eq!(out.summary.applied, 1);
    assert_eq!(out.summary.errors, 1);
    assert!(root.join("build-invoked").exists());
    assert!(
        out.errors
            .iter()
            .any(|error| error.message == "build failed")
    );
}

#[tokio::test]
async fn upgrade_stops_before_build_when_final_lock_verification_errors() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("fail-final-lock-verification"), "")?;
    let adapter = fake(
        root.clone(),
        Vec::new(),
        Vec::new(),
        HashMap::new(),
        HashMap::new(),
    );
    let mut options = opts();
    options.build = true;

    let outcome = workspace(adapter, Baseline::default())
        .upgrade(&options)
        .await;

    assert_eq!(outcome.exit, Exit::Environment);
    assert_eq!(outcome.summary.errors, 1);
    assert!(!root.join("build-invoked").exists());
    // A verification that failed proves nothing about the lock, so it is not reported stale.
    assert_eq!(outcome.meta.lock_status, Some(LockStatus::Unknown));
    Ok(())
}

#[tokio::test]
async fn explain_traces_the_default_window() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)],
        transitive: vec![],
        fresh_transitive: None,
        releases: HashMap::new(),
        locked: HashMap::new(),
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    };
    let ws = workspace(fake, Baseline::default());
    let out = ws.explain("a", &opts()).await?;
    assert_eq!(out.exit, Exit::Ok);
    assert!((out.meta.effective.min_age_days - 7.0).abs() < 1e-9);
    assert_eq!(out.meta.effective.decided_by, "default");
    assert!(out.steps.iter().any(|s| s.applied && s.field == "default"));
    Ok(())
}

#[tokio::test]
async fn explain_refuses_pending_mutation_state() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut adapter = fake(
        root,
        vec![dep("a", "v1.0.0", true)],
        Vec::new(),
        HashMap::new(),
        HashMap::new(),
    );
    adapter.state.get_mut().require_recovery_before_read = true;

    let result = workspace(adapter, Baseline::default())
        .explain("a", &opts())
        .await;

    std::assert_matches!(result, Err(CoreError::StaleLock(_)));
    Ok(())
}

/// `explain` resolves the package's registry from the dependency graph, so a `[registry."…"]`
/// rule is applied (it would be silently skipped if explain resolved with no registry).
#[tokio::test]
async fn explain_applies_registry_scoped_rule() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    let fake = FakeEco {
        direct: vec![dep("a", "v1.0.0", true)], // dep `a` is published from registry "proxy.example"
        transitive: vec![],
        fresh_transitive: None,
        releases: HashMap::new(),
        locked: HashMap::new(),
        inject_fresh_on_apply: false,
        collateral_on_apply: Vec::new(),
        edge_rebinds_on_apply: Vec::new(),
        stale_lock: false,
        fail_graph_after_apply: false,
        fail_locked_release_after_apply_for: None,
        stale_lock_after_apply: false,
        build_fails_after_apply: false,
        confirm_strips: None,
        widens_declared_bounds: true,
        repins_exact_pins: true,
        state: Mutex::new(State::default()),
        root,
    };

    // A repo layer with a registry-scoped 30d window — above the 7d default.
    let mut repo = PolicyLayer::new(Origin::Repo(Utf8PathBuf::from("cooldown.toml")));
    let mut rule = Rule::new(Selector::Registry("proxy.example".into()));
    rule.window = ByKind::scalar(WindowSpec::MinAge(jiff::SignedDuration::from_hours(
        24 * 30,
    )));
    repo.rules.push(rule);

    let project = fake.project();
    let ctx = ProjectCtx {
        tool: GO,
        project,
        rel_path: Utf8PathBuf::from("."),
        policy: PolicyStack {
            layers: vec![builtin_default_layer(), repo],
            strict_native: false,
        },
        edge_policy: EdgePolicy::default(),
        single_copy: Vec::new(),
        generated_members: None,
    };
    let mut adapters = AdapterSet::new();
    std::assert_matches!(
        adapters.register_target_verified_mutator(Arc::new(fake)),
        Ok(())
    );
    let ws = Workspace::new(
        adapters,
        vec![ctx],
        now(),
        Baseline::default(),
        Utf8PathBuf::from("."),
        Vec::new(),
    );

    let out = ws.explain("a", &opts()).await?;
    assert_eq!(out.exit, Exit::Ok);
    // The resolved registry is surfaced and the registry rule (30d) beats the 7d default.
    assert_eq!(out.meta.registry.as_deref(), Some("proxy.example"));
    assert!((out.meta.effective.min_age_days - 30.0).abs() < 1e-9);
    assert_eq!(
        out.meta.effective.decided_by,
        "repo:cooldown.toml:registry=proxy.example"
    );
    assert!(
        out.steps
            .iter()
            .any(|s| s.applied && s.selector.as_deref() == Some("registry=proxy.example"))
    );
    Ok(())
}

/// A minimal repo-scoped fake tool used to assert `sync`'s `SyncScope::Repo` dispatch: it counts
/// `write_repo_native` calls so a multi-project run can prove the shared file is written exactly
/// once, and tracks whether the value was already written so a second run reports `Unchanged`.
struct RepoScopedFake {
    root: Utf8PathBuf,
    repo_writes: Arc<Mutex<usize>>,
    recoveries: Arc<Mutex<Vec<Utf8PathBuf>>>,
    already_written: Mutex<bool>,
}

const REPO_TOOL: ToolId = ToolId("repotool");

impl RepoScopedFake {
    fn project(&self, rel: &str) -> Project {
        let root = self.root.join(rel);
        Project {
            root: root.clone(),
            kind: REPO_TOOL,
            manifest: root.join("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        }
    }
}

#[async_trait]
impl ToolRead for RepoScopedFake {
    fn id(&self) -> ToolId {
        REPO_TOOL
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            can_sync: true,
            ..Default::default()
        }
    }
    fn project_marker(&self) -> cooldown_core::ProjectMarker {
        cooldown_core::ProjectMarker {
            marker: "repo.lock",
            manifest: "pyproject.toml",
            alternate_manifests: &[],
            workspace_root: false,
        }
    }
    async fn unjudged(&self, _project: &Project) -> Result<Vec<cooldown_core::UnjudgedPackage>> {
        Ok(Vec::new())
    }

    async fn dependencies(&self, _p: &Project, _scope: DepScope) -> Result<Vec<Dependency>> {
        Ok(Vec::new())
    }
    async fn native_policy(&self, _p: &Project) -> Result<Option<NativePolicyLayer>> {
        Ok(None)
    }
    async fn verify_lock_current(&self, _p: &Project) -> Result<LockVerifyReport> {
        Ok(LockVerifyReport {
            status: LockStatus::Current,
            detail: "ok".into(),
        })
    }
}

#[async_trait]
impl ReleaseFetcher for RepoScopedFake {
    async fn releases(
        &self,
        _dep: &Dependency,
        _fetch: &cooldown_core::FetchContext<'_>,
        _candidates: cooldown_core::CandidateScope,
    ) -> Result<Vec<Release>> {
        Ok(Vec::new())
    }
    async fn locked_release(
        &self,
        dep: &Dependency,
        _fetch: &cooldown_core::FetchContext<'_>,
    ) -> Result<Release> {
        Err(CoreError::NotFound(dep.package.name.clone()))
    }
}

#[async_trait]
impl ToolWrite for RepoScopedFake {
    fn mutation_tool(&self) -> ToolId {
        REPO_TOOL
    }

    async fn recover_pending_mutation(
        &self,
        project: &Project,
        _coordination: &cooldown_core::fs::ProjectCoordination,
    ) -> Result<MutationRecovery> {
        self.recoveries.lock().push(project.root.clone());
        let marker = project.root.join("restore-on-recovery");
        let disposition = match std::fs::remove_file(marker) {
            Ok(()) => RecoveryDisposition::Restored,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                RecoveryDisposition::Unchanged
            }
            Err(error) => return Err(error.into()),
        };
        Ok(MutationRecovery::settled(disposition))
    }

    async fn mutation_journal(&self, p: &Project, _plan: &Plan) -> Result<ProjectMutationJournal> {
        ProjectMutationJournal::capture(&p.root, std::iter::empty::<&camino::Utf8Path>())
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
        // The write set is empty, so the prepared state is the whole state the apply leaves.
        let journal = mutation.journal();
        let prepared = journal.state_for(journal)?;
        mutation.finished_attempt(self.apply(mutation).await, &prepared)
    }
    async fn build(&self, _p: &Project) -> Result<VerifyReport> {
        Ok(VerifyReport {
            ok: true,
            detail: "ok".into(),
        })
    }
    fn sync_scope(&self) -> SyncScope {
        SyncScope::Repo
    }
    async fn write_repo_native(
        &self,
        repo_root: &camino::Utf8Path,
        _policy: &ResolvedPolicy,
        _dry_run: bool,
    ) -> Result<SyncReport> {
        *self.repo_writes.lock() += 1;
        let path = repo_root.join("uv.toml");
        let mut written = self.already_written.lock();
        if *written {
            Ok(SyncReport::Unchanged {
                path,
                warnings: Vec::new(),
            })
        } else {
            *written = true;
            Ok(SyncReport::Written {
                path,
                warnings: Vec::new(),
            })
        }
    }
}

#[tokio::test]
async fn sync_repo_scope_writes_once_for_many_projects_and_is_idempotent() -> eyre::Result<()> {
    let TmpRoot { guard: _dir, root } = tmp_root();
    std::fs::create_dir_all(root.join("a"))?;
    std::fs::create_dir_all(root.join("b"))?;
    let repo_writes = Arc::new(Mutex::new(0usize));
    let recoveries = Arc::new(Mutex::new(Vec::new()));
    let fake = RepoScopedFake {
        root: root.clone(),
        repo_writes: Arc::clone(&repo_writes),
        recoveries: Arc::clone(&recoveries),
        already_written: Mutex::new(false),
    };
    // Two projects of the same repo-scoped tool must still trigger a single repo write.
    let contexts = ["a", "b"]
        .into_iter()
        .map(|rel| ProjectCtx {
            tool: REPO_TOOL,
            project: fake.project(rel),
            rel_path: Utf8PathBuf::from(rel),
            policy: PolicyStack {
                layers: vec![builtin_default_layer()],
                strict_native: false,
            },
            edge_policy: EdgePolicy::default(),
            single_copy: Vec::new(),
            generated_members: None,
        })
        .collect::<Vec<_>>();
    let mut adapters = AdapterSet::new();
    std::assert_matches!(
        adapters.register_target_verified_mutator(Arc::new(fake)),
        Ok(())
    );
    let ws = Workspace::new(
        adapters,
        contexts,
        now(),
        Baseline::default(),
        root.clone(),
        vec![builtin_default_layer()],
    );

    let out = ws
        .sync(&RunOpts {
            scope: RunScope::new(&root, &root.join("a")),
            ..opts()
        })
        .await;
    // Exactly one repo write and one item (labelled "." for the repo root), not one per project.
    assert_eq!(*repo_writes.lock(), 1);
    assert_eq!(out.items.len(), 1);
    assert_eq!(out.items[0].project, ".");
    assert_eq!(out.items[0].status, cooldown::app::SyncStatus::Written);
    assert_eq!(out.summary.written, 1);
    assert_eq!(*recoveries.lock(), vec![root.join("a"), root.join("b")]);
    // The default 7d window renders as the relative span uv re-evaluates each run.
    assert_eq!(out.items[0].window.as_deref(), Some("7d"));

    // A second sync against the now-current repo file reports unchanged, and still writes once more
    // only to compare (the adapter's own idempotence covers the no-op file write).
    let again = ws.sync(&opts()).await;
    assert_eq!(again.items.len(), 1);
    assert_eq!(again.items[0].status, cooldown::app::SyncStatus::Unchanged);
    assert_eq!(again.summary.unchanged, 1);
    Ok(())
}

#[tokio::test]
async fn repo_sync_preserves_earlier_recovery_notice_when_later_access_fails() -> eyre::Result<()> {
    let TmpRoot { guard: _dir, root } = tmp_root();
    std::fs::create_dir_all(root.join("a"))?;
    std::fs::write(root.join("a/restore-on-recovery"), "")?;
    let repo_writes = Arc::new(Mutex::new(0usize));
    let recoveries = Arc::new(Mutex::new(Vec::new()));
    let fake = RepoScopedFake {
        root: root.clone(),
        repo_writes: Arc::clone(&repo_writes),
        recoveries: Arc::clone(&recoveries),
        already_written: Mutex::new(false),
    };
    let contexts = ["a", "b"]
        .into_iter()
        .map(|rel| ProjectCtx {
            tool: REPO_TOOL,
            project: fake.project(rel),
            rel_path: Utf8PathBuf::from(rel),
            policy: PolicyStack {
                layers: vec![builtin_default_layer()],
                strict_native: false,
            },
            edge_policy: EdgePolicy::default(),
            single_copy: Vec::new(),
            generated_members: None,
        })
        .collect::<Vec<_>>();
    let mut adapters = AdapterSet::new();
    std::assert_matches!(
        adapters.register_target_verified_mutator(Arc::new(fake)),
        Ok(())
    );
    let workspace = Workspace::new(
        adapters,
        contexts,
        now(),
        Baseline::default(),
        root.clone(),
        vec![builtin_default_layer()],
    );

    let outcome = workspace.sync(&opts()).await;

    assert_eq!(*repo_writes.lock(), 0);
    assert_eq!(*recoveries.lock(), vec![root.join("a")]);
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.kind == DiagnosticKind::Recovery)
    );
    assert_eq!(outcome.summary.errors, 1);
    Ok(())
}

/// A minimal project-scoped fake tool used to assert `sync`'s `SyncScope::Project` dispatch: it
/// counts `write_native` calls so a multi-project run can prove the per-project file is written once
/// per project. Guards the regression where a tool overrides `write_native` but forgets `sync_scope`,
/// which silently defaults to `SyncScope::None` and stops `sync` writing anything.
struct ProjectScopedFake {
    root: Utf8PathBuf,
    native_writes: Arc<Mutex<Vec<String>>>,
}

const PROJECT_TOOL: ToolId = ToolId("projecttool");

impl ProjectScopedFake {
    fn project(&self, rel: &str) -> Project {
        let root = self.root.join(rel);
        Project {
            root: root.clone(),
            kind: PROJECT_TOOL,
            manifest: root.join("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        }
    }
}

#[async_trait]
impl ToolRead for ProjectScopedFake {
    fn id(&self) -> ToolId {
        PROJECT_TOOL
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            can_sync: true,
            ..Default::default()
        }
    }
    fn project_marker(&self) -> cooldown_core::ProjectMarker {
        cooldown_core::ProjectMarker {
            marker: "project.lock",
            manifest: "pyproject.toml",
            alternate_manifests: &[],
            workspace_root: false,
        }
    }
    async fn unjudged(&self, _project: &Project) -> Result<Vec<cooldown_core::UnjudgedPackage>> {
        Ok(Vec::new())
    }

    async fn dependencies(&self, _p: &Project, _scope: DepScope) -> Result<Vec<Dependency>> {
        Ok(Vec::new())
    }
    async fn native_policy(&self, _p: &Project) -> Result<Option<NativePolicyLayer>> {
        Ok(None)
    }
    async fn verify_lock_current(&self, _p: &Project) -> Result<LockVerifyReport> {
        Ok(LockVerifyReport {
            status: LockStatus::Current,
            detail: "ok".into(),
        })
    }
}

#[async_trait]
impl ReleaseFetcher for ProjectScopedFake {
    async fn releases(
        &self,
        _dep: &Dependency,
        _fetch: &cooldown_core::FetchContext<'_>,
        _candidates: cooldown_core::CandidateScope,
    ) -> Result<Vec<Release>> {
        Ok(Vec::new())
    }
    async fn locked_release(
        &self,
        dep: &Dependency,
        _fetch: &cooldown_core::FetchContext<'_>,
    ) -> Result<Release> {
        Err(CoreError::NotFound(dep.package.name.clone()))
    }
}

#[async_trait]
impl ToolWrite for ProjectScopedFake {
    fn mutation_tool(&self) -> ToolId {
        PROJECT_TOOL
    }

    async fn mutation_journal(&self, p: &Project, _plan: &Plan) -> Result<ProjectMutationJournal> {
        ProjectMutationJournal::capture(&p.root, std::iter::empty::<&camino::Utf8Path>())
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
        // The write set is empty, so the prepared state is the whole state the apply leaves.
        let journal = mutation.journal();
        let prepared = journal.state_for(journal)?;
        mutation.finished_attempt(self.apply(mutation).await, &prepared)
    }
    async fn build(&self, _p: &Project) -> Result<VerifyReport> {
        Ok(VerifyReport {
            ok: true,
            detail: "ok".into(),
        })
    }
    fn sync_scope(&self) -> SyncScope {
        SyncScope::Project
    }
    async fn write_native(
        &self,
        project: &Project,
        _policy: &ResolvedPolicy,
        _dry_run: bool,
    ) -> Result<SyncReport> {
        let path = project.root.join("project.toml");
        self.native_writes.lock().push(path.to_string());
        Ok(SyncReport::Written {
            path,
            warnings: Vec::new(),
        })
    }
}

#[tokio::test]
async fn sync_project_scope_writes_native_per_project() -> eyre::Result<()> {
    let TmpRoot { guard: _dir, root } = tmp_root();
    std::fs::create_dir_all(root.join("a"))?;
    std::fs::create_dir_all(root.join("b"))?;
    let native_writes = Arc::new(Mutex::new(Vec::new()));
    let fake = ProjectScopedFake {
        root: root.clone(),
        native_writes: Arc::clone(&native_writes),
    };
    // Two in-scope projects of the same project-scoped tool must each get a `write_native`, so a tool
    // that overrides `write_native` but forgets `sync_scope` (defaulting to `None`) is caught.
    let contexts = ["a", "b"]
        .into_iter()
        .map(|rel| ProjectCtx {
            tool: PROJECT_TOOL,
            project: fake.project(rel),
            rel_path: Utf8PathBuf::from(rel),
            policy: PolicyStack {
                layers: vec![builtin_default_layer()],
                strict_native: false,
            },
            edge_policy: EdgePolicy::default(),
            single_copy: Vec::new(),
            generated_members: None,
        })
        .collect::<Vec<_>>();
    let mut adapters = AdapterSet::new();
    std::assert_matches!(
        adapters.register_target_verified_mutator(Arc::new(fake)),
        Ok(())
    );
    let ws = Workspace::new(
        adapters,
        contexts,
        now(),
        Baseline::default(),
        root.clone(),
        vec![builtin_default_layer()],
    );

    let out = ws.sync(&opts()).await;
    // One `write_native` per project (two), and one written item per project.
    assert_eq!(native_writes.lock().len(), 2);
    assert_eq!(out.items.len(), 2);
    assert!(
        out.items
            .iter()
            .all(|item| item.status == cooldown::app::SyncStatus::Written)
    );
    assert_eq!(out.summary.written, 2);
    assert_eq!(
        out.items
            .iter()
            .map(|item| item.project.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "b"]
    );
    Ok(())
}

/// A fake whose whole-graph `apply` HOLDS the `typer` candidate (the resolve cannot place
/// `typer@0.26.7` because `huggingface-hub` requires `typer<0.26.0`) and lands nothing, exactly as
/// the real uv resolve does in the `download-huggingface-dataset-snapshot` repro. Every `apply`
/// writes a sentinel file into the project root it is handed, so a dry-run (which must run against a
/// throwaway copy) leaves the real root's sentinel absent while a real run creates it — proving the
/// mutation landed only on the copy.
struct HeldConflictFake {
    root: Utf8PathBuf,
}

const HELD_TOOL: ToolId = ToolId("helduv");

impl HeldConflictFake {
    fn project(&self) -> Project {
        Project {
            root: self.root.clone(),
            kind: HELD_TOOL,
            manifest: self.root.join("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        }
    }

    fn typer_releases() -> Vec<Release> {
        vec![
            // Long-matured under the 7d default (now = 2026-06-17), so the locked pin is not itself a
            // cooldown violation and the newer 0.26.7 is an adoptable forward move the planner takes.
            rel("0.25.1", 0, Some("2026-01-10T00:00:00Z"), None),
            rel(
                "0.26.7",
                1,
                Some("2026-02-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ]
    }
}

#[async_trait]
impl ToolRead for HeldConflictFake {
    fn id(&self) -> ToolId {
        HELD_TOOL
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }
    fn project_marker(&self) -> cooldown_core::ProjectMarker {
        cooldown_core::ProjectMarker {
            marker: "uv.lock",
            manifest: "pyproject.toml",
            alternate_manifests: &[],
            workspace_root: true,
        }
    }
    async fn unjudged(&self, _project: &Project) -> Result<Vec<cooldown_core::UnjudgedPackage>> {
        Ok(Vec::new())
    }

    async fn dependencies(&self, _p: &Project, _scope: DepScope) -> Result<Vec<Dependency>> {
        Ok(vec![dep("typer", "0.25.1", true)])
    }
    async fn native_policy(&self, _p: &Project) -> Result<Option<NativePolicyLayer>> {
        Ok(None)
    }
    async fn verify_lock_current(&self, _p: &Project) -> Result<LockVerifyReport> {
        Ok(LockVerifyReport {
            status: LockStatus::Current,
            detail: "ok".into(),
        })
    }
}

#[async_trait]
impl ReleaseFetcher for HeldConflictFake {
    async fn releases(
        &self,
        dep: &Dependency,
        _fetch: &cooldown_core::FetchContext<'_>,
        _candidates: cooldown_core::CandidateScope,
    ) -> Result<Vec<Release>> {
        if dep.package.name == "typer" {
            Ok(Self::typer_releases())
        } else {
            Ok(Vec::new())
        }
    }
    async fn locked_release(
        &self,
        dep: &Dependency,
        _fetch: &cooldown_core::FetchContext<'_>,
    ) -> Result<Release> {
        if dep.package.name == "typer" {
            Ok(release_named(&Self::typer_releases(), "0.25.1"))
        } else {
            Err(CoreError::NotFound(dep.package.name.clone()))
        }
    }
}

#[async_trait]
impl ToolWrite for HeldConflictFake {
    fn mutation_tool(&self) -> ToolId {
        HELD_TOOL
    }

    async fn mutation_journal(&self, p: &Project, _plan: &Plan) -> Result<ProjectMutationJournal> {
        ProjectMutationJournal::capture(&p.root, std::iter::empty::<&camino::Utf8Path>())
    }
    async fn apply(&self, mutation: &PreparedMutation) -> Result<ApplyReport> {
        let (p, plan, _) = mutation.parts_for(self)?;
        // Any apply touches the tree it is handed — a dry-run must hand us the copy, never the real
        // root, so this sentinel never appears in the real project.
        std::fs::write(p.root.join("applied.sentinel"), "applied").unwrap();
        // The whole-graph resolve cannot land typer's candidate: huggingface-hub requires
        // typer<0.26.0, so it is HELD, naming the blocker — exactly upgrade's reported skip.
        let mut report = ApplyReport::default();
        for change in &plan.changes {
            if change.package.name == "typer" {
                report.skipped.push(Skipped {
                    change: change.clone(),
                    reason: SkipReason::GraphCeilingHeld,
                    offending: Some(PackageId::new(
                        HELD_TOOL,
                        "huggingface-hub".to_string(),
                        Some("proxy.example".into()),
                    )),
                    detail: None,
                });
            } else {
                report.applied.push(change.clone());
            }
        }
        Ok(report)
    }
    async fn apply_with_observer(
        &self,
        mutation: &PreparedMutation,
        _observer: &dyn ApplyObserver,
    ) -> Result<ApplyAttempt> {
        // The write set is empty, so the prepared state is the whole state the apply leaves.
        let journal = mutation.journal();
        let prepared = journal.state_for(journal)?;
        mutation.finished_attempt(self.apply(mutation).await, &prepared)
    }
    async fn build(&self, _p: &Project) -> Result<VerifyReport> {
        Ok(VerifyReport {
            ok: true,
            detail: "ok".into(),
        })
    }
}

fn held_conflict_workspace(root: Utf8PathBuf) -> Workspace {
    let fake = HeldConflictFake { root: root.clone() };
    let ctx = ProjectCtx {
        tool: HELD_TOOL,
        project: fake.project(),
        rel_path: Utf8PathBuf::from("."),
        policy: PolicyStack {
            layers: vec![builtin_default_layer()],
            strict_native: false,
        },
        edge_policy: EdgePolicy::default(),
        single_copy: Vec::new(),
        generated_members: None,
    };
    let mut adapters = AdapterSet::new();
    std::assert_matches!(
        adapters.register_target_verified_mutator(Arc::new(fake)),
        Ok(())
    );
    Workspace::new(
        adapters,
        vec![ctx],
        now(),
        Baseline::default(),
        root,
        Vec::new(),
    )
}

/// One held/blocked candidate as a run reports it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct HeldCandidate {
    /// The candidate package that came back skipped.
    package: String,
    /// The blocker the resolve named, when it named one.
    offending: Option<String>,
}

/// The held/blocked set a run reports: every typer-or-other candidate that came back skipped, with
/// the blocker the resolve named. Shared by the real and dry-run assertions so the two are compared
/// by the exact same extraction.
fn held_set(items: &[UpgradeRow]) -> Vec<HeldCandidate> {
    let mut held: Vec<HeldCandidate> = items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter_map(|item| {
            item.skipped.as_ref().map(|skipped| HeldCandidate {
                package: item.name.clone(),
                offending: skipped.offending.clone(),
            })
        })
        .collect();
    held.sort();
    held
}

#[tokio::test]
async fn dry_run_reports_the_truly_held_candidate_matching_the_real_run() {
    // The repro: typer's matured 0.26.7 is adoptable in isolation, but the whole-graph resolve HOLDS
    // it because huggingface-hub requires typer<0.26.0. A `--dry-run` must preview the TRUE outcome —
    // typer HELD (not `planned`/applied) — by running the same resolve against a throwaway copy, so it
    // agrees with the real run exactly.
    let TmpRoot {
        guard: _real_dir,
        root: real_root,
    } = tmp_root();
    let real_sentinel = real_root.join("applied.sentinel");

    let dry = held_conflict_workspace(real_root.clone())
        .upgrade(&RunOpts {
            dry_run: true,
            ..opts()
        })
        .await;

    // typer is reported HELD, naming its blocker — never a phantom `planned`/applied row.
    let typer = dry
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "typer")
        .expect("typer row");
    assert!(
        !typer.applied,
        "dry-run must not promise an upgrade the real run holds"
    );
    let skipped = typer
        .skipped
        .as_ref()
        .expect("typer must be held (skipped), not planned");
    assert_eq!(skipped.reason, SkipReason::GraphCeilingHeld);
    assert_eq!(
        skipped.offending.as_deref(),
        Some("huggingface-hub from proxy.example")
    );
    assert_eq!(dry.summary.applied, 0);
    assert_eq!(dry.summary.skipped, 1);
    // A dry-run never persists: the apply ran against the copy, so the real root has no sentinel and
    // the lock is reported untouched.
    assert!(
        !real_sentinel.as_std_path().exists(),
        "dry-run mutated the real project root"
    );
    assert_eq!(dry.meta.lock_status, None);

    // The real run produces the identical held/blocked set — the two agree by construction.
    let TmpRoot {
        guard: _real_dir2,
        root: real_root2,
    } = tmp_root();
    let real = held_conflict_workspace(real_root2.clone())
        .upgrade(&opts())
        .await;
    assert_eq!(
        held_set(&dry.items),
        held_set(&real.items),
        "dry-run's held set must equal the real run's"
    );
    assert_eq!(
        held_set(&real.items),
        vec![HeldCandidate {
            package: "typer".to_string(),
            offending: Some("huggingface-hub from proxy.example".to_string()),
        }],
    );
    // The real run did mutate its own (separate) root — proving the sentinel mechanism actually fires
    // when the apply is against the real tree, so the dry-run's absent sentinel is meaningful.
    assert!(
        real_root2.join("applied.sentinel").as_std_path().exists(),
        "the real run must mutate the real root",
    );
}

#[tokio::test]
async fn dry_run_leaves_the_real_lock_and_manifest_byte_identical() {
    // Beyond "no sentinel": the real on-disk manifest and lock must be byte-for-byte unchanged after a
    // dry-run, since the whole resolve ran against a throwaway copy.
    let TmpRoot { guard: _dir, root } = tmp_root();
    let manifest = root.join("pyproject.toml");
    let lock = root.join("uv.lock");
    std::fs::write(
        &manifest,
        indoc! {r#"
            [project]
            name = "snap"
            version = "0.1.0"
            dependencies = ["typer==0.25.1"]
        "#},
    )
    .unwrap();
    std::fs::write(
        &lock,
        indoc! {"
        version = 1
        revision = 3
        # typer 0.25.1
    "},
    )
    .unwrap();

    let digest = |path: &camino::Utf8Path| -> Vec<u8> {
        use std::hash::{Hash, Hasher};
        let bytes = std::fs::read(path).unwrap();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        // Pair the content hash with the raw length so a collision cannot mask a real change.
        let mut out = hasher.finish().to_be_bytes().to_vec();
        out.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
        out
    };
    let manifest_before = digest(&manifest);
    let lock_before = digest(&lock);

    let out = held_conflict_workspace(root.clone())
        .upgrade(&RunOpts {
            dry_run: true,
            ..opts()
        })
        .await;
    // The dry-run still computed the real held outcome…
    assert_eq!(out.summary.skipped, 1);
    assert_eq!(out.summary.applied, 0);
    // …without touching the real manifest or lock.
    assert_eq!(
        digest(&manifest),
        manifest_before,
        "dry-run modified the real manifest",
    );
    assert_eq!(digest(&lock), lock_before, "dry-run modified the real lock");
}

/// `--fail-on-new-duplicate` is honored only by pnpm's whole-graph settlement; on any other tool
/// the run says so with a usage note instead of letting a CI job believe its graph is gated.
#[tokio::test]
async fn the_duplicate_gate_flag_is_reported_inert_on_a_tool_without_the_guard() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let fake = fake(
        root,
        vec![dep("a", "v1.0.0", true)],
        Vec::new(),
        HashMap::new(),
        HashMap::new(),
    );
    let ws = workspace(fake, Baseline::default());

    let out = ws
        .upgrade(&RunOpts {
            fail_on_new_duplicate: true,
            ..opts()
        })
        .await;

    let note = out
        .warnings
        .iter()
        .find(|warning| {
            warning
                .message
                .starts_with("--fail-on-new-duplicate: go has no duplicate-copy guard")
        })
        .expect("the inert flag is reported");
    assert_eq!(note.kind, DiagnosticKind::Config);
    // Without the flag nothing is said: the note is about a request that cannot be honored.
    let silent = ws.upgrade(&opts()).await;
    assert!(
        silent
            .warnings
            .iter()
            .all(|warning| !warning.message.contains("--fail-on-new-duplicate")),
        "{:?}",
        silent.warnings
    );
}

/// `explain` leads with the decision: the same blocked verdict `outdated` reaches for the package,
/// carrying the blocker and the reason `upgrade` prints — so "why is this blocked?" is answered
/// without a whole-graph `upgrade --dry-run`.
#[tokio::test]
async fn explain_reports_the_upgrade_verdict_with_its_reason() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    let out = held_conflict_workspace(root)
        .explain("typer", &opts())
        .await?;

    assert_eq!(out.exit, Exit::Ok);
    let [verdict] = out.meta.verdicts.as_slice() else {
        panic!("one verdict per resolved version: {:?}", out.meta.verdicts);
    };
    assert_eq!(verdict.name, "typer");
    assert_eq!(verdict.current, "0.25.1");
    assert_eq!(verdict.adoptable_target.as_deref(), Some("0.26.7"));
    assert_eq!(verdict.status, OutdatedStatus::Blocked);
    assert_eq!(
        verdict.blocked_by.as_deref(),
        Some("huggingface-hub from proxy.example")
    );
    assert_eq!(
        verdict.blocked_reason.as_deref(),
        Some("held: conflicts with huggingface-hub from proxy.example")
    );
    // The window trace is still there beside the decision.
    assert!(out.steps.iter().any(|step| step.applied));
    Ok(())
}

/// `--offline` skips the upgrade-resolve verification the adoptable verdicts normally get (the
/// whole-graph resolve needs the registry), so the run says so instead of letting an unverified
/// `adoptable` read as a verified one; the online run carries no such note.
#[tokio::test]
async fn outdated_offline_says_the_adoptable_rows_are_unverified() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    // One matured minor, so the row is adoptable and would be verified online.
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let fake = fake(
        root,
        vec![dep("a", "v1.0.0", true)],
        Vec::new(),
        releases,
        HashMap::new(),
    );
    let ws = workspace(fake, Baseline::default());
    let mut offline = opts();
    offline.offline = true;

    let out = ws.outdated(&offline).await;

    // The row keeps its per-package verdict, and a config note says it went unverified.
    let a = out.items.iter().find(|item| item.name == "a").expect("a");
    assert_eq!(a.status, OutdatedStatus::Adoptable);
    let note = out
        .warnings
        .iter()
        .find(|warning| warning.kind == DiagnosticKind::Config)
        .expect("an offline note");
    assert!(
        note.message.contains("--offline") && note.message.contains("not verified"),
        "{}",
        note.message
    );
    // Online, the verification runs and nothing claims otherwise.
    let online = ws.outdated(&opts()).await;
    assert!(
        online
            .warnings
            .iter()
            .all(|warning| !warning.message.contains("--offline")),
        "{:?}",
        online.warnings
    );
}

/// `explain` lists every member's declaration of the package as the adapter reads it, and marks
/// the ones the run's exclude policy ignores — the same members it reports as `excludedMembers`.
#[tokio::test]
async fn explain_lists_every_declaration_and_marks_the_excluded_members() -> eyre::Result<()> {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut a = dep("a", "v1.0.0", true);
    a.members = vec![
        MemberRef {
            name: "kept".into(),
            path: "apps/kept".into(),
        },
        MemberRef {
            name: "dropped".into(),
            path: "apps/dropped".into(),
        },
    ];
    let fake = fake(
        root.clone(),
        vec![a],
        Vec::new(),
        HashMap::new(),
        HashMap::new(),
    );
    // A member that declares `a` in its manifest alone: no dependency row attributes it, so its
    // exclusion can only be judged from the declaration itself.
    std::fs::write(
        root.join("manifest-only-declarations"),
        "a peer-only apps/peer-only\n",
    )?;
    let ws = workspace(fake, Baseline::default());
    let mut opts = opts();
    // Folder globs are matched against member locations relative to the scan root.
    opts.scope = RunScope::new(&root, &root);
    opts.excludes = MemberExcludes::compile(
        &[],
        &[],
        &BTreeMap::from([(
            GO.as_str().to_string(),
            vec!["apps/dropped".to_string(), "apps/peer-only".to_string()],
        )]),
        &BTreeMap::new(),
    )?;

    let out = ws.explain("a", &opts).await?;

    // Both excluded members are reported, the manifest-only one included.
    assert_eq!(
        out.meta
            .excluded_members
            .iter()
            .map(|member| member.path.as_str())
            .collect::<Vec<_>>(),
        vec!["apps/dropped", "apps/peer-only"]
    );
    let declarations: Vec<(&str, Option<&str>, Option<&str>, bool)> = out
        .meta
        .declarations
        .iter()
        .map(|declaration| {
            (
                declaration.member.path.as_str(),
                declaration.range.as_deref(),
                declaration.resolved.as_deref(),
                declaration.excluded,
            )
        })
        .collect();
    // Every declaration is listed with the range and resolved version the fake records, and the
    // excluded members are marked — the manifest-only one from its declaration, since no row
    // attributes it.
    assert_eq!(
        declarations,
        vec![
            ("apps/kept", Some("^v1.0.0"), Some("v1.0.0"), false),
            ("apps/dropped", Some("^v1.0.0"), Some("v1.0.0"), true),
            ("apps/peer-only", Some("^1.0.0"), None, true),
        ]
    );
    Ok(())
}

/// `outdated`'s blocked row carries the reason `upgrade` would print for the same candidate, so
/// the row explains itself without a full `upgrade --dry-run` — every blocked row, not only the
/// ones with a named blocker.
#[tokio::test]
async fn an_outdated_blocked_row_carries_the_reason_upgrade_gives() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let out = held_conflict_workspace(root).outdated(&opts()).await;

    let typer = out
        .items
        .iter()
        .find(|item| item.name == "typer")
        .expect("typer row");
    assert_eq!(typer.status, OutdatedStatus::Blocked);
    assert_eq!(
        typer.blocked_by.as_deref(),
        Some("huggingface-hub from proxy.example")
    );
    // The same sentence the upgrade skip row prints.
    assert_eq!(
        typer.blocked_reason.as_deref(),
        Some("held: conflicts with huggingface-hub from proxy.example")
    );
    // The reason belongs to the blocked status alone: no other row carries one.
    assert!(
        out.items
            .iter()
            .filter(|item| item.status != OutdatedStatus::Blocked)
            .all(|item| item.blocked_reason.is_none()),
        "{:?}",
        out.items
    );
}

/// A feed that answers the first query and fails from then on, counting the queries it saw.
///
/// The shape a top-up hits when the feed goes down after the initial fetch: every later round
/// would ask again, so this is what proves the executor stops asking.
struct FlakyAdvisories {
    advisories: Vec<(String, RawAdvisory)>,
    queries: Mutex<usize>,
}

impl FlakyAdvisories {
    fn queries(&self) -> usize {
        *self.queries.lock()
    }
}

#[async_trait]
impl AdvisorySource for FlakyAdvisories {
    fn id(&self) -> AdvisorySourceId {
        AdvisorySourceId("osv")
    }

    async fn advisories(&self, _ecosystem: &str, packages: &[String]) -> Result<AdvisoryFetch> {
        let mut queries = self.queries.lock();
        *queries += 1;
        if *queries > 1 {
            return Err(CoreError::transient("advisory feed down".to_string()));
        }
        Ok(AdvisoryFetch {
            packages: self
                .advisories
                .iter()
                .filter(|(package, _)| packages.contains(package))
                .map(|(package, advisory)| PackageAdvisories {
                    package: package.clone(),
                    advisories: vec![advisory.clone()],
                })
                .collect(),
            stale: false,
        })
    }
}

/// A canned advisory feed for the conformance tests: static per-package advisories, an optional
/// stale marker, or a hard failure — the app must treat all three exactly like a real OSV
/// client.
struct StaticAdvisories {
    advisories: Vec<(String, RawAdvisory)>,
    stale: bool,
    unreachable: bool,
}

#[async_trait]
impl AdvisorySource for StaticAdvisories {
    fn id(&self) -> AdvisorySourceId {
        AdvisorySourceId("osv")
    }

    async fn advisories(&self, _ecosystem: &str, packages: &[String]) -> Result<AdvisoryFetch> {
        if self.unreachable {
            return Err(CoreError::transient("advisory feed down".to_string()));
        }
        Ok(AdvisoryFetch {
            packages: self
                .advisories
                .iter()
                .filter(|(package, _)| packages.contains(package))
                .map(|(package, advisory)| PackageAdvisories {
                    package: package.clone(),
                    advisories: vec![advisory.clone()],
                })
                .collect(),
            stale: self.stale,
        })
    }
}

/// A High advisory affecting everything below `fixed`, with `fixed` as its one fix version.
///
/// Spelled the way every real OSV document does — an `introduced` opens the range, even when it
/// is the "from the beginning" sentinel — because evaluation starts *not* vulnerable, so a range
/// that only closes describes nothing.
fn ghsa_fixed_by(id: &str, fixed: &str) -> RawAdvisory {
    RawAdvisory {
        id: id.to_string(),
        aliases: Vec::new(),
        severity: AdvisorySeverity::High,
        withdrawn: false,
        summary: "conformance advisory".to_string(),
        ranges: vec![RawAffectedRange {
            events: vec![
                cooldown_core::RawRangeEvent::Introduced("0".to_string()),
                cooldown_core::RawRangeEvent::Fixed(fixed.to_string()),
            ],
        }],
        affected_versions: Vec::new(),
        fixes: vec![fixed.to_string()],
    }
}

/// An advisory patched in `fixed` whose patch also ships in the later `also_fixed` release — the
/// shape OSV produces when one fix lands on several maintained release lines, so the feed names
/// more than one exact fix version. Only versions below `fixed` are affected.
fn ghsa_fixed_by_either(id: &str, fixed: &str, also_fixed: &str) -> RawAdvisory {
    RawAdvisory {
        fixes: vec![fixed.to_string(), also_fixed.to_string()],
        ..ghsa_fixed_by(id, fixed)
    }
}

/// A repo policy layer enabling the feed, optionally selecting the shorten mode (with a 1-day
/// security window).
fn advisory_layer(mode: Option<AdvisoryMode>) -> PolicyLayer {
    let mut layer = PolicyLayer::new(Origin::Repo(Utf8PathBuf::from("cooldown.toml")));
    layer.advisories = Some(AdvisoryPolicy {
        enabled: Some(true),
        mode,
        min_age: mode
            .filter(|mode| *mode == AdvisoryMode::Shorten)
            .map(|_| jiff::SignedDuration::from_hours(24)),
        ..AdvisoryPolicy::default()
    });
    layer
}

fn advisory_layers(mode: Option<AdvisoryMode>) -> Vec<PolicyLayer> {
    vec![
        cooldown_core::config::builtin_default_layer(),
        advisory_layer(mode),
    ]
}

/// The dep-a fixture the advisory tests share: locked at a mature `v1.0.0`, with a 2-day-old
/// `v1.1.0` (inside the 7d default window, past a 1d security window) that fixes `GHSA-CONF`.
fn advisory_fake(root: Utf8PathBuf) -> FakeEco {
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-15T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    fake(
        root,
        vec![dep("a", "v1.0.0", true)],
        Vec::new(),
        releases,
        locked,
    )
}

fn advisory_feed() -> Arc<StaticAdvisories> {
    Arc::new(StaticAdvisories {
        advisories: vec![("a".to_string(), ghsa_fixed_by("GHSA-CONF", "v1.1.0"))],
        stale: false,
        unreachable: false,
    })
}

/// Flag mode end to end: `outdated` annotates the fixing candidate without changing any verdict
/// — the row reads the same as an unadvised run plus the security block.
#[tokio::test]
async fn advisory_flag_mode_annotates_outdated_without_changing_the_verdict() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let unadvised = workspace(advisory_fake(root.clone()), Baseline::default())
        .outdated(&opts())
        .await;

    let ws = workspace_with_layers(
        advisory_fake(root.clone()),
        Baseline::default(),
        advisory_layers(None),
    )
    .with_advisory_source(advisory_feed());
    let advised = ws.outdated(&opts()).await;

    assert_eq!(advised.exit, Exit::Ok);
    let plain = &unadvised.items[0];
    let flagged = &advised.items[0];
    assert_eq!(flagged.status, plain.status, "flag mode changes no verdict");
    assert_eq!(flagged.status, OutdatedStatus::InCooldown);
    assert_eq!(flagged.adoptable_target, plain.adoptable_target);
    let security = flagged.security.as_ref().expect("annotated");
    assert_eq!(security.fixes, vec!["GHSA-CONF".to_string()]);
    assert_eq!(security.severity, AdvisorySeverity::High);
    assert!(!security.applied);
    assert!(plain.security.is_none(), "no feed, no annotation");
}

/// The shorten mode across the whole mutation pipeline — the load-bearing consistency: the
/// planner adopts the fix through the 1-day security window, and the post-apply residual gate
/// (advised from the same feed) accepts the now-young pin instead of rolling back the very
/// change the planner just made.
#[tokio::test]
async fn advisory_shorten_mode_upgrades_the_fix_and_the_residual_gate_keeps_it() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let ws = workspace_with_layers(
        advisory_fake(root.clone()),
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(advisory_feed());
    let out = ws.upgrade(&opts()).await;

    assert!(out.errors.is_empty(), "errors: {:?}", out.errors);
    assert_eq!(out.summary.applied, 1, "items: {:?}", out.items);
    let item = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "a")
        .expect("the planned fix");
    assert!(item.applied, "rolled back: {:?}", item.skipped);
    assert_eq!(item.to, "v1.1.0");
    // The row explains itself: a fast-tracked adoption must not read like a routine bump.
    let security = item.security.as_ref().expect("security provenance");
    assert_eq!(security.version, "v1.1.0");
    assert_eq!(security.fixes, vec!["GHSA-CONF".to_string()]);
    assert!(security.applied, "the security window is why it landed");

    // Without the shorten mode the same fixture plans nothing: v1.1.0 is inside the 7d window.
    let flag_ws = workspace_with_layers(
        advisory_fake(root.clone()),
        Baseline::default(),
        advisory_layers(None),
    )
    .with_advisory_source(advisory_feed());
    let flag_out = flag_ws.upgrade(&opts()).await;
    assert_eq!(flag_out.summary.applied, 0, "flag mode must not fast-track");
}

#[tokio::test]
async fn advisory_shortened_direct_and_transitive_trials_keep_native_exclusions() -> eyre::Result<()>
{
    for direct in [true, false] {
        let TmpRoot {
            guard: _guard,
            root,
        } = tmp_root();
        std::fs::write(root.join("persist-native-exclusions"), "")?;
        std::fs::write(root.join("fake.lock"), "original lock")?;
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            "minimumReleaseAge: 10080\n",
        )?;
        let mut adapter = advisory_fake(root.clone());
        if !direct {
            let mut dependency = adapter.direct.remove(0);
            dependency.direct = false;
            adapter.transitive.push(dependency);
        }
        adapter.state.get_mut().write_lock_on_apply = true;
        let mut options = opts();
        options.transitive = !direct;
        let outcome = workspace_with_layers(
            adapter,
            Baseline::default(),
            advisory_layers(Some(AdvisoryMode::Shorten)),
        )
        .with_advisory_source(advisory_feed())
        .upgrade(&options)
        .await;

        assert_eq!(
            outcome.exit,
            Exit::Ok,
            "direct={direct}: {:?}",
            outcome.errors
        );
        assert_eq!(outcome.summary.applied, 1, "{:?}", outcome.items);
        assert!(
            outcome
                .errors
                .iter()
                .all(|error| error.kind != DiagnosticKind::StaleLock)
        );
        assert!(
            outcome
                .items
                .iter()
                .filter_map(UpgradeRow::change)
                .any(|item| {
                    item.applied
                        && item
                            .security
                            .as_ref()
                            .is_some_and(|security| security.applied)
                })
        );
        assert!(std::fs::read_to_string(root.join("pnpm-workspace.yaml"))?.contains("a@v1.1.0"));
        assert_eq!(
            std::fs::read_to_string(root.join("fake.lock"))?,
            "mutated lock"
        );
    }
    Ok(())
}

#[tokio::test]
async fn rejected_advisory_trial_restores_native_workspace_bytes() -> eyre::Result<()> {
    let TmpRoot {
        guard: _guard,
        root,
    } = tmp_root();
    std::fs::write(root.join("persist-native-exclusions"), "")?;
    let native_before = indoc::indoc! {r#"
        # The user's native settings must survive a rejected candidate.
        minimumReleaseAge: 10080
        minimumReleaseAgeExclude:
          - "@corp/*"
    "#};
    std::fs::write(root.join("pnpm-workspace.yaml"), native_before)?;
    std::fs::write(root.join("fake.lock"), "original lock")?;
    let mut adapter = relock_introduces_fresh_transitive(root.clone());
    adapter.state.get_mut().write_lock_on_apply = true;
    let outcome = workspace_with_layers(adapter, Baseline::default(), advisory_layers(None))
        .with_advisory_source(Arc::new(StaticAdvisories {
            advisories: vec![("t".to_string(), ghsa_fixed_by("GHSA-T", "v0.5.0"))],
            stale: false,
            unreachable: false,
        }))
        .upgrade(&opts())
        .await;

    assert_eq!(outcome.summary.applied, 0, "{:?}", outcome.items);
    assert!(
        outcome
            .items
            .iter()
            .filter_map(UpgradeRow::change)
            .any(|item| {
                item.skipped
                    .as_ref()
                    .is_some_and(|skipped| skipped.reason == SkipReason::TransitiveInCooldown)
            })
    );
    assert_eq!(
        std::fs::read(root.join("pnpm-workspace.yaml"))?,
        native_before.as_bytes()
    );
    assert_eq!(
        std::fs::read_to_string(root.join("fake.lock"))?,
        "original lock"
    );
    Ok(())
}

/// A young cross-major security fix (2 days old, matured only under the 1-day security window)
/// with `a` locked at `v1.0.0`: the fix `v2.0.0` fixes `GHSA-CONF`.
fn young_major_fix(root: Utf8PathBuf) -> (FakeEco, Arc<StaticAdvisories>) {
    let fake = major_update_fake(
        root,
        true,
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v2.0.0",
                1,
                Some("2026-06-15T00:00:00Z"),
                Some(UpdateKind::Major),
            ),
        ],
    );
    let feed = Arc::new(StaticAdvisories {
        advisories: vec![("a".to_string(), ghsa_fixed_by("GHSA-CONF", "v2.0.0"))],
        stale: false,
        unreachable: false,
    });
    (fake, feed)
}

/// A `needs --major` hold keeps its security provenance: the held row says the target fixes the
/// advisory (and that the security window is why it matured), instead of reading as a routine
/// skip — the probe runs advised precisely so this hold surfaces at all.
#[tokio::test]
async fn a_held_back_major_security_fix_keeps_its_provenance() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let (fake, feed) = young_major_fix(root);
    let out = workspace_with_layers(
        fake,
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(feed)
    .upgrade(&opts())
    .await;

    assert_eq!(out.summary.applied, 0);
    let held = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| {
            item.skipped
                .as_ref()
                .is_some_and(|skip| skip.reason == SkipReason::NeedsMajor)
        })
        .expect("the held-back major row");
    assert_eq!(held.to, "v2.0.0");
    let security = held.security.as_ref().expect("security provenance");
    assert_eq!(security.fixes, vec!["GHSA-CONF".to_string()]);
    assert!(security.applied, "matured only under the security window");
}

/// A ceiling hold (here a declared manifest bound) keeps its security provenance the same way —
/// the ceiling recorder is a separate implementation from the `needs --major` one.
#[tokio::test]
async fn a_bound_held_security_fix_keeps_its_provenance() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let (mut fake, feed) = young_major_fix(root);
    if let Some(release) = fake
        .releases
        .get_mut("a")
        .and_then(|releases| releases.get_mut(1))
    {
        release.beyond_declared_bound = true;
    }
    if let Some(dep) = fake.direct.first_mut() {
        dep.declared_bound = Some(">=1, <2".to_string());
    }
    let out = workspace_with_layers(
        fake,
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(feed)
    .upgrade(&RunOpts {
        allow_major: true,
        ..opts()
    })
    .await;

    assert_eq!(out.summary.applied, 0);
    let held = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| {
            item.skipped
                .as_ref()
                .is_some_and(|skip| skip.reason == SkipReason::DeclaredBoundHeld)
        })
        .expect("the bound-held row");
    assert_eq!(held.to, "v2.0.0");
    let security = held.security.as_ref().expect("security provenance");
    assert_eq!(security.fixes, vec!["GHSA-CONF".to_string()]);
    assert!(security.applied, "matured only under the security window");
}

/// A direct dependency its exact pin holds keeps its security provenance the same way: the row
/// says the target it could be loosened to fixes the advisory, matured only under the security
/// window.
#[tokio::test]
async fn a_pin_held_security_fix_keeps_its_provenance() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut fake = advisory_fake(root);
    if let Some(dep) = fake.direct.first_mut() {
        dep.pinned = true;
    }
    let out = workspace_with_layers(
        fake,
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(advisory_feed())
    .upgrade(&opts())
    .await;

    assert_eq!(out.summary.applied, 0);
    let held = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| {
            item.skipped
                .as_ref()
                .is_some_and(|skip| skip.reason == SkipReason::PinHeld)
        })
        .expect("the pin-held row");
    assert_eq!(held.to, "v1.1.0");
    let security = held.security.as_ref().expect("security provenance");
    assert_eq!(security.fixes, vec!["GHSA-CONF".to_string()]);
    assert!(security.applied, "matured only under the security window");
}

/// A package whose resolved source is not provably in the advisory ecosystem (a private
/// registry's namesake of a public package) carries no advisory identity: it is never queried,
/// never annotated, and never earns the security window — the public package's advisories are
/// about a different package. The narrowed coverage is said out loud, once.
#[tokio::test]
async fn an_unproven_source_gets_no_advisory_identity() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let private = |root: Utf8PathBuf| {
        let mut eco = advisory_fake(root);
        for dep in &mut eco.direct {
            dep.advisory_identity = None;
        }
        eco
    };

    // Shorten mode: the same fixture whose public form fast-tracks the fix
    // (see `advisory_shorten_mode_upgrades_the_fix_and_the_residual_gate_keeps_it`)
    // must plan nothing when the package's origin is unproven.
    let out = workspace_with_layers(
        private(root.clone()),
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(advisory_feed())
    .upgrade(&opts())
    .await;
    assert_eq!(
        out.summary.applied, 0,
        "a public namesake's advisory must not fast-track a private package: {:?}",
        out.items
    );
    assert!(
        out.warnings.iter().any(|warning| {
            warning.kind == DiagnosticKind::AdvisoryEcosystemUnsupported
                && warning.message.contains("advisory ecosystem")
        }),
        "withheld coverage must be loud: {:?}",
        out.warnings
    );

    // Flag mode: no annotation either — the advisory names a different package.
    let advised = workspace_with_layers(private(root), Baseline::default(), advisory_layers(None))
        .with_advisory_source(advisory_feed())
        .outdated(&opts())
        .await;
    assert!(
        advised.items[0].security.is_none(),
        "an unproven source must not inherit the public package's annotation"
    );
}

/// The read-side plumbing of feed-time confirmation: an identity the adapter withholds when
/// `outdated` consults the feed (npm's effective-registry veto) is neither queried nor matched
/// — the row loses its annotation and the withheld coverage warns — however confidently
/// `dependencies()` granted it.
#[tokio::test]
async fn outdated_confirms_identities_with_the_adapter_before_the_feed() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut eco = advisory_fake(root);
    eco.confirm_strips = Some("a".to_string());
    let ws = workspace_with_layers(eco, Baseline::default(), advisory_layers(None))
        .with_advisory_source(advisory_feed());
    let out = ws.outdated(&opts()).await;

    assert!(
        out.items[0].security.is_none(),
        "a feed-time-withheld identity is never matched: {:?}",
        out.items[0].security
    );
    assert!(
        out.warnings
            .iter()
            .any(|warning| warning.kind == DiagnosticKind::AdvisoryEcosystemUnsupported),
        "the withheld coverage is loud: {:?}",
        out.warnings
    );
}

/// The upgrade-side plumbing of the same confirmation: without it, the shorten mode adopts the
/// young fix on the strength of an identity the adapter would have withheld at feed time.
#[tokio::test]
async fn upgrade_confirms_identities_with_the_adapter_before_the_feed() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut eco = advisory_fake(root);
    eco.confirm_strips = Some("a".to_string());
    let ws = workspace_with_layers(
        eco,
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(advisory_feed());
    let out = ws.upgrade(&opts()).await;

    assert_eq!(
        out.summary.applied, 0,
        "no security window without a confirmed identity: {:?}",
        out.items
    );
    assert!(
        out.warnings
            .iter()
            .any(|warning| warning.kind == DiagnosticKind::AdvisoryEcosystemUnsupported),
        "the withheld coverage is loud: {:?}",
        out.warnings
    );
}

/// The collateral-provenance fixture: a matured routine `a` bump planned under `-p a`, with the
/// transitive `t` outside the planning scope entirely — so any movement of `t` is purely the
/// resolver's, claimed by no planned row and probed by no planner.
fn collateral_fixture(root: Utf8PathBuf, t_releases: Vec<Release>, t_locked: Release) -> FakeEco {
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-01-02T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let t_current = t_locked.version.clone();
    releases.insert("t".to_string(), t_releases);
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert("t".to_string(), t_locked);
    fake(
        root,
        vec![dep("a", "v1.0.0", true)],
        vec![dep("t", t_current.as_str(), false)],
        releases,
        locked,
    )
}

fn collateral_move(from: &str, to: &str, kind: UpdateKind, downgrade: bool) -> Change {
    Change {
        package: PackageId::new(GO, "t", Some("proxy.example".into())),
        from: Version::new(from),
        to: Version::new(to),
        kind,
        downgrade,
        direct: false,
        members: Vec::new(),
    }
}

/// A resolver-induced collateral change that lands an exact security fix must carry the same
/// provenance a planned row would: `t` is outside the planning scope, but the joint resolve
/// drags it onto the young fix admitted only by the security window — and that applied row must
/// not read as a routine move.
#[tokio::test]
async fn a_collateral_security_fix_keeps_its_provenance() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut eco = collateral_fixture(
        root,
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            // Two days old: inside the 7d default window, past the 1d security window.
            rel(
                "v2.0.0",
                1,
                Some("2026-06-15T00:00:00Z"),
                Some(UpdateKind::Major),
            ),
        ],
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    eco.collateral_on_apply = vec![collateral_move(
        "v1.0.0",
        "v2.0.0",
        UpdateKind::Major,
        false,
    )];
    pair_the_lock(&eco);
    let feed = Arc::new(StaticAdvisories {
        advisories: vec![("t".to_string(), ghsa_fixed_by("GHSA-COLL", "v2.0.0"))],
        stale: false,
        unreachable: false,
    });
    let out = workspace_with_layers(
        eco,
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(feed)
    .upgrade(&RunOpts {
        package: vec![PatternGlob::new("a").expect("glob")],
        ..opts()
    })
    .await;

    assert!(out.errors.is_empty(), "errors: {:?}", out.errors);
    let collateral_row = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "t" && item.applied)
        .expect("the collateral applied row");
    assert_eq!(collateral_row.to, "v2.0.0");
    let security = collateral_row
        .security
        .as_ref()
        .expect("a collateral exact fix must not read as a routine move");
    assert_eq!(security.fixes, vec!["GHSA-COLL".to_string()]);
    assert_eq!(security.version, "v2.0.0");
    assert!(security.applied, "the security window admits the young pin");
}

/// A project whose `a` upgrade rolls the collateral `t` back from `v1.0.2`, the exact fix of
/// `GHSA-COLL`, to the older matured `v1.0.1`, with its lock paired.
fn collateral_rollback_off_a_fix(root: Utf8PathBuf) -> FakeEco {
    let mut eco = collateral_fixture(
        root,
        vec![
            rel("v1.0.1", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.0.2",
                1,
                Some("2026-01-02T00:00:00Z"),
                Some(UpdateKind::Patch),
            ),
        ],
        rel("v1.0.2", 1, Some("2026-01-02T00:00:00Z"), None),
    );
    eco.collateral_on_apply = vec![collateral_move("v1.0.2", "v1.0.1", UpdateKind::Patch, true)];
    pair_the_lock(&eco);
    eco
}

/// The workspace of `eco`, its advisory feed listing `t` `v1.0.2` as the fix of `GHSA-COLL`.
fn workspace_beside_the_fix(eco: FakeEco) -> Workspace {
    let feed = Arc::new(StaticAdvisories {
        advisories: vec![("t".to_string(), ghsa_fixed_by("GHSA-COLL", "v1.0.2"))],
        stale: false,
        unreachable: false,
    });
    workspace_with_layers(
        eco,
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(feed)
}

/// The options that upgrade `a` alone.
fn upgrade_only_a() -> RunOpts {
    RunOpts {
        package: vec![PatternGlob::new("a").expect("glob")],
        ..opts()
    }
}

/// A collateral downgrade off an advisory's exact fix version must not commit in silence: the
/// landing version is old and matured, so the residual gate passes it — the promised rollback
/// warning is the only signal left.
#[tokio::test]
async fn a_collateral_rollback_off_a_fix_warns() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let out = workspace_beside_the_fix(collateral_rollback_off_a_fix(root))
        .upgrade(&upgrade_only_a())
        .await;

    assert!(out.errors.is_empty(), "errors: {:?}", out.errors);
    let collateral_row = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "t" && item.applied)
        .expect("the collateral applied row");
    assert_eq!(collateral_row.to, "v1.0.1");
    assert!(collateral_row.downgrade);
    assert!(
        collateral_row.security.is_none(),
        "the landing version fixes nothing"
    );
    // The lock the run leaves locks `t` at `v1.0.1` only, so the fix truly left it: one warning.
    let rollbacks: Vec<&Diagnostic> = out
        .warnings
        .iter()
        .filter(|warning| warning.kind == DiagnosticKind::AdvisoryRollback)
        .collect();
    assert_eq!(rollbacks.len(), 1, "{rollbacks:?}");
    assert!(
        rollbacks[0].message.contains("GHSA-COLL")
            && rollbacks[0].message.contains("rolled t back"),
        "the rollback off the fix must warn: {rollbacks:?}"
    );
}

/// The rollback warning says the fix is no longer locked, which only the lock the run leaves can
/// tell: a later step of the run that locks `t` at the fix again, here the final edge
/// normalization, leaves nothing to warn of.
#[tokio::test]
async fn a_rollback_off_a_fix_a_later_step_locks_again_does_not_warn() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("edge.snapshot"), b"run start").unwrap();
    std::fs::write(root.join("normalization-moves"), b"t v1.0.2").unwrap();
    let out = workspace_beside_the_fix(collateral_rollback_off_a_fix(root))
        .upgrade(&upgrade_only_a())
        .await;

    assert!(out.errors.is_empty(), "errors: {:?}", out.errors);
    // The batch did roll `t` back, but the run's net change to the lock is `a` alone.
    let moved: Vec<&str> = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter(|item| item.applied && item.edge.is_none())
        .map(|item| item.name.as_str())
        .collect();
    assert_eq!(moved, ["a"]);
    assert!(
        !out.warnings
            .iter()
            .any(|warning| warning.kind == DiagnosticKind::AdvisoryRollback),
        "the fix is locked again: {:?}",
        out.warnings
    );
}

/// The advisory rollback warnings of `diagnostics`.
fn rollback_warnings(diagnostics: &[Diagnostic]) -> Vec<&Diagnostic> {
    diagnostics
        .iter()
        .filter(|warning| warning.kind == DiagnosticKind::AdvisoryRollback)
        .collect()
}

/// A copy of `t` that no apply moves still binds the fix, so the batch's move of the other copy
/// leaves the fix locked and nothing to warn of.
#[tokio::test]
async fn a_rollback_off_a_fix_another_copy_still_binds_does_not_warn() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("second-copy"), b"t v1.0.2").unwrap();
    let out = workspace_beside_the_fix(collateral_rollback_off_a_fix(root))
        .upgrade(&upgrade_only_a())
        .await;

    assert!(out.errors.is_empty(), "errors: {:?}", out.errors);
    assert!(
        out.items
            .iter()
            .filter_map(UpgradeRow::change)
            .any(|item| item.name == "t" && item.applied && item.to == "v1.0.1"),
        "the batch rolled one copy back: {:?}",
        out.items
    );
    assert_eq!(rollback_warnings(&out.warnings), Vec::<&Diagnostic>::new());
}

/// The batch records its move off the fix even while another copy still binds it, so a later
/// step that drops that last copy, here the final edge normalization, leaves the fix gone and
/// the run warns of it.
#[tokio::test]
async fn a_rollback_off_a_fix_whose_last_copy_a_later_step_drops_warns() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("second-copy"), b"t v1.0.2").unwrap();
    std::fs::write(root.join("edge.snapshot"), b"run start").unwrap();
    std::fs::write(root.join("normalization-moves"), b"t#2 v1.0.1").unwrap();
    let out = workspace_beside_the_fix(collateral_rollback_off_a_fix(root))
        .upgrade(&upgrade_only_a())
        .await;

    assert!(out.errors.is_empty(), "errors: {:?}", out.errors);
    let rollbacks = rollback_warnings(&out.warnings);
    assert_eq!(rollbacks.len(), 1, "{rollbacks:?}");
    assert!(
        rollbacks[0].message.contains("rolled t back from v1.0.2")
            && rollbacks[0].message.contains("the fix is no longer locked"),
        "{rollbacks:?}"
    );
}

/// A lock whose last image cannot be read for the fix, here one rewritten by the build after
/// cooldown last checked it, keeps the verified rollback but does not claim the fix is gone.
#[tokio::test]
async fn a_rollback_off_a_fix_the_last_lock_cannot_confirm_is_qualified() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let eco = collateral_rollback_off_a_fix(root.clone());
    // The build puts the lock the run started from back.
    std::fs::copy(root.join("fake.lock"), root.join("build-writes-lock")).unwrap();
    let out = workspace_beside_the_fix(eco)
        .upgrade(&RunOpts {
            build: true,
            ..upgrade_only_a()
        })
        .await;

    let rollbacks = rollback_warnings(&out.warnings);
    assert_eq!(rollbacks.len(), 1, "{rollbacks:?}");
    assert!(
        rollbacks[0].message.contains("rolled t back from v1.0.2")
            && rollbacks[0]
                .message
                .contains("cooldown could not confirm whether the final lock still holds t v1.0.2")
            && !rollbacks[0].message.contains("no longer locked"),
        "{rollbacks:?}"
    );
}

/// A writer that cannot pair its lock still answers for the lock its run leaves, and a real run
/// and `outdated`'s preview of it decide the warning alike.
#[tokio::test]
async fn an_unpaired_lock_warns_alike_in_runs_and_previews() {
    for preview in [false, true] {
        let TmpRoot { guard: _g, root } = tmp_root();
        let mut eco = collateral_rollback_off_a_fix(root.clone());
        std::fs::remove_file(root.join("paired-lock")).unwrap();
        std::fs::write(root.join("unpaired-lock"), b"").unwrap();
        eco.collateral_on_apply =
            vec![collateral_move("v1.0.2", "v1.0.1", UpdateKind::Patch, true)];
        let ws = workspace_beside_the_fix(eco);
        let warnings = if preview {
            ws.outdated(&upgrade_only_a()).await.warnings
        } else {
            ws.upgrade(&upgrade_only_a()).await.warnings
        };

        let rollbacks = rollback_warnings(&warnings);
        assert_eq!(rollbacks.len(), 1, "preview {preview}: {rollbacks:?}");
        // A preview speaks in the conditional throughout, a real run in the past and present.
        let expected = if preview {
            "the resolve would roll t back from v1.0.2 — the fix for GHSA-COLL — to v1.0.1; the fix would no longer be locked (pin or `baseline` it to keep it)"
        } else {
            "the resolve rolled t back from v1.0.2 — the fix for GHSA-COLL — to v1.0.1; the fix is no longer locked (pin or `baseline` it to keep it)"
        };
        assert_eq!(rollbacks[0].message, expected, "preview {preview}");
    }
}

/// `outdated` previews the same rollback `upgrade` lands, and warns of the fix its copy's lock
/// no longer holds.
#[tokio::test]
async fn outdated_warns_of_a_fix_its_preview_rolls_back() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let out = workspace_beside_the_fix(collateral_rollback_off_a_fix(root))
        .outdated(&upgrade_only_a())
        .await;

    let rollbacks = rollback_warnings(&out.warnings);
    assert_eq!(rollbacks.len(), 1, "{rollbacks:?}");
    assert!(
        rollbacks[0]
            .message
            .contains("the resolve would roll t back from v1.0.2")
            && rollbacks[0]
                .message
                .contains("the fix would no longer be locked"),
        "{rollbacks:?}"
    );
}

/// A *forward* collateral move can abandon a fix too: OSV ranges may reintroduce a
/// vulnerability, so an advisory fixed at `v1.0.2` can list `v3.1.0` as affected again. Both
/// versions here are old and matured, so the residual gate passes the landing pin as routine —
/// the direction-neutral fix-loss warning is the only signal left.
#[tokio::test]
async fn a_collateral_forward_move_onto_a_reintroduced_advisory_warns() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut eco = collateral_fixture(
        root,
        vec![
            rel("v1.0.2", 0, Some("2026-01-02T00:00:00Z"), None),
            rel(
                "v3.1.0",
                1,
                Some("2026-01-03T00:00:00Z"),
                Some(UpdateKind::Major),
            ),
        ],
        rel("v1.0.2", 0, Some("2026-01-02T00:00:00Z"), None),
    );
    eco.collateral_on_apply = vec![collateral_move(
        "v1.0.2",
        "v3.1.0",
        UpdateKind::Major,
        false,
    )];
    let mut advisory = ghsa_fixed_by("GHSA-COLL", "v1.0.2");
    advisory.affected_versions = vec!["v3.1.0".to_string()];
    let feed = Arc::new(StaticAdvisories {
        advisories: vec![("t".to_string(), advisory)],
        stale: false,
        unreachable: false,
    });
    let out = workspace_with_layers(
        eco,
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(feed)
    .upgrade(&RunOpts {
        package: vec![PatternGlob::new("a").expect("glob")],
        ..opts()
    })
    .await;

    assert!(out.errors.is_empty(), "errors: {:?}", out.errors);
    assert!(
        out.warnings.iter().any(|warning| {
            warning.kind == DiagnosticKind::AdvisoryRollback
                && warning.message.contains("moved t from v1.0.2")
                && warning.message.contains("GHSA-COLL")
                && warning.message.contains("affected again")
        }),
        "the forward move off the fix must warn: {:?}",
        out.warnings
    );
}

/// The anti-noise half of direction-neutral fix loss: a forward move past a fix boundary onto a
/// version the advisory does *not* list stays silent — past the boundary the graph is
/// ordinarily still fixed, and warning there would fire on every routine upgrade of a package
/// that ever adopted a security fix.
#[tokio::test]
async fn a_collateral_forward_move_past_a_fix_stays_silent() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut eco = collateral_fixture(
        root,
        vec![
            rel("v1.0.2", 0, Some("2026-01-02T00:00:00Z"), None),
            rel(
                "v1.0.4",
                1,
                Some("2026-01-03T00:00:00Z"),
                Some(UpdateKind::Patch),
            ),
        ],
        rel("v1.0.2", 0, Some("2026-01-02T00:00:00Z"), None),
    );
    eco.collateral_on_apply = vec![collateral_move(
        "v1.0.2",
        "v1.0.4",
        UpdateKind::Patch,
        false,
    )];
    let feed = Arc::new(StaticAdvisories {
        advisories: vec![("t".to_string(), ghsa_fixed_by("GHSA-COLL", "v1.0.2"))],
        stale: false,
        unreachable: false,
    });
    let out = workspace_with_layers(
        eco,
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(feed)
    .upgrade(&RunOpts {
        package: vec![PatternGlob::new("a").expect("glob")],
        ..opts()
    })
    .await;

    assert!(out.errors.is_empty(), "errors: {:?}", out.errors);
    assert!(
        !out.warnings
            .iter()
            .any(|warning| warning.kind == DiagnosticKind::AdvisoryRollback),
        "a still-fixed landing version must not warn: {:?}",
        out.warnings
    );
}

/// The common OSV shape expresses a reintroduction as *ranges alone* — `introduced 0`,
/// `fixed v1.0.2`, `introduced v3.0.0` — with no enumerated affected versions. The gate's
/// single-release classification cannot order those boundaries, so the commit-time capture
/// must re-classify the landing package against its full release list and still warn.
#[tokio::test]
async fn a_collateral_forward_move_onto_a_range_only_reintroduction_warns() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut eco = collateral_fixture(
        root,
        vec![
            rel("v1.0.2", 0, Some("2026-01-02T00:00:00Z"), None),
            rel(
                "v3.0.0",
                1,
                Some("2026-01-03T00:00:00Z"),
                Some(UpdateKind::Major),
            ),
            rel(
                "v3.1.0",
                2,
                Some("2026-01-04T00:00:00Z"),
                Some(UpdateKind::Major),
            ),
        ],
        rel("v1.0.2", 0, Some("2026-01-02T00:00:00Z"), None),
    );
    eco.collateral_on_apply = vec![collateral_move(
        "v1.0.2",
        "v3.1.0",
        UpdateKind::Major,
        false,
    )];
    let mut advisory = ghsa_fixed_by("GHSA-COLL", "v1.0.2");
    advisory.ranges = vec![RawAffectedRange {
        events: vec![
            cooldown_core::RawRangeEvent::Introduced("0".to_string()),
            cooldown_core::RawRangeEvent::Fixed("v1.0.2".to_string()),
            cooldown_core::RawRangeEvent::Introduced("v3.0.0".to_string()),
        ],
    }];
    assert!(
        advisory.affected_versions.is_empty(),
        "the reintroduction must be provable from the range alone"
    );
    let feed = Arc::new(StaticAdvisories {
        advisories: vec![("t".to_string(), advisory)],
        stale: false,
        unreachable: false,
    });
    let out = workspace_with_layers(
        eco,
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(feed)
    .upgrade(&RunOpts {
        package: vec![PatternGlob::new("a").expect("glob")],
        ..opts()
    })
    .await;

    assert!(out.errors.is_empty(), "errors: {:?}", out.errors);
    assert!(
        out.warnings.iter().any(|warning| {
            warning.kind == DiagnosticKind::AdvisoryRollback
                && warning.message.contains("moved t from v1.0.2")
                && warning.message.contains("GHSA-COLL")
                && warning.message.contains("affected again")
        }),
        "a range-only reintroduction must warn like an enumerated one: {:?}",
        out.warnings
    );
}

/// The planned twin of the range-only case: the newest matured candidate lands inside a
/// reintroduced range the advisory expresses without enumerating a single version.
#[tokio::test]
async fn a_planned_move_onto_a_range_only_reintroduction_warns() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.2", 0, Some("2026-01-02T00:00:00Z"), None),
            rel(
                "v1.5.0",
                1,
                Some("2026-01-03T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
            rel(
                "v1.9.0",
                2,
                Some("2026-01-04T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.2", 0, Some("2026-01-02T00:00:00Z"), None),
    );
    let eco = fake(
        root,
        vec![dep("a", "v1.0.2", true)],
        Vec::new(),
        releases,
        locked,
    );
    let mut advisory = ghsa_fixed_by("GHSA-CONF", "v1.0.2");
    advisory.ranges = vec![RawAffectedRange {
        events: vec![
            cooldown_core::RawRangeEvent::Introduced("0".to_string()),
            cooldown_core::RawRangeEvent::Fixed("v1.0.2".to_string()),
            cooldown_core::RawRangeEvent::Introduced("v1.5.0".to_string()),
        ],
    }];
    let ws = workspace_with_layers(
        eco,
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(Arc::new(StaticAdvisories {
        advisories: vec![("a".to_string(), advisory)],
        stale: false,
        unreachable: false,
    }));
    let out = ws.upgrade(&opts()).await;

    assert!(out.errors.is_empty(), "errors: {:?}", out.errors);
    let row = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "a" && item.applied)
        .expect("the planned applied row");
    assert_eq!(row.to, "v1.9.0");
    assert!(
        out.warnings.iter().any(|warning| {
            warning.kind == DiagnosticKind::AdvisoryRollback
                && warning.message.contains("moved a from v1.0.2")
                && warning.message.contains("GHSA-CONF")
                && warning.message.contains("affected again")
        }),
        "the planned range-only reintroduction must warn: {:?}",
        out.warnings
    );
}

/// A *planned* move abandons a fix the same way a collateral one does — the planner prefers
/// fixes but is deliberately not a vulnerability gate, so the newest matured candidate wins
/// even when the advisory lists it as affected again — and planned rows previously carried no
/// fix-loss check at all.
#[tokio::test]
async fn a_planned_move_onto_a_reintroduced_advisory_warns() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.2", 0, Some("2026-01-02T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-01-03T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.2", 0, Some("2026-01-02T00:00:00Z"), None),
    );
    let eco = fake(
        root,
        vec![dep("a", "v1.0.2", true)],
        Vec::new(),
        releases,
        locked,
    );
    let mut advisory = ghsa_fixed_by("GHSA-CONF", "v1.0.2");
    advisory.affected_versions = vec!["v1.1.0".to_string()];
    let ws = workspace_with_layers(
        eco,
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(Arc::new(StaticAdvisories {
        advisories: vec![("a".to_string(), advisory)],
        stale: false,
        unreachable: false,
    }));
    let out = ws.upgrade(&opts()).await;

    assert!(out.errors.is_empty(), "errors: {:?}", out.errors);
    let row = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "a" && item.applied)
        .expect("the planned applied row");
    assert_eq!(row.to, "v1.1.0");
    assert!(
        out.warnings.iter().any(|warning| {
            warning.kind == DiagnosticKind::AdvisoryRollback
                && warning.message.contains("moved a from v1.0.2")
                && warning.message.contains("GHSA-CONF")
        }),
        "the planned move off the fix must warn: {:?}",
        out.warnings
    );
}

/// A project whose matured `a` upgrade drags a fresh transitive `t` into the graph on apply —
/// the re-lock shape that introduces a package no initial advisory fetch could have asked about.
///
/// `t` is locked at `v0.5.0`, two days old: inside the 7d default window, past a 1d security
/// window.
fn relock_introduces_fresh_transitive(root: Utf8PathBuf) -> FakeEco {
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert(
        "t".to_string(),
        rel("v0.5.0", 0, Some("2026-06-15T00:00:00Z"), None),
    );
    FakeEco {
        fresh_transitive: Some(dep("t", "v0.5.0", false)),
        inject_fresh_on_apply: true,
        ..fake(
            root,
            vec![dep("a", "v1.0.0", true)],
            Vec::new(),
            releases,
            locked,
        )
    }
}

/// `fix` rolls a security bump younger than even the security window back to a version the same
/// advisory marks affected — and says so.
///
/// The verdict is deliberately unchanged: `fix` exists to make `check` pass, and the feed is not
/// a vulnerability gate (see the module docs).
/// Undoing a security fix *silently* is the part that would be indefensible, so the run names
/// the advisory and points at `baseline`.
#[tokio::test]
async fn fix_warns_when_a_rollback_re_enters_an_advisory() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let ws = workspace_with_layers(
        rollback_reentry_fake(root),
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(advisory_feed());
    let out = ws.fix(&opts()).await;

    let rolled_back = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "a")
        .expect("the planned rollback");
    assert_eq!(rolled_back.to, "v1.0.0", "the verdict is unchanged");
    assert!(
        out.warnings.iter().any(|warning| {
            warning.message.contains("re-enters GHSA-CONF") && warning.message.contains("baseline")
        }),
        "the rollback must name what it re-enters: {:?}",
        out.warnings
    );
}

/// Locked on `a@v1.1.0`, the half-day-old fix for `GHSA-CONF` — the pin `fix` wants to roll
/// back to the affected `v1.0.0`.
fn rollback_reentry_fake(root: Utf8PathBuf) -> FakeEco {
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            // The fix, merged half a day ago: younger than even the 1d security window.
            rel(
                "v1.1.0",
                1,
                Some("2026-06-16T12:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.1.0", 1, Some("2026-06-16T12:00:00Z"), None),
    );
    fake(
        root,
        vec![dep("a", "v1.1.0", true)],
        Vec::new(),
        releases,
        locked,
    )
}

/// A rollback warning may only survive if the rollback landed: when the batch is rolled back
/// after apply (here the post-apply graph probe fails, restoring the journal), the note parked
/// for it goes down with the batch instead of claiming a rollback that never happened.
#[tokio::test]
async fn a_rejected_rollback_takes_its_advisory_warning_down_with_it() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut fake = rollback_reentry_fake(root);
    fake.fail_graph_after_apply = true;
    let ws = workspace_with_layers(
        fake,
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(advisory_feed());
    let out = ws.fix(&opts()).await;

    let rejected = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "a")
        .expect("the failed rollback row");
    assert!(
        rejected.error.is_some(),
        "the failed batch must be reported"
    );
    assert!(
        out.warnings
            .iter()
            .all(|warning| !warning.message.contains("GHSA-CONF")),
        "no rollback happened, so nothing was re-entered: {:?}",
        out.warnings
    );
}

/// `fix --dry-run` reports the re-entry in the conditional: nothing rolled back, so the
/// warning says what *would* happen, matching the mood of the dry run's own rows.
#[tokio::test]
async fn a_dry_run_rollback_warning_speaks_in_the_conditional() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let ws = workspace_with_layers(
        rollback_reentry_fake(root),
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(advisory_feed());
    let out = ws
        .fix(&RunOpts {
            dry_run: true,
            ..opts()
        })
        .await;

    assert!(
        out.warnings.iter().any(|warning| {
            warning
                .message
                .contains("would roll it back to v1.0.0, re-entering GHSA-CONF")
        }),
        "the dry run must speak in the conditional: {:?}",
        out.warnings
    );
}

/// `outdated` verifies adoptable rows with a real upgrade preview against a throwaway copy —
/// and publishes the preview's warnings.
/// A reconcile rollback inside that preview must therefore report like a dry run's: nothing of
/// the user's was rolled back, so the advisory warning speaks in the conditional.
#[tokio::test]
async fn an_outdated_preview_rollback_warning_speaks_in_the_conditional() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let t_releases = too_fresh_fix_releases();
    releases.insert("t".to_string(), t_releases.clone());
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert("t".to_string(), release_named(&t_releases, "v1.0.2"));
    // Reconcilable rather than forced, so the preview's trial rolls the floated `t` back —
    // re-entering the advisory its fresh pin fixes — instead of holding `a`.
    let mut floated = dep("t", "v1.0.2", false);
    floated.graph_floor = Some(Version::new("v1.0.0"));
    let fake = FakeEco {
        fresh_transitive: Some(floated),
        inject_fresh_on_apply: true,
        ..fake(
            root,
            vec![dep("a", "v1.0.0", true)],
            Vec::new(),
            releases,
            locked,
        )
    };
    let feed = Arc::new(StaticAdvisories {
        advisories: vec![("t".to_string(), ghsa_fixed_by("GHSA-T", "v1.0.2"))],
        stale: false,
        unreachable: false,
    });
    let ws = workspace_with_layers(fake, Baseline::default(), advisory_layers(None))
        .with_advisory_source(feed);
    let out = ws.outdated(&opts()).await;

    assert!(
        out.warnings.iter().any(|warning| {
            warning
                .message
                .contains("would roll it back to v1.0.1, re-entering GHSA-T")
        }),
        "the read-only run must speak in the conditional: {:?}",
        out.warnings
    );
    assert!(
        out.warnings
            .iter()
            .all(|warning| !warning.message.contains("re-enters GHSA-T")),
        "no active-voice rollback claim in a read-only run: {:?}",
        out.warnings
    );
}

/// A real run that terminates before the final lock verification (here: a failed edge
/// normalization) has an absent lock status — the same state a dry run reports.
/// The report carries the explicit dry-run flag so the two stay distinguishable: the committed
/// security fast-track must still render as adopted, not as a would-be.
#[tokio::test]
async fn a_terminated_real_run_is_not_reported_as_a_dry_run() {
    let TmpRoot { guard: _g, root } = tmp_root();
    std::fs::write(root.join("edge.snapshot"), b"run-start edge state").expect("seed edges");
    std::fs::write(root.join("fail-edge-normalization"), b"").expect("seed the failure marker");
    let ws = workspace_with_layers(
        advisory_fake(root.clone()),
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(advisory_feed());
    let out = ws.upgrade(&opts()).await;

    assert!(
        !out.errors.is_empty(),
        "the failed normalization must be reported"
    );
    let item = out
        .items
        .iter()
        .filter_map(UpgradeRow::change)
        .find(|item| item.name == "a")
        .expect("the fast-tracked adoption");
    assert!(item.applied, "the batch committed before the termination");
    assert!(item.security.as_ref().is_some_and(|s| s.applied));
    assert!(!out.meta.dry_run, "a real run, however it ended");
    assert!(
        out.meta.lock_status.is_none(),
        "terminated before the final verification"
    );
}

/// A top-up that fails is reported once, not once per fixpoint round: the feed that just failed
/// will fail the same way next round, so the executor stops asking about those packages.
///
/// The reconcile shape is what makes this observable — the gate runs again after the reconcile
/// pass, and `t` is still absent from the snapshot each time.
#[tokio::test]
async fn a_failed_top_up_is_reported_once_across_rounds() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut releases = HashMap::new();
    releases.insert(
        "a".to_string(),
        vec![
            rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
            rel(
                "v1.1.0",
                1,
                Some("2026-06-01T00:00:00Z"),
                Some(UpdateKind::Minor),
            ),
        ],
    );
    let t_releases = too_fresh_fix_releases();
    releases.insert("t".to_string(), t_releases.clone());
    let mut locked = HashMap::new();
    locked.insert(
        "a".to_string(),
        rel("v1.0.0", 0, Some("2026-01-01T00:00:00Z"), None),
    );
    locked.insert("t".to_string(), release_named(&t_releases, "v1.0.2"));
    // Reconcilable rather than forced, so the run keeps going after the first gate instead of
    // rolling back and stopping.
    let mut floated = dep("t", "v1.0.2", false);
    floated.graph_floor = Some(Version::new("v1.0.0"));
    let fake = FakeEco {
        fresh_transitive: Some(floated),
        inject_fresh_on_apply: true,
        ..fake(
            root,
            vec![dep("a", "v1.0.0", true)],
            Vec::new(),
            releases,
            locked,
        )
    };

    let feed = Arc::new(FlakyAdvisories {
        advisories: vec![("a".to_string(), ghsa_fixed_by("GHSA-CONF", "v1.1.0"))],
        queries: Mutex::new(0),
    });
    let ws = workspace_with_layers(
        fake,
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(Arc::<FlakyAdvisories>::clone(&feed) as Arc<dyn AdvisorySource>);
    let out = ws.upgrade(&opts()).await;

    let unavailable = out
        .warnings
        .iter()
        .filter(|warning| warning.kind == DiagnosticKind::AdvisorySourceUnavailable)
        .count();
    assert_eq!(unavailable, 1, "warnings: {:?}", out.warnings);
    assert_eq!(
        feed.queries(),
        2,
        "the initial fetch plus one top-up attempt, never one per round"
    );
}

/// An enabled feed with no source wired at all is reported by the mutating commands too, not
/// only by `check`: the run consulted no feed, so it must not look like an ordinary unadvised
/// upgrade.
#[tokio::test]
async fn upgrade_reports_an_enabled_feed_with_no_wired_source() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let ws = workspace_with_layers(
        advisory_fake(root),
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    );
    let out = ws.upgrade(&opts()).await;
    assert!(
        out.warnings
            .iter()
            .any(|warning| warning.kind == DiagnosticKind::AdvisorySourceUnavailable),
        "warnings: {:?}",
        out.warnings
    );
}

/// A re-lock introduces a package the initial fetch never asked about, so the snapshot grows to
/// cover it and the residual gate judges the new pin *advised*.
///
/// Its locked version is a security fix, so the security window applies and the batch stands.
/// Unadvised, that same young pin reads as an ordinary cooldown violation: the gate rolls the
/// upgrade back, and reconciliation then hunts for an older matured release — the very version
/// the fix superseded.
#[tokio::test]
async fn advisory_snapshot_grows_to_cover_a_relock_introduced_fix() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let fixture = || relock_introduces_fresh_transitive(root.clone());
    let feed = || {
        Arc::new(StaticAdvisories {
            advisories: vec![("t".to_string(), ghsa_fixed_by("GHSA-T", "v0.5.0"))],
            stale: false,
            unreachable: false,
        })
    };

    let ws = workspace_with_layers(
        fixture(),
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(feed());
    let out = ws.upgrade(&opts()).await;
    assert!(out.errors.is_empty(), "errors: {:?}", out.errors);
    assert_eq!(
        out.summary.applied, 1,
        "the introduced fix must not gate the batch: {:?}",
        out.items
    );

    // Flag mode annotates but never shortens, so the same graph rolls back — the difference is
    // the security window applied to a package only the re-lock revealed.
    let flag_ws = workspace_with_layers(fixture(), Baseline::default(), advisory_layers(None))
        .with_advisory_source(feed());
    let flag_out = flag_ws.upgrade(&opts()).await;
    assert_eq!(flag_out.summary.applied, 0);
    assert_eq!(
        flag_out
            .items
            .first()
            .and_then(UpgradeRow::change)
            .and_then(|item| item.skipped.as_ref())
            .map(|skipped| skipped.reason),
        Some(SkipReason::TransitiveInCooldown)
    );
}

/// A re-lock can also introduce a package whose source is *not* provably in the ecosystem.
/// Withholding its identity is correct — it must not inherit the public namesake's advisories,
/// so the security window never applies and the young pin gates the batch — but the narrowed
/// coverage must be said out loud, exactly once, not swallowed by the top-up's "nothing
/// queryable" early return.
#[tokio::test]
async fn a_relock_introduced_unproven_package_narrows_coverage_loudly() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let mut eco = relock_introduces_fresh_transitive(root);
    if let Some(dep) = eco.fresh_transitive.as_mut() {
        dep.advisory_identity = None;
    }
    let ws = workspace_with_layers(
        eco,
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(Arc::new(StaticAdvisories {
        advisories: vec![("t".to_string(), ghsa_fixed_by("GHSA-T", "v0.5.0"))],
        stale: false,
        unreachable: false,
    }));
    let out = ws.upgrade(&opts()).await;

    assert_eq!(
        out.summary.applied, 0,
        "an unproven source earns no security window, so the young pin gates the batch: {:?}",
        out.items
    );
    let narrowed: Vec<_> = out
        .warnings
        .iter()
        .filter(|warning| warning.kind == DiagnosticKind::AdvisoryEcosystemUnsupported)
        .collect();
    assert_eq!(
        narrowed.len(),
        1,
        "the narrowing is reported exactly once, not once per gate pass: {:?}",
        out.warnings
    );
    assert!(
        narrowed[0].message.contains("newly resolved"),
        "the report names the re-lock as the origin: {}",
        narrowed[0].message
    );
}

/// The check side of the shorten mode: a freshly locked fix version passes the gate through the
/// security window (and is tallied), where the same pin fails unadvised — "merging a security
/// bump stops failing the next gate run".
#[tokio::test]
async fn advisory_shorten_mode_passes_a_fresh_security_fix_pin_in_check() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let locked_at_fix = || {
        let mut locked = HashMap::new();
        locked.insert(
            "a".to_string(),
            rel("v1.1.0", 1, Some("2026-06-15T00:00:00Z"), None),
        );
        fake(
            root.clone(),
            vec![dep("a", "v1.1.0", true)],
            Vec::new(),
            HashMap::new(),
            locked,
        )
    };

    let unadvised = workspace(locked_at_fix(), Baseline::default())
        .check(&opts())
        .await;
    assert_eq!(unadvised.exit, Exit::Policy, "2d-old pin fails the 7d gate");

    let ws = workspace_with_layers(
        locked_at_fix(),
        Baseline::default(),
        advisory_layers(Some(AdvisoryMode::Shorten)),
    )
    .with_advisory_source(advisory_feed());
    let advised = ws.check(&opts()).await;
    assert_eq!(advised.exit, Exit::Ok, "the fix passes the security window");
    assert_eq!(advised.summary.violations, 0);
    assert_eq!(advised.summary.security_relevant, 1);
}

/// An unreachable feed fails open — `check` still passes and warns — unless the gate insists
/// via `--fail-on-advisory-source`, which makes it an environment error like a registry outage.
#[tokio::test]
async fn advisory_feed_outage_fails_open_unless_the_gate_insists() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let down = || {
        Arc::new(StaticAdvisories {
            advisories: Vec::new(),
            stale: false,
            unreachable: true,
        })
    };

    let ws = workspace_with_layers(
        advisory_fake(root.clone()),
        Baseline::default(),
        advisory_layers(None),
    )
    .with_advisory_source(down());
    let out = ws.check(&opts()).await;
    assert_eq!(out.exit, Exit::Ok, "fail-open: the stricter window stands");
    assert!(
        out.warnings
            .iter()
            .any(|warning| warning.kind == DiagnosticKind::AdvisorySourceUnavailable),
        "the outage must be loud: {:?}",
        out.warnings
    );

    let ws = workspace_with_layers(
        advisory_fake(root.clone()),
        Baseline::default(),
        advisory_layers(None),
    )
    .with_advisory_source(down());
    let out = ws
        .check(&RunOpts {
            advisory_failure: cooldown::app::AdvisoryFailureMode::Error,
            ..opts()
        })
        .await;
    assert_eq!(out.exit, Exit::Environment, "the gate refuses to certify");
}

/// The poisoned-feed bound, end to end through `outdated`: a repo `bypass-floor` lifts only the
/// repo layer's own floor, so a separate org (global) floor still clamps the security window and
/// the fix stays in cooldown.
/// Only a bypass in the org layer itself fast-tracks it.
#[tokio::test]
async fn advisory_bypass_floor_lifts_only_its_own_layers_floor() {
    let TmpRoot { guard: _g, root } = tmp_root();
    let floor_layer = |origin: Origin, bypass: bool| {
        let mut layer = PolicyLayer::new(origin);
        let mut rule = cooldown_core::Rule::new(cooldown_core::Selector::Default);
        rule.floor = Some(jiff::SignedDuration::from_hours(24 * 7));
        layer.rules.push(rule);
        if bypass {
            layer.advisories = Some(AdvisoryPolicy {
                bypass_floor: Some(true),
                ..AdvisoryPolicy::default()
            });
        }
        layer
    };
    let status_of = |layers: Vec<PolicyLayer>| {
        let root = root.clone();
        async move {
            let ws = workspace_with_layers(advisory_fake(root), Baseline::default(), layers)
                .with_advisory_source(advisory_feed());
            let out = ws.outdated(&opts()).await;
            out.items
                .iter()
                .find(|item| item.name == "a")
                .map(|item| item.status)
                .expect("the dep-a row")
        }
    };

    // A repo bypass beside the repo `[advisories]` table cannot lift the global floor.
    let mut repo = advisory_layer(Some(AdvisoryMode::Shorten));
    repo.advisories = repo.advisories.map(|advisories| AdvisoryPolicy {
        bypass_floor: Some(true),
        ..advisories
    });
    let clamped = status_of(vec![
        cooldown_core::config::builtin_default_layer(),
        floor_layer(Origin::Global, false),
        repo,
    ])
    .await;
    assert_eq!(
        clamped,
        OutdatedStatus::InCooldown,
        "the org floor survives a repo bypass"
    );

    // Declared in the floor's own layer, the same floor is lifted for the security window.
    let lifted = status_of(vec![
        cooldown_core::config::builtin_default_layer(),
        floor_layer(Origin::Global, true),
        advisory_layer(Some(AdvisoryMode::Shorten)),
    ])
    .await;
    assert_eq!(lifted, OutdatedStatus::Adoptable);
}
