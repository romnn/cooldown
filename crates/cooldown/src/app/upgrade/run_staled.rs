//! Locks a mutating run stales itself.
//!
//! Projects of one tool can resolve against each other's manifests: a standalone cargo project
//! (a nested workspace, a cargo-fuzz crate) that path-depends on a member of the root workspace
//! reads the root's `[workspace.dependencies]`.
//! When one project's pass rewrites such a manifest, the other project's lock goes stale, and
//! evaluating it would fail on a condition the run caused.
//!
//! So a source-mutating run records which locks were current before its first project ran.
//! A recorded lock found stale at its project's turn was staled by the run: it is refreshed, and
//! the project is gated with a `fix` pass before the requested one, because the upgrade executor
//! accepts every violation it finds at its start as baseline and would otherwise wave through
//! whatever too-fresh release the refresh resolved.
//! A recorded lock a later project stales after its own turn is caught by a re-probe once the
//! lanes finish, and its project runs again the same way.
//! A lock that was already stale when the run began keeps the ordinary stale-lock handling.
//!
//! An edit can also leave a lock unresolvable rather than stale: a raised floor in a shared path
//! crate that another locked dependent's requirement also binds makes the resolver fail before it
//! ever reports the lock as out of date.
//! The run therefore also snapshots the inputs each current lock resolves against, and a lock
//! whose probe fails after one of those inputs changed gets the adapter's conflicted refresh,
//! which releases only the locked packages the conflict names, before the same gate.
//!
//! The refresh is a step of the lock's trail: its writing commands run through a state of the
//! lock captured under the refresh's own lease, so the run's report measures the project's moves
//! from the lock the user had (see [`lock_report`](super::lock_report)).
//!
//! A refresh can also lift a package above its configured `max-major`, which no `fix` pass
//! reverses.
//! So the run records, for each tracked project with a configured `max-major`, which locked
//! versions were already outside their ceiling, and a refresh that adds one fails its project.

use super::UpgradeAccum;
use super::executor::{PlanMode, unauthorized_crossings, violation_identity};
use super::lock_report::{LockTrail, ProjectLock, TrailBreak};
use crate::app::dependent_locks::ObservedLocks;
use crate::app::lanes::{LaneAccess, OwnedRun};
use crate::app::workspace::LockRefreshKind;
use crate::app::{
    FetchedRelease, ProjectCtx, ProjectProgress, RunOpts, Workspace, diag_from_error,
    stale_evaluation_skipped,
};
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{
    BaselineViolation, CoreError, DepScope, Dependency, Diagnostic, DiagnosticKind, LockReporting,
    LockStatus, LockVerifyReport, ProjectInputSnapshot, ProjectMutationJournal,
    ProjectMutationState, StartingLock, ToolId, ToolRead, ToolWrite, exceeds_max_major,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// A project's identity across the run: one tool never detects two projects at one root.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ProjectKey {
    tool: ToolId,
    root: Utf8PathBuf,
}

impl ProjectKey {
    fn of(pctx: &ProjectCtx) -> Self {
        ProjectKey {
            tool: pctx.tool,
            root: pctx.project.root.clone(),
        }
    }
}

/// What a tracked project's lock held outside its configured `max-major` ceilings when the run
/// began.
#[derive(Debug, Clone, Default)]
enum CeilingEvidence {
    /// No policy layer of the project configures a `max-major`.
    #[default]
    NotConfigured,
    /// Every locked version outside its package's ceiling, extended by the versions the
    /// project's own passes authorized since.
    Captured(HashSet<BaselineViolation>),
    /// The locked versions could not be judged, for the recorded reason.
    Unavailable {
        kind: DiagnosticKind,
        detail: String,
    },
}

/// A lock that was current when the run began.
#[derive(Debug, Clone, Default)]
struct TrackedLock {
    /// The inputs the lock resolved against.
    inputs: ProjectInputSnapshot,
    /// The project's own member manifests among the inputs, relative to the project root.
    members: Vec<Utf8PathBuf>,
    ceilings: CeilingEvidence,
    /// Whether a pass of the project failed: the run has already reported it, and running it
    /// again would only repeat the failure, so its lock is only probed for the run's lock status.
    failed: bool,
}

/// The projects whose lock was current when the run began and whose staleness the run therefore
/// owns, each with the inputs its lock resolved against then.
#[derive(Clone, Default)]
pub(super) struct CurrentAtStart {
    projects: HashMap<ProjectKey, TrackedLock>,
    /// The locks no edit of the run may break, which a dry run judges its trials by too.
    pub(super) observed: ObservedLocks,
}

impl CurrentAtStart {
    pub(super) fn contains(&self, pctx: &ProjectCtx) -> bool {
        self.projects.contains_key(&ProjectKey::of(pctx))
    }

    /// Whether an input `pctx`'s lock resolved against when the run began has changed since, which
    /// makes the run's own edits the explanation for a lock that stopped resolving.
    fn inputs_changed(&self, pctx: &ProjectCtx) -> bool {
        self.projects
            .get(&ProjectKey::of(pctx))
            .is_some_and(|tracked| match tracked.inputs.changed() {
                Ok(changed) => changed,
                Err(err) => {
                    tracing::debug!(%err, project = %pctx.rel_path, "lock inputs unreadable");
                    false
                }
            })
    }

    /// The inputs inside `repo_root` that `pctx`'s lock resolved against when the run began and
    /// that have changed since, relative to `repo_root`.
    fn changed_inputs(&self, pctx: &ProjectCtx, repo_root: &Utf8Path) -> Vec<String> {
        let Some(tracked) = self.projects.get(&ProjectKey::of(pctx)) else {
            return Vec::new();
        };
        match tracked.inputs.changed_paths() {
            Ok(paths) => paths
                .into_iter()
                .filter_map(|path| crate::report_path::relative_report_path(path, repo_root))
                .map(Utf8PathBuf::into_string)
                .collect(),
            Err(err) => {
                tracing::debug!(%err, project = %pctx.rel_path, "lock inputs unreadable");
                Vec::new()
            }
        }
    }

    /// The manifests of `pctx`'s own members among the inputs its lock resolved against when the
    /// run began, relative to the project root.
    fn own_inputs(&self, pctx: &ProjectCtx) -> Vec<Utf8PathBuf> {
        self.projects
            .get(&ProjectKey::of(pctx))
            .map(|tracked| tracked.members.clone())
            .unwrap_or_default()
    }

    /// How many tracked projects may run again: those whose pass has not failed.
    pub(super) fn runnable(&self) -> usize {
        self.projects
            .values()
            .filter(|tracked| !tracked.failed)
            .count()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.projects.is_empty()
    }

    /// Marks a project whose pass failed as [`TrackedLock::failed`].
    ///
    /// A pass that succeeded may have authorized versions outside a configured `max-major`, so a
    /// later refresh of the project's lock may keep those too.
    pub(super) fn settle(&mut self, pctx: &ProjectCtx, acc: &UpgradeAccum) {
        let Some(tracked) = self.projects.get_mut(&ProjectKey::of(pctx)) else {
            return;
        };
        if !acc.errors.is_empty() {
            tracked.failed = true;
        } else if let CeilingEvidence::Captured(allowed) = &mut tracked.ceilings {
            allowed.extend(acc.allowed_crossings.iter().cloned());
        }
    }

    /// Whether a pass of `pctx` failed ([`TrackedLock::failed`]).
    fn failed(&self, pctx: &ProjectCtx) -> bool {
        self.projects
            .get(&ProjectKey::of(pctx))
            .is_some_and(|tracked| tracked.failed)
    }
}

/// What probing a project's lock established.
enum LockProbe {
    /// The probe ran and reported the lock's state.
    Report(LockVerifyReport),
    /// The package manager refused to resolve the lock.
    Refused,
    /// The probe could not run, so nothing is known.
    Unknown,
}

/// The lock `writer` keeps for `pctx`, as the report spells a path, or the project's lock in
/// words for a writer that keeps none.
pub(in crate::app) fn lock_report_path(pctx: &ProjectCtx, writer: &dyn ToolWrite) -> String {
    let lock = match writer.lock_reporting() {
        LockReporting::Paired { lock } | LockReporting::Unpaired { lock } => lock,
        LockReporting::NoLock => return format!("the lock in {}", pctx.rel_path),
    };
    if pctx.rel_path.as_str() == "." {
        lock.to_string()
    } else {
        format!("{}/{lock}", pctx.rel_path)
    }
}

/// How a tracked project's lock went bad during the run, and so which refresh it needs.
fn run_staling(
    probe: &LockProbe,
    tracked: &CurrentAtStart,
    pctx: &ProjectCtx,
) -> Option<LockRefreshKind> {
    match probe {
        LockProbe::Report(report) if report.status == LockStatus::Stale => {
            Some(LockRefreshKind::Stale)
        }
        LockProbe::Refused if tracked.inputs_changed(pctx) => Some(LockRefreshKind::Conflicted),
        LockProbe::Report(_) | LockProbe::Refused | LockProbe::Unknown => None,
    }
}

/// What a tracked project's turn found its lock in.
pub(super) enum TurnLock {
    /// The lock is as the run found it (or its state could not be probed); the project runs as
    /// usual.
    Unchanged,
    /// The run staled the lock and it was refreshed; the project needs the gate pass.
    Refreshed,
    /// The refresh failed, and the failure is recorded; the project is not evaluated.
    Failed,
}

/// A project's accumulator, labeled with the project, as a lane hands it back.
pub(super) struct ProjectPass {
    pub(super) pctx: ProjectCtx,
    pub(super) acc: UpgradeAccum,
}

/// One pass of `pctx` as a lane's task drives it, starting from the `earlier` evidence of its
/// lock.
pub(super) fn run_pass(
    run: &Arc<OwnedRun>,
    pctx: &ProjectCtx,
    mode: PlanMode,
    tracked: &Arc<CurrentAtStart>,
    earlier: Option<ProjectLock>,
) -> impl Future<Output = ProjectPass> + Send + use<> {
    let (run, pctx, tracked) = (Arc::clone(run), pctx.clone(), Arc::clone(tracked));
    async move {
        let OwnedRun { workspace, opts } = &*run;
        let acc = workspace
            .run_plan_project(&pctx, opts, mode, &tracked, earlier)
            .await;
        ProjectPass { pctx, acc }
    }
}

/// A tracked project the re-probe found stale, with the probe's detail.
struct StaledProject {
    pctx: ProjectCtx,
    detail: String,
}

/// Whether a failed lock probe is the package manager's own refusal to resolve the lock, as
/// opposed to a probe that could not run or reach what it needed.
fn resolver_refusal(err: &CoreError) -> bool {
    matches!(err, CoreError::Tool { .. })
        && !err.is_local_environment_failure()
        && !err.is_transient()
}

/// The tools with at least two projects among `tools`: a lone project cannot be staled by
/// another one.
fn tools_with_several_projects(tools: impl Iterator<Item = ToolId>) -> HashSet<ToolId> {
    let mut counts: HashMap<ToolId, usize> = HashMap::new();
    for tool in tools {
        *counts.entry(tool).or_default() += 1;
    }
    counts
        .into_iter()
        .filter(|&(_, count)| count > 1)
        .map(|(tool, _)| tool)
        .collect()
}

/// The pass that gates what a refresh resolved before the requested `mode` runs, or `None` when
/// `mode` already is a `fix`, which gates the whole graph itself.
///
/// It keeps the run's transitive mode and leaves exact pins alone, since the refresh never
/// rewrites a pin and `--downgrade-pinned` is a `fix` flag.
pub(super) fn refresh_gate(mode: PlanMode) -> Option<PlanMode> {
    match mode {
        PlanMode::Fix { .. } => None,
        PlanMode::Upgrade { transitive } => Some(PlanMode::Fix {
            transitive,
            downgrade_pinned: false,
        }),
    }
}

impl Workspace {
    pub(crate) async fn observe_locks(&self, opts: &RunOpts) -> (ObservedLocks, Vec<Diagnostic>) {
        let (start, warnings) = self.read_starting_locks(opts, HashSet::new()).await;
        (start.observed, warnings)
    }

    /// Only a source mutation can stale another in-scope lock that the tool can refresh.
    pub(super) async fn locks_current_at_start(
        &self,
        opts: &RunOpts,
    ) -> (CurrentAtStart, Vec<Diagnostic>) {
        let mut track = HashSet::new();
        if opts.mutates_source() {
            let shared =
                tools_with_several_projects(self.scoped_projects(opts).map(|pctx| pctx.tool));
            for pctx in self.scoped_projects(opts) {
                if shared.contains(&pctx.tool)
                    && self
                        .mutator(pctx.tool)
                        .is_some_and(ToolWrite::supports_lock_refresh)
                {
                    track.insert(ProjectKey::of(pctx));
                }
            }
        }
        if !track.is_empty() {
            opts.progress.phase("checking which locks are current");
        }
        self.read_starting_locks(opts, track).await
    }

    /// A lock outside the selection can still veto an edit, even in a dry run.
    /// Read the union once before any lane writes, under each project's shared lease.
    async fn read_starting_locks(
        &self,
        opts: &RunOpts,
        track: HashSet<ProjectKey>,
    ) -> (CurrentAtStart, Vec<Diagnostic>) {
        let in_scope: HashSet<_> = self.scoped_projects(opts).map(|pctx| pctx.tool).collect();
        let several = tools_with_several_projects(self.projects().iter().map(|pctx| pctx.tool));
        let eligible = self.projects().iter().filter(|pctx| {
            track.contains(&ProjectKey::of(pctx))
                || (in_scope.contains(&pctx.tool)
                    && several.contains(&pctx.tool)
                    && self
                        .adapter(pctx.tool)
                        .is_some_and(ToolRead::locks_read_other_projects))
        });
        let run = self.owned_run(opts);
        let reads = self
            .lanes_over(eligible, opts, LaneAccess::Shared)
            .run(|pctx| {
                let tracked = track.contains(&ProjectKey::of(pctx));
                let (run, pctx) = (Arc::clone(&run), pctx.clone());
                async move {
                    let OwnedRun { workspace, opts } = &*run;
                    let reader = workspace.adapter(pctx.tool)?;
                    let read = match workspace.project_read_guard(&pctx).await {
                        Ok(_guard) => reader.lock_at_start(&pctx.project).await,
                        Err(err) => Err(err),
                    };
                    let StartingLock { current, observed } = read.unwrap_or_else(|err| {
                        tracing::debug!(%err, project = %pctx.rel_path, "lock probe failed");
                        StartingLock {
                            current: None,
                            observed: Err(err),
                        }
                    });
                    let lock = if let Some(inputs) = current.filter(|_| tracked) {
                        Some(workspace.track_lock(&pctx, opts, inputs).await)
                    } else {
                        None
                    };
                    let observation = if reader.locks_read_other_projects() {
                        observed
                    } else {
                        Ok(None)
                    };
                    Some((pctx, lock, observation))
                }
            })
            .await;
        let mut projects = HashMap::new();
        let mut observations = Vec::new();
        for (pctx, tracked, observed) in reads.into_iter().flatten() {
            if let Some(lock) = tracked {
                projects.insert(ProjectKey::of(&pctx), lock);
            }
            observations.push((pctx, observed));
        }
        let (observed, warnings) = self.observed_locks(observations.into_iter());
        (CurrentAtStart { projects, observed }, warnings)
    }

    async fn track_lock(
        &self,
        pctx: &ProjectCtx,
        opts: &RunOpts,
        lock: cooldown_core::LockInputs,
    ) -> TrackedLock {
        // Missing input evidence still leaves a current lock eligible for stale-lock refresh.
        let (inputs, members) = ProjectInputSnapshot::capture(&lock.paths)
            .map(|inputs| (inputs, lock.members))
            .inspect_err(
                |err| tracing::debug!(%err, project = %pctx.rel_path, "lock inputs not captured"),
            )
            .unwrap_or_default();
        TrackedLock {
            inputs,
            members,
            ceilings: self.ceiling_evidence(pctx, opts, lock.dependencies).await,
            failed: false,
        }
    }

    /// Probes whether `pctx`'s lock is current under a shared lease.
    async fn probe_lock(&self, pctx: &ProjectCtx) -> LockProbe {
        let Some(reader) = self.adapter(pctx.tool) else {
            return LockProbe::Unknown;
        };
        let _guard = match self.project_read_guard(pctx).await {
            Ok(guard) => guard,
            Err(err) => {
                tracing::debug!(%err, project = %pctx.rel_path, "lock probe skipped");
                return LockProbe::Unknown;
            }
        };
        match reader.verify_lock_current(&pctx.project).await {
            Ok(report) => LockProbe::Report(report),
            Err(err) => {
                tracing::debug!(%err, project = %pctx.rel_path, "lock probe failed");
                if resolver_refusal(&err) {
                    LockProbe::Refused
                } else {
                    LockProbe::Unknown
                }
            }
        }
    }

    /// What `pctx`'s lock holds outside its configured `max-major` ceilings now.
    async fn ceiling_evidence(
        &self,
        pctx: &ProjectCtx,
        opts: &RunOpts,
        dependencies: Option<Vec<Dependency>>,
    ) -> CeilingEvidence {
        let configured = pctx
            .policy
            .layers
            .iter()
            .flat_map(|layer| &layer.rules)
            .any(|rule| rule.max_major.is_some());
        if !configured {
            return CeilingEvidence::NotConfigured;
        }
        match self
            .locked_ceiling_crossings(pctx, opts, dependencies)
            .await
        {
            Ok(crossings) => CeilingEvidence::Captured(crossings),
            Err(err) => CeilingEvidence::Unavailable {
                kind: err.diagnostic_kind(),
                detail: cooldown_core::redact::url_secrets(&err.to_string()),
            },
        }
    }

    /// Every version `pctx`'s lock holds outside its package's configured `max-major`, judged
    /// over the whole graph like the upgrade executor's residual gate.
    async fn locked_ceiling_crossings(
        &self,
        pctx: &ProjectCtx,
        opts: &RunOpts,
        dependencies: Option<Vec<Dependency>>,
    ) -> cooldown_core::Result<HashSet<BaselineViolation>> {
        let reader = self
            .adapter(pctx.tool)
            .ok_or_else(|| CoreError::System(format!("no adapter for {}", pctx.tool.as_str())))?;
        let deps = if let Some(deps) = dependencies {
            deps
        } else {
            let _guard = self.project_read_guard(pctx).await?;
            reader.dependencies(&pctx.project, DepScope::Graph).await?
        };
        let rctx = Workspace::resolve_ctx(pctx, opts);
        let fctx = Workspace::fetch_context(pctx, opts);
        let fetched = self
            .fetch_locked_releases(
                reader,
                deps,
                &fctx,
                &ProjectProgress::default(),
                opts.fanout(),
            )
            .await;
        let mut crossings = HashSet::new();
        for FetchedRelease { dependency, result } in fetched {
            if exceeds_max_major(&dependency, &result?, &pctx.policy.layers, &rctx) {
                crossings.insert(BaselineViolation {
                    package: dependency.package,
                    version: dependency.current,
                });
            }
        }
        Ok(crossings)
    }

    /// Whether a refresh of `pctx`'s lock kept every package within its configured `max-major`,
    /// recording the error into `acc` when it did not or when that cannot be shown.
    ///
    /// The refreshed lock stays: restoring it would leave a lock the run staled, and the change
    /// that forced the refresh has already been committed in another project.
    pub(super) async fn refresh_kept_ceilings(
        &self,
        pctx: &ProjectCtx,
        opts: &RunOpts,
        tracked: &CurrentAtStart,
        acc: &mut UpgradeAccum,
    ) -> bool {
        let Some(start) = tracked.projects.get(&ProjectKey::of(pctx)) else {
            return true;
        };
        let root = &pctx.project.root;
        let (kind, message) = match &start.ceilings {
            CeilingEvidence::NotConfigured => return true,
            CeilingEvidence::Unavailable { kind, detail } => (
                *kind,
                format!(
                    "the lock in {root} was refreshed because another project in this run changed a manifest it resolves against, but its versions could not be checked against the configured max-major when the run began ({detail}); the project was not evaluated"
                ),
            ),
            CeilingEvidence::Captured(before) => {
                match self.locked_ceiling_crossings(pctx, opts, None).await {
                    Ok(after) => {
                        let crossed = unauthorized_crossings(&after, before);
                        if crossed.is_empty() {
                            return true;
                        }
                        let crossed: Vec<String> = crossed.iter().map(violation_identity).collect();
                        (
                            DiagnosticKind::Held,
                            format!(
                                "refreshing the lock in {root}, which another project in this run staled, moved {} outside the configured max-major; raise it in cooldown.toml or revert the other project's change; the project was not evaluated",
                                crossed.join(", ")
                            ),
                        )
                    }
                    Err(err) => (
                        err.diagnostic_kind(),
                        format!(
                            "the refreshed lock in {root} could not be checked against the configured max-major ({}); the project was not evaluated",
                            cooldown_core::redact::url_secrets(&err.to_string())
                        ),
                    ),
                }
            }
        };
        acc.errors.push(
            Diagnostic::new(kind, message)
                .with_tool(pctx.tool.as_str())
                .with_project(pctx.rel_path.as_str())
                .with_path(pctx.manifest_report_path()),
        );
        false
    }

    /// Refreshes a tracked project's lock if another project in the run staled it, recording
    /// the refresh as a warning, or its failure, into `acc`.
    pub(super) async fn refresh_run_staled_lock(
        &self,
        pctx: &ProjectCtx,
        opts: &RunOpts,
        writer: &dyn ToolWrite,
        progress: &ProjectProgress,
        tracked: &CurrentAtStart,
        acc: &mut UpgradeAccum,
    ) -> TurnLock {
        progress.phase("checking lock state");
        let probe = self.probe_lock(pctx).await;
        let Some(kind) = run_staling(&probe, tracked, pctx) else {
            return TurnLock::Unchanged;
        };
        let project_diag = |diagnostic: Diagnostic| {
            diagnostic
                .with_tool(pctx.tool.as_str())
                .with_project(pctx.rel_path.as_str())
                .with_path(pctx.manifest_report_path())
        };
        // A refresh that fails names the lock and the inputs that changed under it; a refresh
        // writes only the lock, which is no such input.
        let failed_refresh = |mut diagnostic: Diagnostic| {
            let lock = lock_report_path(pctx, writer);
            let changed = tracked.changed_inputs(pctx, self.repo_root());
            let inputs = if changed.is_empty() {
                String::new()
            } else {
                format!(" after {} changed during the run", changed.join(", "))
            };
            diagnostic.message = format!(
                "{lock} could not be refreshed{inputs}: {}",
                diagnostic.message
            );
            diagnostic
        };
        let lease = match self.refresh_lease(pctx, writer, progress).await {
            Ok(lease) => lease,
            Err(err) => {
                // The lock was not refreshed, and what it holds now is not known.
                acc.lock_statuses
                    .insert(super::lock_key(pctx), LockStatus::Unknown);
                acc.errors.push(failed_refresh(
                    diag_from_error(&err, pctx.tool, pctx.rel_path.as_str(), None)
                        .with_path(pctx.manifest_report_path()),
                ));
                return TurnLock::Failed;
            }
        };
        let report = refresh_step(writer, pctx, kind, tracked.own_inputs(pctx), acc).await;
        // The pass that follows takes the lease again, and a same-process conflict on it fails
        // at once, so the refresh gives it up first.
        drop(lease.guard);
        acc.warnings.extend(lease.warnings);
        match report {
            Ok(Some(report)) if report.status == LockStatus::Current => {
                let staled = match kind {
                    LockRefreshKind::Stale => "went stale",
                    LockRefreshKind::Conflicted => "stopped resolving",
                };
                acc.warnings.push(project_diag(Diagnostic::new(
                    DiagnosticKind::StaleLock,
                    format!(
                        "the lock in {} {staled} because another project in this run changed a manifest it resolves against; it was refreshed ({}) and the result gated before the project was evaluated",
                        pctx.project.root,
                        cooldown_core::redact::url_secrets(&report.detail)
                    ),
                )));
                TurnLock::Refreshed
            }
            Ok(Some(report)) => {
                acc.lock_statuses
                    .insert(super::lock_key(pctx), report.status);
                let diagnostic = failed_refresh(project_diag(Diagnostic::new(
                    DiagnosticKind::StaleLock,
                    cooldown_core::redact::url_secrets(&report.detail),
                )));
                if opts.allow_stale_lock {
                    acc.warnings.push(stale_evaluation_skipped(diagnostic));
                } else {
                    acc.errors.push(diagnostic);
                }
                TurnLock::Failed
            }
            Ok(None) => TurnLock::Unchanged,
            Err(err) => {
                // The probe found the lock stale or unresolvable, and the refresh left it so.
                acc.lock_statuses
                    .insert(super::lock_key(pctx), LockStatus::Stale);
                acc.errors.push(failed_refresh(
                    diag_from_error(&err, pctx.tool, pctx.rel_path.as_str(), None)
                        .with_path(pctx.manifest_report_path()),
                ));
                TurnLock::Failed
            }
        }
    }

    /// Runs again every tracked project a later project staled after its own turn, until none
    /// is stale, folding each pass into `acc` after the passes already there.
    ///
    /// A re-run can stale another tracked project in turn (two standalone projects that
    /// path-depend on each other's workspaces), so the rounds repeat.
    /// Each round re-runs only the projects the previous round's passes staled, so unless the
    /// staling forms a cycle, a chain of rounds visits each tracked project at most once and as
    /// many rounds as there are tracked projects settle it.
    /// A lock still stale after them is caught in a cycle and is reported rather than chased
    /// forever.
    pub(super) async fn rerun_staled_projects(
        &self,
        opts: &RunOpts,
        mode: PlanMode,
        mut tracked: Arc<CurrentAtStart>,
        acc: &mut UpgradeAccum,
    ) {
        let run = self.owned_run(opts);
        let rounds = tracked.runnable();
        for round in 0..=rounds {
            // A signal ends the run, so no further lock is probed or refreshed.
            if cooldown_core::interrupt::requested() {
                return;
            }
            self.observe_failed_locks(opts, &tracked, acc).await;
            let staled = self.staled_tracked_projects(opts, &tracked).await;
            if staled.is_empty() {
                return;
            }
            if round == rounds {
                for StaledProject { pctx, detail } in staled {
                    acc.lock_statuses
                        .insert(super::lock_key(&pctx), LockStatus::Stale);
                    let diagnostic = Diagnostic::new(
                        DiagnosticKind::StaleLock,
                        format!(
                            "{}: the lock was still stale after {rounds} rounds of re-runs, because projects in this run kept changing manifests it resolves against",
                            cooldown_core::redact::url_secrets(&detail)
                        ),
                    )
                    .with_tool(pctx.tool.as_str())
                    .with_project(pctx.rel_path.as_str())
                    .with_path(pctx.manifest_report_path());
                    if opts.allow_stale_lock {
                        acc.warnings.push(diagnostic);
                    } else {
                        acc.errors.push(diagnostic);
                    }
                }
                return;
            }
            // Each rerun carries its project's whole lock evidence on from where the run left it.
            let locks = &mut acc.locks;
            let passes = self
                .lanes_over(
                    staled.iter().map(|project| &project.pctx),
                    opts,
                    LaneAccess::for_mutation(opts),
                )
                .run(|pctx| {
                    let index = locks.iter().position(|lock| lock.is_of(pctx));
                    let earlier = index.map(|index| locks.swap_remove(index));
                    run_pass(&run, pctx, mode, &tracked, earlier)
                })
                .await;
            for ProjectPass { pctx, acc: pass } in passes {
                Arc::make_mut(&mut tracked).settle(&pctx, &pass);
                super::merge_rerun(acc, &pctx, pass);
            }
        }
    }

    /// Records what the lock of each tracked project whose pass failed holds now: such a project
    /// is not run again, but a later project's edit can change what its lock resolves to, and the
    /// last probe of it decides its lock status.
    async fn observe_failed_locks(
        &self,
        opts: &RunOpts,
        tracked: &CurrentAtStart,
        acc: &mut UpgradeAccum,
    ) {
        let run = self.owned_run(opts);
        let observed = self
            .lanes_over(
                self.scoped_projects(opts)
                    .filter(|pctx| tracked.failed(pctx)),
                opts,
                LaneAccess::Shared,
            )
            .run(|pctx| {
                let (run, pctx) = (Arc::clone(&run), pctx.clone());
                async move {
                    let status = match run.workspace.probe_lock(&pctx).await {
                        LockProbe::Report(report) => report.status,
                        LockProbe::Refused => LockStatus::Stale,
                        LockProbe::Unknown => LockStatus::Unknown,
                    };
                    (super::lock_key(&pctx), status)
                }
            })
            .await;
        acc.lock_statuses.extend(observed);
    }

    /// The tracked projects whose pass has not failed and whose lock is stale now, in scoped
    /// order.
    async fn staled_tracked_projects(
        &self,
        opts: &RunOpts,
        tracked: &Arc<CurrentAtStart>,
    ) -> Vec<StaledProject> {
        if tracked.is_empty() {
            return Vec::new();
        }
        let run = self.owned_run(opts);
        let probed = self
            .lanes_over(
                self.scoped_projects(opts)
                    .filter(|pctx| tracked.contains(pctx) && !tracked.failed(pctx)),
                opts,
                LaneAccess::Shared,
            )
            .run(|pctx| {
                let (run, pctx) = (Arc::clone(&run), pctx.clone());
                let tracked = Arc::clone(tracked);
                async move {
                    let probe = run.workspace.probe_lock(&pctx).await;
                    run_staling(&probe, &tracked, &pctx)?;
                    let detail = match probe {
                        LockProbe::Report(report) => report.detail,
                        LockProbe::Refused | LockProbe::Unknown => format!(
                            "the lock in {} no longer resolves against the manifests this run changed",
                            pctx.project.root
                        ),
                    };
                    Some(StaledProject { pctx, detail })
                }
            })
            .await;
        probed.into_iter().flatten().collect()
    }
}

/// Runs the refresh `kind` asks `writer` for on `pctx`'s project as a step of its lock's trail,
/// recording the step's evidence into `acc` for a lock the writer pairs.
///
/// The refresh runs its writing commands through a state of the lock captured under its own
/// lease, after recovery, so the step holds exactly the writes those commands made, whether the
/// refresh succeeds or not; a read-only check or a failed precondition writes nothing it may
/// claim.
/// The trail's first image is the refresh's, so it also holds the project's `own_inputs`, its
/// members' manifests, read under the same lease, which a member's declarations pair by.
async fn refresh_step(
    writer: &dyn ToolWrite,
    pctx: &ProjectCtx,
    kind: LockRefreshKind,
    own_inputs: Vec<Utf8PathBuf>,
    acc: &mut UpgradeAccum,
) -> cooldown_core::Result<Option<LockVerifyReport>> {
    let paired = match writer.lock_reporting() {
        LockReporting::Paired { lock } => Some(lock),
        LockReporting::Unpaired { .. } | LockReporting::NoLock => None,
    };
    let captured = paired.map(|lock| {
        ProjectMutationJournal::capture(&pctx.project.root, [lock]).and_then(|journal| {
            let state = journal.state_for(&journal)?;
            Ok((journal, state))
        })
    });
    let root = Some(pctx.project.root.as_path());
    match (paired, captured) {
        (Some(lock), Some(Ok((journal, mut state)))) => {
            let trail = LockTrail::capture(journal.files(), &pctx.project.root, own_inputs, lock);
            let report = refresh(writer, pctx, kind, Some(&mut state)).await;
            if let Some(trail) = trail {
                let mut step = ProjectLock::of_trail(pctx, lock, trail, root);
                step.left(state.files());
                acc.record_lock(step);
            }
            report
        }
        (Some(lock), Some(Err(_))) => {
            let unread = LockTrail::Broken(TrailBreak::Unreadable);
            acc.record_lock(ProjectLock::of_trail(pctx, lock, unread, root));
            refresh(writer, pctx, kind, None).await
        }
        _ => refresh(writer, pctx, kind, None).await,
    }
}

/// Runs the refresh `kind` asks `writer` for on `pctx`'s project, its writes tracked in `state`.
async fn refresh(
    writer: &dyn ToolWrite,
    pctx: &ProjectCtx,
    kind: LockRefreshKind,
    state: Option<&mut ProjectMutationState>,
) -> cooldown_core::Result<Option<LockVerifyReport>> {
    match kind {
        LockRefreshKind::Stale => writer.refresh_lock(&pctx.project, state).await,
        LockRefreshKind::Conflicted => writer.refresh_conflicted_lock(&pctx.project, state).await,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CeilingEvidence, CurrentAtStart, PlanMode, ProjectKey, TrackedLock, refresh_gate,
        tools_with_several_projects,
    };
    use crate::app::TransitiveGate;
    use crate::app::dependent_locks::ObservedLocks;
    use crate::app::upgrade::UpgradeAccum;
    use crate::app::workspace::tests::project_ctx;
    use camino::Utf8PathBuf;
    use color_eyre::eyre;
    use cooldown_core::{
        BaselineViolation, Diagnostic, DiagnosticKind, PackageId, ProjectInputSnapshot, ToolId,
        Version,
    };
    use std::collections::{HashMap, HashSet};
    use strum::IntoEnumIterator as _;

    const CARGO: ToolId = ToolId("cargo");
    const GO: ToolId = ToolId("go");
    const UV: ToolId = ToolId("uv");

    /// Only a tool with a second project can have a lock staled by another project of the run.
    #[test]
    fn only_tools_with_several_projects_are_tracked() {
        let shared = tools_with_several_projects([CARGO, GO, CARGO, UV, CARGO].into_iter());

        assert_eq!(shared, HashSet::from([CARGO]));
        assert!(tools_with_several_projects(std::iter::empty()).is_empty());
    }

    /// An upgrade is preceded by a `fix` pass under the same transitive mode that leaves pins
    /// alone; a `fix` needs no extra pass, since it gates the whole graph itself.
    #[test]
    fn a_refresh_is_gated_by_a_fix_pass_unless_the_run_is_a_fix() {
        for transitive in TransitiveGate::iter() {
            let gate = refresh_gate(PlanMode::Upgrade { transitive });
            assert!(
                matches!(
                    gate,
                    Some(PlanMode::Fix {
                        transitive: gated,
                        downgrade_pinned: false,
                    }) if gated == transitive
                ),
                "an upgrade under {transitive:?} is gated by a fix under the same mode"
            );
        }
        assert!(
            refresh_gate(PlanMode::Fix {
                transitive: TransitiveGate::Enforce,
                downgrade_pinned: true,
            })
            .is_none()
        );
    }

    /// A project whose pass failed is only observed from then on; one that passed stays tracked
    /// to run again.
    #[test]
    fn a_failed_pass_leaves_its_project_only_observed() {
        let project = project_ctx(CARGO, "/repo/fuzz");
        let mut tracked = CurrentAtStart {
            observed: ObservedLocks::default(),
            projects: HashMap::from([(ProjectKey::of(&project), TrackedLock::default())]),
        };

        tracked.settle(&project, &UpgradeAccum::default());
        assert!(tracked.contains(&project));

        let failed = UpgradeAccum {
            errors: vec![Diagnostic::new(DiagnosticKind::StaleLock, "stale")],
            ..UpgradeAccum::default()
        };
        assert!(!tracked.failed(&project));
        tracked.settle(&project, &failed);
        assert!(tracked.contains(&project));
        assert!(tracked.failed(&project));
    }

    /// A pass that succeeded hands the versions it authorized outside a `max-major` to the
    /// project's tracked set, so a later refresh may keep them.
    #[test]
    fn a_settled_pass_extends_the_authorized_crossings() {
        let project = project_ctx(CARGO, "/repo/fuzz");
        let grandfathered = BaselineViolation {
            package: PackageId::new(CARGO, "itoa", None),
            version: Version::new("1.0.0"),
        };
        let continued = BaselineViolation {
            version: Version::new("1.0.1"),
            ..grandfathered.clone()
        };
        let mut tracked = CurrentAtStart {
            observed: ObservedLocks::default(),
            projects: HashMap::from([(
                ProjectKey::of(&project),
                TrackedLock {
                    ceilings: CeilingEvidence::Captured(HashSet::from([grandfathered.clone()])),
                    ..TrackedLock::default()
                },
            )]),
        };

        tracked.settle(
            &project,
            &UpgradeAccum {
                allowed_crossings: HashSet::from([continued.clone()]),
                ..UpgradeAccum::default()
            },
        );

        let Some(TrackedLock {
            ceilings: CeilingEvidence::Captured(allowed),
            ..
        }) = tracked.projects.get(&ProjectKey::of(&project))
        else {
            panic!("the project stays tracked with its captured ceilings");
        };
        assert_eq!(*allowed, HashSet::from([grandfathered, continued]));
    }

    /// A lock that stopped resolving names the inputs the run changed, relative to the repository
    /// with `/` separators, and none it left alone.
    #[test]
    fn changed_inputs_name_the_edits_relative_to_the_repository() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let repo = Utf8PathBuf::from_path_buf(directory.path().canonicalize()?)
            .map_err(|path| eyre::eyre!("non-UTF-8 temp path {}", path.display()))?;
        let shared = repo.join("member").join("Cargo.toml");
        let own = repo.join("fuzz").join("Cargo.toml");
        for manifest in [&shared, &own] {
            std::fs::create_dir_all(manifest.parent().unwrap_or(&repo))?;
            std::fs::write(manifest, "[package]\n")?;
        }
        let project = project_ctx(CARGO, repo.join("fuzz").as_str());
        let tracked = CurrentAtStart {
            observed: ObservedLocks::default(),
            projects: HashMap::from([(
                ProjectKey::of(&project),
                TrackedLock {
                    inputs: ProjectInputSnapshot::capture(&[shared.clone(), own])?,
                    ..TrackedLock::default()
                },
            )]),
        };
        assert_eq!(
            tracked.changed_inputs(&project, &repo),
            Vec::<String>::new()
        );

        std::fs::write(&shared, "[package]\nversion = \"2.0.0\"\n")?;
        assert_eq!(
            tracked.changed_inputs(&project, &repo),
            ["member/Cargo.toml"]
        );
        Ok(())
    }

    /// Projects are told apart by tool and root.
    #[test]
    fn tracking_keys_on_tool_and_root() {
        let cargo = project_ctx(CARGO, "/repo");
        let tracked = CurrentAtStart {
            observed: ObservedLocks::default(),
            projects: HashMap::from([(
                ProjectKey {
                    tool: CARGO,
                    root: Utf8PathBuf::from("/repo"),
                },
                TrackedLock::default(),
            )]),
        };

        assert!(tracked.contains(&cargo));
        assert!(!tracked.contains(&project_ctx(GO, "/repo")));
        assert!(!tracked.contains(&project_ctx(CARGO, "/repo/fuzz")));
    }
}
