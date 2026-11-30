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
//! The refresh first reads the lock as it stands, under its own lease, and once the project's
//! passes finish, its applied rows are replaced by the net moves from that lock to the one the
//! run leaves (see [`net_move_rows`]): each row moves from the version the user's lock held, and
//! a package the run added or dropped gets none.
//!
//! A refresh can also lift a package above its configured `max-major`, which no `fix` pass
//! reverses.
//! So the run records, for each tracked project with a configured `max-major`, which locked
//! versions were already outside their ceiling, and a refresh that adds one fails its project.

use super::UpgradeAccum;
use super::executor::{PlanMode, plan_item, unauthorized_crossings, violation_identity};
use crate::app::lanes::LaneAccess;
use crate::app::workspace::LockRefreshKind;
use crate::app::{
    FetchedRelease, ProjectCtx, ProjectProgress, RunOpts, UpgradeItem, Workspace, diag_from_error,
    stale_evaluation_skipped,
};
use camino::Utf8PathBuf;
use cooldown_core::{
    BaselineViolation, Change, CoreError, DepScope, Diagnostic, DiagnosticKind, LockMoves,
    LockStatus, LockVerifyReport, PackageId, ProjectInputSnapshot, ToolId, ToolWrite, UpdateKind,
    Version, exceeds_max_major,
};
use std::collections::{HashMap, HashSet};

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
#[derive(Debug, Default)]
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
#[derive(Debug, Default)]
struct TrackedLock {
    /// The inputs the lock resolved against.
    inputs: ProjectInputSnapshot,
    ceilings: CeilingEvidence,
}

/// The projects whose lock was current when the run began and whose staleness the run therefore
/// owns, each with the inputs its lock resolved against then.
#[derive(Debug, Default)]
pub(super) struct CurrentAtStart {
    projects: HashMap<ProjectKey, TrackedLock>,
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

    pub(super) fn len(&self) -> usize {
        self.projects.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.projects.is_empty()
    }

    /// Stops tracking a project whose pass failed: the run has already reported it, and running
    /// it again would only repeat the failure.
    ///
    /// A pass that succeeded may have authorized versions outside a configured `max-major`, so a
    /// later refresh of the project's lock may keep those too.
    pub(super) fn settle(&mut self, pctx: &ProjectCtx, acc: &UpgradeAccum) {
        let key = ProjectKey::of(pctx);
        if !acc.errors.is_empty() {
            self.projects.remove(&key);
        } else if let Some(TrackedLock {
            ceilings: CeilingEvidence::Captured(allowed),
            ..
        }) = self.projects.get_mut(&key)
        {
            allowed.extend(acc.allowed_crossings.iter().cloned());
        }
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
    Refreshed {
        /// The lock as it stood just before the refresh, which the project's report measures its
        /// moves from, or `None` when the adapter cannot report moves from it or it could not be
        /// read.
        snapshot: Option<Vec<u8>>,
    },
    /// The refresh failed, and the failure is recorded; the project is not evaluated.
    Failed,
}

/// A project's accumulator, labeled with the project, as a lane hands it back.
pub(super) struct ProjectPass<'a> {
    pub(super) pctx: &'a ProjectCtx,
    pub(super) acc: UpgradeAccum,
}

/// A tracked project the re-probe found stale, with the probe's detail.
struct StaledProject<'a> {
    pctx: &'a ProjectCtx,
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

/// A refreshed project's rows with its applied version rows replaced by the net `moves` from
/// the lock before the refresh to the lock the run left.
///
/// The passes' rows cannot be chained into those moves by version alone: a package a pass dropped
/// leaves no row, and two copies that converge on one version share one.
/// A net move keeps the attribution of the latest pass row that lands its package on the same
/// version, such as its members and security provenance, and is otherwise a collateral row.
///
/// A direct pass row no net move lands stays when the lock before the refresh held its `from` and
/// the final lock holds its `to`: the pairing sees no move when a declaration moves onto a version
/// the lock already held for another dependent, such as a direct `syn` 1 moving to the `syn` 2 a
/// transitive already locked, and no later pass can drop a binding the manifest declares.
/// A transitive row stays out, since a later pass may have dropped its binding while another
/// dependent keeps the version; every other pass row is dropped.
fn net_move_rows(
    project: &str,
    tool: ToolId,
    classify_update_kind: impl Fn(&str, &str) -> Option<UpdateKind>,
    moves: LockMoves,
    rows: Vec<UpgradeItem>,
) -> Vec<UpgradeItem> {
    let LockMoves {
        moved,
        before,
        after,
    } = moves;
    let (pass_moves, mut others): (Vec<UpgradeItem>, Vec<UpgradeItem>) =
        rows.into_iter().partition(|item| {
            item.edge.is_none()
                && item.applied
                && item.skipped.is_none()
                && item.error.is_none()
                && item.project == project
                && item.tool == tool.as_str()
        });
    let lands = |row: &UpgradeItem, change: &Change| {
        row.name == change.package.name
            && row.registry == change.package.registry
            && row.to == change.to.as_str()
    };
    let pin = |row: &UpgradeItem, version: &str| {
        let package = PackageId::new(tool, row.name.clone(), row.registry.clone());
        (package, Version::new(version))
    };
    let kept: Vec<UpgradeItem> = pass_moves
        .iter()
        .filter(|row| {
            row.direct
                && !moved.iter().any(|change| lands(row, change))
                && before.contains(&pin(row, &row.from))
                && after.contains(&pin(row, &row.to))
        })
        .cloned()
        .collect();
    let mut net: Vec<UpgradeItem> = moved
        .into_iter()
        .map(|change| {
            let landing = pass_moves.iter().rev().find(|row| lands(row, &change));
            let mut row = match landing {
                Some(row) => row.clone(),
                None => plan_item(&change, project, tool.as_str(), true, None),
            };
            row.from = change.from.to_string();
            row.to = change.to.to_string();
            row.downgrade = change.downgrade;
            row.kind = classify_update_kind(&row.from, &row.to).unwrap_or(change.kind);
            row
        })
        .collect();
    net.extend(kept);
    net.append(&mut others);
    net
}

impl Workspace {
    /// Replaces the applied version rows of a project whose lock the run refreshed from
    /// `snapshot` with the net moves since, read under a shared lease (see [`net_move_rows`]).
    ///
    /// A lock the moves cannot be read from keeps the rows as the passes reported them.
    pub(super) async fn report_moves_since_refresh(
        &self,
        pctx: &ProjectCtx,
        writer: &dyn ToolWrite,
        snapshot: &[u8],
        acc: &mut UpgradeAccum,
    ) {
        let moves = match self.project_read_guard(pctx).await {
            Ok(_guard) => writer.moves_since(&pctx.project, snapshot).await,
            Err(err) => Err(err),
        };
        let moves = match moves {
            Ok(Some(moves)) => moves,
            Ok(None) => return,
            Err(err) => {
                tracing::debug!(%err, project = %pctx.rel_path, "moves since refresh not read");
                return;
            }
        };
        let project = pctx.rel_path.to_string();
        let classify = |from: &str, to: &str| {
            self.adapter(pctx.tool)
                .and_then(|reader| reader.classify_update_kind(from, to))
        };
        let rows = std::mem::take(&mut acc.items);
        acc.items = net_move_rows(&project, pctx.tool, classify, moves, rows);
    }

    /// The in-scope projects whose lock is current before the run mutates anything.
    ///
    /// Only a source mutation can stale a lock, and only a project that shares its tool with
    /// another in-scope project and whose adapter can refresh a lock is probed.
    /// A probe that fails leaves the project untracked, so it keeps the ordinary handling.
    pub(super) async fn locks_current_at_start(&self, opts: &RunOpts) -> CurrentAtStart {
        if !opts.mutates_source() {
            return CurrentAtStart::default();
        }
        let shared = tools_with_several_projects(self.scoped_projects(opts).map(|pctx| pctx.tool));
        let eligible = |pctx: &ProjectCtx| {
            shared.contains(&pctx.tool)
                && self
                    .mutator(pctx.tool)
                    .is_some_and(ToolWrite::supports_lock_refresh)
        };
        if !self.scoped_projects(opts).any(eligible) {
            return CurrentAtStart::default();
        }
        opts.progress.phase("checking which locks are current");
        let eligible = &eligible;
        let current = self
            .lanes_over(
                self.scoped_projects(opts).filter(|pctx| eligible(pctx)),
                opts,
                LaneAccess::Shared,
            )
            .run(|pctx| async move {
                let LockProbe::Report(report) = self.probe_lock(pctx).await else {
                    return None;
                };
                if report.status != LockStatus::Current {
                    return None;
                }
                let tracked = TrackedLock {
                    inputs: self.lock_input_snapshot(pctx).await,
                    ceilings: self.ceiling_evidence(pctx, opts).await,
                };
                Some((ProjectKey::of(pctx), tracked))
            })
            .await;
        CurrentAtStart {
            projects: current.into_iter().flatten().collect(),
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

    /// Captures the inputs `pctx`'s current lock resolves against; empty when the adapter cannot
    /// name or the run cannot read them, which leaves the lock to the stale-lock probe alone.
    async fn lock_input_snapshot(&self, pctx: &ProjectCtx) -> ProjectInputSnapshot {
        let Some(reader) = self.adapter(pctx.tool) else {
            return ProjectInputSnapshot::default();
        };
        let paths = match self.project_read_guard(pctx).await {
            Ok(_guard) => reader.lock_inputs(&pctx.project).await,
            Err(err) => Err(err),
        };
        paths
            .and_then(|paths| ProjectInputSnapshot::capture(&paths))
            .unwrap_or_else(|err| {
                tracing::debug!(%err, project = %pctx.rel_path, "lock inputs not captured");
                ProjectInputSnapshot::default()
            })
    }

    /// What `pctx`'s lock holds outside its configured `max-major` ceilings now.
    async fn ceiling_evidence(&self, pctx: &ProjectCtx, opts: &RunOpts) -> CeilingEvidence {
        let configured = pctx
            .policy
            .layers
            .iter()
            .flat_map(|layer| &layer.rules)
            .any(|rule| rule.max_major.is_some());
        if !configured {
            return CeilingEvidence::NotConfigured;
        }
        match self.locked_ceiling_crossings(pctx, opts).await {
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
    ) -> cooldown_core::Result<HashSet<BaselineViolation>> {
        let reader = self
            .adapter(pctx.tool)
            .ok_or_else(|| CoreError::System(format!("no adapter for {}", pctx.tool.as_str())))?;
        let deps = {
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
                match self.locked_ceiling_crossings(pctx, opts).await {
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
        let lease = match self.refresh_lease(pctx, writer, progress).await {
            Ok(lease) => lease,
            Err(err) => {
                acc.errors.push(
                    diag_from_error(&err, pctx.tool, pctx.rel_path.as_str(), None)
                        .with_path(pctx.manifest_report_path()),
                );
                return TurnLock::Failed;
            }
        };
        // Read under the refresh's own lease, so no other writer's change is taken for the run's.
        // Only the report reads it, so a lock it cannot be read from still refreshes.
        let snapshot = writer
            .refresh_snapshot(&pctx.project)
            .await
            .inspect_err(|err| {
                tracing::debug!(%err, project = %pctx.rel_path, "lock before refresh not read");
            })
            .ok()
            .flatten();
        let report = match kind {
            LockRefreshKind::Stale => writer.refresh_lock(&pctx.project).await,
            LockRefreshKind::Conflicted => writer.refresh_conflicted_lock(&pctx.project).await,
        };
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
                TurnLock::Refreshed { snapshot }
            }
            Ok(Some(report)) => {
                let diagnostic = project_diag(Diagnostic::new(
                    DiagnosticKind::StaleLock,
                    cooldown_core::redact::url_secrets(&report.detail),
                ));
                if opts.allow_stale_lock {
                    acc.warnings.push(stale_evaluation_skipped(diagnostic));
                } else {
                    acc.errors.push(diagnostic);
                }
                TurnLock::Failed
            }
            Ok(None) => TurnLock::Unchanged,
            Err(err) => {
                acc.errors.push(
                    diag_from_error(&err, pctx.tool, pctx.rel_path.as_str(), None)
                        .with_path(pctx.manifest_report_path()),
                );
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
        mut tracked: CurrentAtStart,
        acc: &mut UpgradeAccum,
    ) {
        let rounds = tracked.len();
        for round in 0..=rounds {
            let staled = self.staled_tracked_projects(opts, &tracked).await;
            if staled.is_empty() {
                return;
            }
            if round == rounds {
                for StaledProject { pctx, detail } in staled {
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
            let tracked_ref = &tracked;
            let passes = self
                .lanes_over(
                    staled.iter().map(|project| project.pctx),
                    opts,
                    LaneAccess::for_mutation(opts),
                )
                .run(|pctx| async move {
                    ProjectPass {
                        pctx,
                        acc: self.run_plan_project(pctx, opts, mode, tracked_ref).await,
                    }
                })
                .await;
            for ProjectPass { pctx, acc: pass } in passes {
                tracked.settle(pctx, &pass);
                super::merge_upgrade_accum(acc, pass);
            }
        }
    }

    /// The tracked projects whose lock is stale now, in scoped order.
    async fn staled_tracked_projects<'a>(
        &'a self,
        opts: &'a RunOpts,
        tracked: &CurrentAtStart,
    ) -> Vec<StaledProject<'a>> {
        if tracked.is_empty() {
            return Vec::new();
        }
        let probed = self
            .lanes_over(
                self.scoped_projects(opts)
                    .filter(|pctx| tracked.contains(pctx)),
                opts,
                LaneAccess::Shared,
            )
            .run(|pctx| async move {
                let probe = self.probe_lock(pctx).await;
                run_staling(&probe, tracked, pctx)?;
                let detail = match probe {
                    LockProbe::Report(report) => report.detail,
                    LockProbe::Refused | LockProbe::Unknown => format!(
                        "the lock in {} no longer resolves against the manifests this run changed",
                        pctx.project.root
                    ),
                };
                Some(StaledProject { pctx, detail })
            })
            .await;
        probed.into_iter().flatten().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CeilingEvidence, CurrentAtStart, PlanMode, ProjectKey, TrackedLock, net_move_rows,
        refresh_gate, tools_with_several_projects,
    };
    use crate::app::upgrade::UpgradeAccum;
    use crate::app::workspace::tests::project_ctx;
    use crate::app::{TransitiveGate, UpgradeItem};
    use camino::Utf8PathBuf;
    use cooldown_core::{
        BaselineViolation, Change, Diagnostic, DiagnosticKind, LockMoves, MemberRef, PackageId,
        ToolId, UpdateKind, Version,
    };
    use std::collections::{HashMap, HashSet};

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
        for transitive in [
            TransitiveGate::Enforce,
            TransitiveGate::Allow,
            TransitiveGate::Hide,
        ] {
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

    /// A project whose pass failed is no longer re-run; one that passed stays tracked.
    #[test]
    fn a_failed_pass_stops_tracking_its_project() {
        let project = project_ctx(CARGO, "/repo/fuzz");
        let mut tracked = CurrentAtStart {
            projects: HashMap::from([(ProjectKey::of(&project), TrackedLock::default())]),
        };

        tracked.settle(&project, &UpgradeAccum::default());
        assert!(tracked.contains(&project));

        let failed = UpgradeAccum {
            errors: vec![Diagnostic::new(DiagnosticKind::StaleLock, "stale")],
            ..UpgradeAccum::default()
        };
        tracked.settle(&project, &failed);
        assert!(!tracked.contains(&project));
        assert_eq!(tracked.len(), 0);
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

    /// Projects are told apart by tool and root.
    #[test]
    fn tracking_keys_on_tool_and_root() {
        let cargo = project_ctx(CARGO, "/repo");
        let tracked = CurrentAtStart {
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

    fn net_move(name: &str, from: &str, to: &str) -> Change {
        Change {
            package: PackageId::new(CARGO, name, Some("crates.io".to_owned())),
            from: Version::new(from),
            to: Version::new(to),
            kind: UpdateKind::Minor,
            downgrade: false,
            direct: false,
            members: Vec::new(),
        }
    }

    fn pass_row(name: &str, from: &str, to: &str, applied: bool) -> UpgradeItem {
        UpgradeItem {
            name: name.to_owned(),
            tool: "cargo".to_owned(),
            project: "fuzz".to_owned(),
            direct: true,
            downgrade: true,
            members: vec![MemberRef {
                name: "fuzzish".to_owned(),
                path: ".".to_owned(),
            }],
            registry: Some("crates.io".to_owned()),
            from: from.to_owned(),
            to: to.to_owned(),
            kind: UpdateKind::Patch,
            applied,
            skipped: None,
            error: None,
            edge: None,
            security: None,
        }
    }

    /// Every net move becomes one row, keeping the attribution of the pass row that lands its
    /// package on the same version even where two copies converged on it; a move no pass row
    /// lands is a plain collateral row, and rows that move nothing are kept as they are.
    #[test]
    fn net_moves_replace_the_applied_rows_and_keep_their_attribution() {
        let rows = vec![
            pass_row("foo", "1.3.0", "1.2.0", true),
            pass_row("held", "3.0.0", "3.1.0", false),
        ];
        let moves = LockMoves {
            moved: vec![
                net_move("baz", "2.0.0", "2.1.0"),
                net_move("foo", "1.0.0", "1.2.0"),
                net_move("foo", "1.1.0", "1.2.0"),
            ],
            ..LockMoves::default()
        };

        let net = net_move_rows("fuzz", CARGO, |_, _| Some(UpdateKind::Minor), moves, rows);

        let shown: Vec<String> = net
            .iter()
            .map(|item| {
                let members: Vec<&str> = item
                    .members
                    .iter()
                    .map(|member| member.name.as_str())
                    .collect();
                format!(
                    "{} {} → {} applied={} direct={} members={members:?}",
                    item.name, item.from, item.to, item.applied, item.direct
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                "baz 2.0.0 → 2.1.0 applied=true direct=false members=[]",
                "foo 1.0.0 → 1.2.0 applied=true direct=true members=[\"fuzzish\"]",
                "foo 1.1.0 → 1.2.0 applied=true direct=true members=[\"fuzzish\"]",
                "held 3.0.0 → 3.1.0 applied=false direct=true members=[\"fuzzish\"]",
            ]
        );
        // The net move's direction and kind replace the pass row's.
        assert!(
            net.iter()
                .filter(|item| item.applied)
                .all(|item| !item.downgrade)
        );
        assert!(
            net.iter()
                .filter(|item| item.applied)
                .all(|item| item.kind == UpdateKind::Minor)
        );
    }

    fn pins(versions: &[(&str, &str)]) -> HashSet<(PackageId, Version)> {
        versions
            .iter()
            .map(|&(name, version)| {
                let package = PackageId::new(CARGO, name, Some("crates.io".to_owned()));
                (package, Version::new(version))
            })
            .collect()
    }

    /// A pass row the pairing sees no move for stays when both locks prove its ends: the direct
    /// `syn` 1 moved onto the `syn` 2 a transitive already locked, which the pairing reads as a
    /// removal of 1.x.
    /// A row from a version the user's lock never held still drops.
    #[test]
    fn a_verified_move_onto_an_already_locked_version_keeps_its_row() {
        let rows = vec![
            pass_row("syn", "1.0.109", "2.0.100", true),
            pass_row("added", "2.1.0", "2.0.0", true),
        ];
        let moves = LockMoves {
            moved: Vec::new(),
            before: pins(&[("syn", "1.0.109"), ("syn", "2.0.100")]),
            after: pins(&[("syn", "2.0.100"), ("added", "2.0.0")]),
        };

        let net = net_move_rows("fuzz", CARGO, |_, _| None, moves, rows);

        let shown: Vec<String> = net
            .iter()
            .map(|item| format!("{} {} → {}", item.name, item.from, item.to))
            .collect();
        assert_eq!(shown, ["syn 1.0.109 → 2.0.100"]);
    }

    /// A transitive pass row no net move lands is dropped even when both locks hold its versions:
    /// a later pass may have dropped its binding while another dependent keeps the version.
    #[test]
    fn a_transitive_move_whose_binding_a_later_pass_dropped_gets_no_row() {
        let foo = UpgradeItem {
            direct: false,
            ..pass_row("foo", "1.3.0", "1.2.0", true)
        };
        let moves = LockMoves {
            moved: Vec::new(),
            before: pins(&[("foo", "1.3.0"), ("foo", "1.2.0")]),
            after: pins(&[("foo", "1.2.0")]),
        };

        let net = net_move_rows("fuzz", CARGO, |_, _| None, moves, vec![foo]);

        assert!(net.is_empty(), "{net:?}");
    }
}
