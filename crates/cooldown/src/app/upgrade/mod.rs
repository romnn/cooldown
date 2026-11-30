//! Shared mutation flow for `upgrade` and `fix`: plan the version changes, apply them as one batch,
//! re-lock, verify the resolved graph against the cooldown gate, and reconcile or roll back.
//!
//! `upgrade` is optimistic about transitives: a forward move that floats a too-fresh transitive up is
//! tried with a reconcile pass that matures the floated-up nodes back down to their newest matured
//! version.
//! Cargo retries up to three older adoptable targets on the selected line when remediation cannot
//! settle the candidate, with companions co-planned and the graph restored before each attempt.
//! A trial whose violation cannot be cleared is restored and partitioned;
//! the safe subset is replayed and committed together while unsafe singletons report
//! `TransitiveInCooldown`.
//! No committed lock introduces a cooldown violation that was absent before the trial.
//! `fix` is the dual, downgrading too-fresh pins.

mod executor;
mod lock_report;
mod run_staled;

pub(super) use self::executor::{CopyOutcome, Judged, PlannedCopy, upgrade_verdict};
use self::executor::{PlanMode, ProjectRunStatus, ProjectUpgradeExecutor};
use self::lock_report::{EdgeRow, LockTrail, ProjectLock, read_lock_image};
use self::run_staled::{CurrentAtStart, ProjectPass, TurnLock, refresh_gate};
use super::lanes::LaneAccess;
use super::{
    BuildInfo, Exit, ProjectProgress, RunOpts, SkippedInfo, UpgradeItem, UpgradeMeta,
    UpgradeSummary, Workspace, diag_from_error,
};
use cooldown_core::{
    AcceptedPublication, BaselineViolation, Diagnostic, DiagnosticKind, EdgeBindingAction,
    IsolatedMutation, IsolatedMutationStrategy, LockStatus, MutationExecution, ToolRead, ToolWrite,
};
use futures::future::LocalBoxFuture;
use std::collections::HashSet;

/// The result of `upgrade`: the plan that was applied (or, with `--dry-run`, the plan that would
/// be), plus the re-lock/build status and the exit it implies.
pub struct UpgradeOutcome {
    /// Whether anything was applied, the final lock-verification result, and the build outcome.
    pub meta: UpgradeMeta,
    /// Applied / skipped / error counts.
    pub summary: UpgradeSummary,
    /// One entry per planned change a trial decided, marked applied, skipped (with reason), or
    /// errored; a change whose trial failed before deciding it is covered by [`Self::errors`].
    pub items: Vec<UpgradeItem>,
    /// Non-fatal diagnostics.
    pub warnings: Vec<Diagnostic>,
    /// Project-level errors (a failed apply, a failed re-lock probe, etc.).
    pub errors: Vec<Diagnostic>,
    /// The process exit; non-zero on any error, or under `--strict` when the mutation could not
    /// complete cleanly.
    pub exit: Exit,
}

/// The mutable state accumulated by one project's run (or one trial), folded into the run's accumulator in
/// project order by [`merge_upgrade_accum`].
#[derive(Default)]
pub(super) struct UpgradeAccum {
    pub(super) items: Vec<UpgradeItem>,
    /// Edge relationships remain separate until every version-only reduction is complete.
    pub(super) edge_items: Vec<EdgeRow>,
    pub(super) errors: Vec<Diagnostic>,
    /// Non-fatal advisories — `fix` records a too-fresh pin it left in place, or a violation with no
    /// matured older version to downgrade to.
    pub(super) warnings: Vec<Diagnostic>,
    pub(super) strict_incomplete: bool,
    /// `None` until a build is attempted; `Some(false)` once any project's build fails.
    pub(super) build_ok: Option<bool>,
    pub(super) build_requested: bool,
    /// `None` until lock currency is probed; tracks the strongest non-current outcome across
    /// projects.
    pub(super) lock_status: Option<LockStatus>,
    /// The versions outside a configured `max-major` this project's passes authorized, which a
    /// later refresh of its lock may keep (see [`run_staled`]).
    pub(super) allowed_crossings: HashSet<BaselineViolation>,
    /// What the project's pass read and settled, which only `outdated`'s dry run collects (see
    /// [`Workspace::dry_run_upgrade`]).
    pub(super) facts: Option<PlanFacts>,
    /// What the passes owned of each project's lock, in the order of their steps, from which
    /// [`Workspace::report_lock_moves`] reports the lock's applied rows once the run is over.
    locks: Vec<ProjectLock>,
}

/// What one project's upgrade pass read and settled, which `outdated` reports from.
#[derive(Default)]
pub(super) struct PlanFacts {
    /// Every dependency the first plan read, with the releases and verdict it was planned from
    /// and what the pass settled for it; `None` while no plan has run.
    pub(super) copies: Option<Vec<PlannedCopy>>,
}

/// The read/write adapter pair and shared per-project inputs the upgrade executor needs.
pub(super) struct UpgradeCtx<'a> {
    pub(super) reader: &'a dyn ToolRead,
    pub(super) writer: &'a dyn ToolWrite,
    pub(super) pctx: &'a super::ProjectCtx,
    pub(super) opts: &'a RunOpts,
    /// The project's open progress block.
    pub(super) progress: &'a ProjectProgress,
    repo_root: &'a camino::Utf8Path,
    /// The source project's root, whose environment an install or build writes even when
    /// `pctx` is a copy of the project.
    pub(super) source_root: &'a camino::Utf8Path,
    access: ProjectExecution,
    defer_build: bool,
}

enum ProjectExecution {
    Source,
    Copy,
    Isolated(cooldown_core::IsolatedMutationProject),
}

impl ProjectExecution {
    const fn is_isolated(&self) -> bool {
        !matches!(self, ProjectExecution::Source)
    }
}

impl UpgradeCtx<'_> {
    pub(super) fn tool_name(&self) -> &'static str {
        self.pctx.tool.as_str()
    }

    async fn write_guard(
        &self,
    ) -> cooldown_core::Result<Option<super::lock::ProjectAccessWriteGuard>> {
        match &self.access {
            ProjectExecution::Source => {
                let shared_files = self.writer.shared_write_files(&self.pctx.project).await?;
                let mut guard = super::lock::ProjectAccessWriteGuard::acquire_async(
                    self.repo_root,
                    &self.pctx.project.root,
                    &self.reader.lease_family(&self.pctx.project),
                    self.pctx.tool,
                    self.writer.sync_scope() == cooldown_core::SyncScope::Repo,
                    shared_files,
                )
                .await?;
                guard.observe(
                    self.reader,
                    &self.pctx.project,
                    cooldown_core::trace::SnapshotPhase::BeforeMutation,
                );
                Ok(Some(guard))
            }
            ProjectExecution::Copy | ProjectExecution::Isolated(_) => Ok(None),
        }
    }

    /// Prepares `plan`'s mutation, refusing one whose journal reaches a shared file this
    /// execution may not write.
    ///
    /// A source mutation may write only the shared files its write guard leases (`leased`).
    /// A copy or isolated trial may write no file outside its own tree, since that file is the
    /// real one and would outlive the trial.
    async fn prepare_mutation(
        &self,
        plan: &cooldown_core::Plan,
        leased: &[camino::Utf8PathBuf],
    ) -> cooldown_core::Result<cooldown_core::PreparedMutation> {
        let prepared = match &self.access {
            ProjectExecution::Isolated(project) => {
                cooldown_core::PreparedMutation::prepare_isolated(self.writer, project, plan)
                    .await?
            }
            ProjectExecution::Source | ProjectExecution::Copy => {
                cooldown_core::PreparedMutation::prepare(self.writer, &self.pctx.project, plan)
                    .await?
            }
        }
        .with_source_root(self.source_root);
        let journal = prepared.journal();
        let unleased = match &self.access {
            ProjectExecution::Source => journal
                .shared_files()
                .find(|file| leased.iter().all(|leased| leased != file))
                .map(ToOwned::to_owned),
            ProjectExecution::Copy | ProjectExecution::Isolated(_) => journal
                .files()
                .iter()
                .map(cooldown_core::ProjectMutationFile::path)
                .find(|path| path.is_absolute())
                .map(ToOwned::to_owned),
        };
        match unleased {
            Some(file) => Err(cooldown_core::CoreError::LockConflict(format!(
                "a {} mutation of {} would write shared file {file}, which this run does not hold",
                self.tool_name(),
                self.pctx.project.root
            ))),
            None => Ok(prepared),
        }
    }
}

impl Workspace {
    /// Move every dependency to the newest version that has matured past the cooldown, applying
    /// changes one at a time and re-locking after each.
    ///
    /// By default this works the whole resolved graph (`opts.transitive_mode`): direct *and* indirect
    /// deps advance to their newest matured version, so an indirect dep a `fix` rolled back is
    /// re-adopted once its newer version clears the window. `Hide` narrows to direct deps; `Allow`
    /// leaves floated-up transitives in place. After the forward moves, the graph is reconciled —
    /// any too-fresh transitive a re-lock dragged in is rolled back — so a single `upgrade` ends
    /// gate-clean. If a forced fresh transitive can't be reconciled, that change is restored and
    /// reported as skipped, never committing a state a subsequent `check` would reject. With
    /// `--dry-run` the plan is reported without mutation.
    pub async fn upgrade(&self, opts: &RunOpts) -> UpgradeOutcome {
        let mode = PlanMode::Upgrade {
            transitive: opts.transitive_mode,
        };
        self.run_plan(opts, mode).await
    }

    /// Fix cooldown violations by downgrading every dependency whose locked version is younger than
    /// the cooldown to the newest version that has already matured past it — the dual of `upgrade`,
    /// which never moves a dependency forward.
    ///
    /// By default the whole resolved graph is fixed — too-fresh direct *and* transitive deps are
    /// downgraded to a matured version; `opts.transitive_mode` relaxes that (`Allow` leaves
    /// transitives in place, `Hide` is direct-only), and `opts.downgrade_pinned` rewrites pins down
    /// too. Exact pins are otherwise left in place with a warning. Each downgrade is applied one at a
    /// time with the same rollback/verify trial.
    pub async fn fix(&self, opts: &RunOpts) -> UpgradeOutcome {
        let mode = PlanMode::Fix {
            transitive: opts.transitive_mode,
            downgrade_pinned: opts.downgrade_pinned,
        };
        self.run_plan(opts, mode).await
    }

    async fn run_plan(&self, opts: &RunOpts, mode: PlanMode) -> UpgradeOutcome {
        // One project can stale another's lock by rewriting a manifest it resolves against;
        // knowing which locks were current before anything moved tells the run which staleness
        // it caused (see `run_staled`).
        let mut current_at_start = self.locks_current_at_start(opts).await;
        // A source mutation holds an exclusive lease, which decides how far the tools' lanes may
        // overlap (see `LaneAccess`); a dry run mutates a copy under a shared one.
        let lanes = self.lanes(opts, LaneAccess::for_mutation(opts));
        let tracked = &current_at_start;
        let projects = lanes
            .run(|pctx| async move {
                ProjectPass {
                    pctx,
                    acc: self.run_plan_project(pctx, opts, mode, tracked).await,
                }
            })
            .await;
        let mut acc = UpgradeAccum {
            build_requested: opts.build,
            ..UpgradeAccum::default()
        };
        for ProjectPass { pctx, acc: project } in projects {
            current_at_start.settle(pctx, &project);
            merge_upgrade_accum(&mut acc, project);
        }
        self.rerun_staled_projects(opts, mode, current_at_start, &mut acc)
            .await;
        self.report_lock_moves(opts, &mut acc);
        finalize_outcome(opts, acc)
    }

    /// Plans and applies one project's changes, reporting into its own accumulator.
    ///
    /// A project in `current_at_start` runs through [`Self::run_tracked_project`].
    #[tracing::instrument(name = "project", skip_all, fields(project = %pctx.rel_path, tool = %pctx.tool))]
    async fn run_plan_project(
        &self,
        pctx: &super::ProjectCtx,
        opts: &RunOpts,
        mode: PlanMode,
        current_at_start: &CurrentAtStart,
    ) -> UpgradeAccum {
        let mut acc = UpgradeAccum::default();
        let progress = opts.progress.project(pctx.tool, pctx.rel_path.as_str());
        if self.adapter(pctx.tool).is_none() {
            return acc;
        }
        if self.mutator(pctx.tool).is_none() {
            acc.errors.push(read_only_mutator_diag(pctx));
            return acc;
        }
        if current_at_start.contains(pctx) {
            self.run_tracked_project(pctx, opts, mode, &progress, current_at_start, &mut acc)
                .await;
        } else {
            self.run_plan_pass(pctx, opts, mode, &progress, &mut acc)
                .await;
        }
        acc
    }

    /// Runs a project whose lock was current when the run began.
    ///
    /// A lock the run has staled since is refreshed first, and a `fix` pass gates what the
    /// refresh resolved before the requested `mode` runs.
    ///
    /// The future is boxed here, where it is built, so the project's future that awaits it still
    /// fits a small thread stack.
    fn run_tracked_project<'a>(
        &'a self,
        pctx: &'a super::ProjectCtx,
        opts: &'a RunOpts,
        mode: PlanMode,
        progress: &'a ProjectProgress,
        current_at_start: &'a CurrentAtStart,
        acc: &'a mut UpgradeAccum,
    ) -> LocalBoxFuture<'a, ()> {
        Box::pin(async move {
            let Some(writer) = self.mutator(pctx.tool) else {
                return;
            };
            let refreshed = match self
                .refresh_run_staled_lock(pctx, opts, writer, progress, current_at_start, acc)
                .await
            {
                TurnLock::Unchanged => false,
                TurnLock::Refreshed => {
                    if !self
                        .refresh_kept_ceilings(pctx, opts, current_at_start, acc)
                        .await
                    {
                        return;
                    }
                    true
                }
                TurnLock::Failed => return,
            };
            if refreshed && let Some(gate) = refresh_gate(mode) {
                // Only the requested pass builds, so the project is built once, from the state
                // the run leaves it in.
                let gate_opts = RunOpts {
                    build: false,
                    ..opts.clone()
                };
                let errors = acc.errors.len();
                self.run_plan_pass(pctx, &gate_opts, gate, progress, acc)
                    .await;
                // A project the gate pass could not settle is reported already, and the
                // requested pass would start from a state the gate never accepted.
                if acc.errors.len() > errors {
                    return;
                }
            }
            self.run_plan_pass(pctx, opts, mode, progress, acc).await;
        })
    }

    /// Runs one `mode` pass over a project, through its adapter's mutation execution, into `acc`.
    async fn run_plan_pass(
        &self,
        pctx: &super::ProjectCtx,
        opts: &RunOpts,
        mode: PlanMode,
        progress: &ProjectProgress,
        acc: &mut UpgradeAccum,
    ) {
        let (Some(reader), Some(writer)) = (self.adapter(pctx.tool), self.mutator(pctx.tool))
        else {
            return;
        };
        // Plan only what this writer can carry out, so planning, the held rows, and the plan the
        // writer receives agree on what `--rewrite` and `--downgrade-pinned` may change.
        let opts = &opts_for_writer(opts, Some(writer));
        let mode = mode.for_writer(writer);
        if let MutationExecution::Isolated(strategy) = writer.mutation_execution() {
            self.run_isolated_source_project(pctx, opts, mode, strategy, acc, progress)
                .await;
            return;
        }

        // Under `--dry-run`, run the same mutation and verification flow against a throwaway
        // copy assembled from the adapter's declared preview inputs.
        // The source lock and manifest are never written.
        // `dry_copy` keeps the temp tree alive while the executor borrows `dry_pctx`.
        let _dry_copy;
        let dry_pctx;
        let mut dry_roots: Option<(camino::Utf8PathBuf, camino::Utf8PathBuf)> = None;
        let effective_pctx = if opts.mutates_source() {
            pctx
        } else {
            progress.phase("preparing isolated dry-run project");
            let copy = match self.project_read_guard(pctx).await {
                Ok(_guard) => super::project_copy::ProjectCopy::for_preview(&pctx.project, writer),
                Err(error) => Err(error),
            };
            match copy {
                Ok(copy) => {
                    dry_pctx = super::ProjectCtx {
                        tool: pctx.tool,
                        project: copy.project.clone(),
                        rel_path: pctx.rel_path.clone(),
                        policy: pctx.policy.clone(),
                        edge_policy: pctx.edge_policy,
                        single_copy: pctx.single_copy.clone(),
                        generated_members: pctx.generated_members.clone(),
                    };
                    let (scratch, ancestor) = copy.relabel_roots();
                    dry_roots = Some((scratch.to_owned(), ancestor.to_owned()));
                    _dry_copy = copy;
                    &dry_pctx
                }
                Err(error) => {
                    acc.errors.push(diag_from_error(
                        &error,
                        pctx.tool,
                        pctx.rel_path.as_str(),
                        None,
                    ));
                    return;
                }
            }
        };

        let access = if opts.mutates_source() {
            ProjectExecution::Source
        } else {
            ProjectExecution::Copy
        };
        ProjectUpgradeExecutor::new(
            self,
            UpgradeCtx {
                reader,
                writer,
                pctx: effective_pctx,
                opts,
                progress,
                repo_root: self.repo_root(),
                source_root: &pctx.project.root,
                access,
                defer_build: false,
            },
            mode,
            acc,
        )
        .run()
        .await;
        // The whole scratch tree is spelled as the source ancestor it was staged from, so a
        // staged sibling (an out-of-tree path dependency) is relabeled with the project.
        if let Some((scratch, ancestor)) = &dry_roots {
            relabel_copy_paths(acc, scratch, ancestor);
        }
    }

    /// Runs `upgrade --dry-run`'s pass over one project, reporting into the caller's open
    /// `progress` block: the same planning, trials, and final verification against a throwaway
    /// copy of the project, without a build.
    ///
    /// `outdated` reports from it, so its rows say what `upgrade` does with each dependency: the
    /// pass's own rows and diagnostics, and what it read and settled for each dependency
    /// ([`PlanFacts`]).
    pub(super) async fn dry_run_upgrade(
        &self,
        pctx: &super::ProjectCtx,
        opts: &RunOpts,
        progress: &ProjectProgress,
    ) -> UpgradeAccum {
        let opts = RunOpts {
            dry_run: true,
            build: false,
            ..opts.clone()
        };
        let mode = PlanMode::Upgrade {
            transitive: opts.transitive_mode,
        };
        let mut acc = UpgradeAccum {
            facts: Some(PlanFacts::default()),
            ..UpgradeAccum::default()
        };
        self.run_plan_pass(pctx, &opts, mode, progress, &mut acc)
            .await;
        acc
    }

    async fn run_isolated_source_project(
        &self,
        pctx: &super::ProjectCtx,
        opts: &RunOpts,
        mode: PlanMode,
        strategy: &dyn IsolatedMutationStrategy,
        acc: &mut UpgradeAccum,
        progress: &ProjectProgress,
    ) {
        let Some(reader) = self.adapter(pctx.tool) else {
            return;
        };
        let Some(writer) = self.mutator(pctx.tool) else {
            return;
        };
        let guard = match self
            .acquire_isolated_source_access(writer, pctx, opts)
            .await
        {
            Ok((guard, recovery_warnings)) => {
                acc.warnings.extend(recovery_warnings);
                guard
            }
            Err(error) => {
                acc.errors.push(diag_from_error(
                    &error,
                    pctx.tool,
                    pctx.rel_path.as_str(),
                    None,
                ));
                return;
            }
        };
        progress.phase("preparing isolated mutation project");
        let trial = match strategy.prepare(&pctx.project, guard.coordination()).await {
            Ok(trial) => trial,
            Err(error) => {
                record_pre_mutation_failure(acc, &error, pctx, opts);
                return;
            }
        };
        let copied_pctx = super::ProjectCtx {
            tool: pctx.tool,
            project: trial.project().clone(),
            rel_path: pctx.rel_path.clone(),
            policy: pctx.policy.clone(),
            edge_policy: pctx.edge_policy,
            single_copy: pctx.single_copy.clone(),
            generated_members: pctx.generated_members.clone(),
        };
        let mut trial_opts = opts.clone();
        trial_opts.build = false;
        let execution = ProjectExecution::Isolated(trial.mutation_project());
        let mut project_acc = UpgradeAccum {
            facts: acc.facts.take(),
            ..UpgradeAccum::default()
        };
        let status = ProjectUpgradeExecutor::new(
            self,
            UpgradeCtx {
                reader,
                writer,
                pctx: &copied_pctx,
                opts: &trial_opts,
                progress,
                repo_root: self.repo_root(),
                source_root: &pctx.project.root,
                access: execution,
                defer_build: true,
            },
            mode,
            &mut project_acc,
        )
        .run()
        .await;
        let lock = match writer.lock_reporting() {
            cooldown_core::LockReporting::Paired { lock } => Some(lock),
            cooldown_core::LockReporting::Unpaired { .. }
            | cooldown_core::LockReporting::NoLock => None,
        };
        // The pass runs over the whole accumulator after the trial's rows and the publication's
        // own diagnostics (a capture failure names the staged lock) have all landed in it.
        if status == ProjectRunStatus::Terminated {
            merge_discarded_trial(acc, project_acc);
        } else if publish_isolated_trial(
            trial.as_ref(),
            pctx,
            opts,
            progress,
            lock,
            project_acc,
            acc,
        )
        .await
            && opts.build
        {
            build_published_project(self, writer, pctx, progress, acc).await;
            // A build may relock the project it builds, which no comparison may credit to the
            // run, so the lock must still be the one published.
            if let Some(lock) = lock {
                let live = LockTrail::confirming(read_lock_image(&pctx.project.root, lock));
                let root = Some(pctx.project.root.as_path());
                acc.record_lock(ProjectLock::trail(pctx, lock, live, root));
            }
        }
        relabel_copy_paths(acc, &copied_pctx.project.root, &pctx.project.root);
    }

    async fn acquire_isolated_source_access(
        &self,
        writer: &dyn ToolWrite,
        pctx: &super::ProjectCtx,
        opts: &RunOpts,
    ) -> cooldown_core::Result<(IsolatedAccessGuard, Vec<Diagnostic>)> {
        let (guard, recovery_warnings) = if opts.mutates_source() {
            let mut guard = super::lock::ProjectAccessWriteGuard::acquire_async(
                self.repo_root(),
                &pctx.project.root,
                &self.lease_family(pctx),
                pctx.tool,
                writer.sync_scope() == cooldown_core::SyncScope::Repo,
                Vec::new(),
            )
            .await?;
            let recovery = writer
                .recover_pending_mutation(&pctx.project, guard.coordination())
                .await?;
            if let Some(reader) = self.adapter(pctx.tool) {
                guard.observe(
                    reader,
                    &pctx.project,
                    cooldown_core::trace::SnapshotPhase::BeforeMutation,
                );
            }
            let diagnostics =
                super::recovery_diagnostics(recovery, pctx.tool, pctx.rel_path.as_str());
            (IsolatedAccessGuard::Write(guard), diagnostics)
        } else {
            (
                IsolatedAccessGuard::Read(self.project_read_guard(pctx).await?),
                Vec::new(),
            )
        };
        Ok((guard, recovery_warnings))
    }
}

/// Spells the throwaway copy's root as the source project's in every diagnostic and row the run
/// published from the copy — a stale-lock or build detail, a resolver's own error text, a held
/// row's reason, a diagnostic's path: a temp path that is gone by the time the report prints tells
/// the reader nothing.
/// Only a whole path component is replaced, so a sibling temp directory that shares the copy root
/// as a string prefix is left alone.
fn relabel_copy_paths(acc: &mut UpgradeAccum, copy: &camino::Utf8Path, source: &camino::Utf8Path) {
    if copy == source {
        return;
    }
    let relabel = |text: &mut String| {
        if text.contains(copy.as_str()) {
            *text = replace_path_prefix(text, copy.as_str(), source.as_str());
        }
    };
    let relabel_diag = |diag: &mut Diagnostic| {
        relabel(&mut diag.message);
        if let Some(path) = &mut diag.path {
            relabel(path);
        }
    };
    acc.errors
        .iter_mut()
        .chain(acc.warnings.iter_mut())
        .for_each(&relabel_diag);
    let relabel_skip = |skipped: &mut SkippedInfo| {
        relabel(&mut skipped.message);
        if let Some(offending) = &mut skipped.offending {
            relabel(offending);
        }
    };
    for item in acc
        .items
        .iter_mut()
        .chain(acc.edge_items.iter_mut().map(|row| &mut row.item))
    {
        if let Some(skipped) = &mut item.skipped {
            relabel_skip(skipped);
        }
        if let Some(error) = &mut item.error {
            relabel_diag(error);
        }
    }
    let outcomes = acc
        .facts
        .iter_mut()
        .filter_map(|facts| facts.copies.as_mut())
        .flatten()
        .filter_map(|copy| copy.outcome.as_mut());
    for outcome in outcomes {
        match outcome {
            CopyOutcome::Refused { skip, .. } => relabel_skip(skip),
            CopyOutcome::Failed(error) => relabel_diag(error),
            CopyOutcome::Landed { .. } | CopyOutcome::Undecided => {}
        }
    }
}

/// `text` with every occurrence of the path `from` that ends at a path boundary (the end of the
/// text, a separator, or punctuation) replaced by `to`; `from` followed by more of a file name is
/// a different path and stays. A period is a boundary only when it ends a sentence (followed by
/// nothing, whitespace, or punctuation — an ellipsis included), since `copy.bak` is another file
/// name.
/// A `to` that ends in a separator — a filesystem root (`/`, `C:\`) is the case that arises —
/// keeps it only where the copy root ends the path, since the separator that follows a match
/// would otherwise be doubled.
fn replace_path_prefix(text: &str, from: &str, to: &str) -> String {
    // Both `/` and `\` separate on Windows, so the platform's own predicate decides, not
    // `MAIN_SEPARATOR`: a `/`-spelled root is a root there too.
    let trimmed = to.trim_end_matches(std::path::is_separator);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(from) {
        let (before, tail) = rest.split_at(at);
        let (matched, after) = tail.split_at(from.len());
        let mut following = after.chars();
        let file_name_char = |next: char| next.is_alphanumeric() || matches!(next, '-' | '_');
        let boundary = match following.next() {
            None => true,
            Some('.') => following.next().is_none_or(|next| !file_name_char(next)),
            Some(next) => !file_name_char(next),
        };
        // What follows the match supplies the separator, except where the copy root ends the
        // path and `to` must carry its own.
        let replacement = if after.starts_with(std::path::is_separator) {
            trimmed
        } else {
            to
        };
        out.push_str(before);
        out.push_str(if boundary { replacement } else { matched });
        rest = after;
    }
    out.push_str(rest);
    out
}

enum IsolatedAccessGuard {
    Read(super::lock::ProjectAccessReadGuard),
    Write(super::lock::ProjectAccessWriteGuard),
}

impl IsolatedAccessGuard {
    fn coordination(&self) -> &cooldown_core::fs::ProjectCoordination {
        match self {
            IsolatedAccessGuard::Read(guard) => guard.coordination(),
            IsolatedAccessGuard::Write(guard) => guard.coordination(),
        }
    }
}

/// Folds `source` (one project's run, or one trial) into `target`.
///
/// Every field folds commutatively, so the order projects finish in never shows; the rows and
/// diagnostics keep the order they are folded in, which is the run's project order.
fn merge_upgrade_accum(target: &mut UpgradeAccum, mut source: UpgradeAccum) {
    target.items.append(&mut source.items);
    target.edge_items.append(&mut source.edge_items);
    target.errors.append(&mut source.errors);
    target.warnings.append(&mut source.warnings);
    target.strict_incomplete |= source.strict_incomplete;
    target.build_requested |= source.build_requested;
    target.build_ok = combine_build_ok(target.build_ok, source.build_ok);
    target.lock_status = combine_lock_status(target.lock_status, source.lock_status);
    target.allowed_crossings.extend(source.allowed_crossings);
    target.facts = target.facts.take().or(source.facts);
    for lock in source.locks {
        target.record_lock(lock);
    }
}

/// One failed build fails the run; a build that ran and passed is reported only when none
/// failed; `None` on both sides means no build was attempted.
const fn combine_build_ok(left: Option<bool>, right: Option<bool>) -> Option<bool> {
    match (left, right) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), _) | (_, Some(true)) => Some(true),
        (None, None) => None,
    }
}

/// Folds a trial whose state was discarded into `target`: its errors, and what its plans read,
/// which the discard does not change, while what it settled goes with its rows.
fn merge_discarded_trial(target: &mut UpgradeAccum, source: UpgradeAccum) {
    target.errors.extend(source.errors);
    target
        .errors
        .extend(source.items.into_iter().filter_map(|item| item.error));
    target.facts = target.facts.take().or(source.facts);
    let copies = target
        .facts
        .iter_mut()
        .filter_map(|facts| facts.copies.as_mut())
        .flatten();
    for copy in copies {
        copy.outcome = None;
    }
}

/// Publishes the trial's accepted state and folds its rows into `acc`.
///
/// The publication, or a dry run's preview of it, moves the `lock` its writer pairs, if any, from
/// the source preimage to the accepted candidate.
/// One that failed may have installed part of the candidate, which is not the run's to credit,
/// so the source lock must still read as its preimage.
///
/// Returns whether the published state stands, so the caller may build it: a dry run publishes
/// nothing, and a publication that failed or left recovery pending must not be built.
async fn publish_isolated_trial(
    trial: &dyn IsolatedMutation,
    pctx: &super::ProjectCtx,
    opts: &RunOpts,
    progress: &ProjectProgress,
    lock: Option<&'static str>,
    mut project_acc: UpgradeAccum,
    acc: &mut UpgradeAccum,
) -> bool {
    let accepted = match trial.accepted_state() {
        Ok(accepted) => accepted,
        Err(error) => {
            merge_discarded_trial(acc, project_acc);
            acc.errors.push(diag_from_error(
                &error,
                pctx.tool,
                pctx.rel_path.as_str(),
                None,
            ));
            return false;
        }
    };
    let installed = lock
        .filter(|lock| {
            accepted
                .files()
                .any(|(original, _)| original.path() == *lock)
        })
        .map(|lock| {
            let image = |file: &cooldown_core::ProjectMutationFile| {
                (file.path().to_owned(), file.contents().map(<[u8]>::to_vec))
            };
            let trail = LockTrail::Owned {
                first: accepted
                    .files()
                    .map(|(original, _)| image(original))
                    .collect(),
                last: accepted
                    .files()
                    .map(|(_, candidate)| image(candidate))
                    .collect(),
            };
            // A preview publishes nothing, so nothing of the source needs confirming.
            let root = (!opts.dry_run).then_some(pctx.project.root.as_path());
            ProjectLock::trail(pctx, lock, trail, root)
        });
    if opts.dry_run {
        if let Some(installed) = installed {
            project_acc.record_lock(installed);
        }
        merge_upgrade_accum(acc, project_acc);
        return false;
    }
    progress.phase("publishing accepted project state");
    let publication = match trial.publish(&accepted).await {
        Ok(publication) => publication,
        Err(error) => {
            merge_discarded_trial(acc, project_acc);
            if let Some(ProjectLock {
                lock,
                trail: Some(LockTrail::Owned { first, .. }),
                ..
            }) = installed
            {
                let live = LockTrail::confirming(read_lock_image(&pctx.project.root, lock));
                let trail = LockTrail::starting(first).then(live, lock);
                let root = Some(pctx.project.root.as_path());
                acc.record_lock(ProjectLock::trail(pctx, lock, trail, root));
            }
            acc.errors.push(diag_from_error(
                &error,
                pctx.tool,
                pctx.rel_path.as_str(),
                None,
            ));
            return false;
        }
    };
    let (warnings, pending_recovery) = match publication {
        AcceptedPublication::Published { warnings } => (warnings, None),
        AcceptedPublication::PublishedPendingRecovery { warnings, error } => {
            (warnings, Some(error))
        }
    };
    // The candidate is visible in either case, so the moves to it are the run's.
    if let Some(installed) = installed {
        project_acc.record_lock(installed);
    }
    project_acc
        .warnings
        .extend(warnings.into_iter().map(|warning| {
            warning
                .with_tool(pctx.tool.as_str())
                .with_project(pctx.rel_path.as_str())
        }));
    merge_upgrade_accum(acc, project_acc);
    if let Some(error) = pending_recovery {
        acc.errors.push(diag_from_error(
            &error,
            pctx.tool,
            pctx.rel_path.as_str(),
            None,
        ));
        return false;
    }
    true
}

const fn combine_lock_status(
    left: Option<LockStatus>,
    right: Option<LockStatus>,
) -> Option<LockStatus> {
    match (left, right) {
        (Some(LockStatus::Stale), _) | (_, Some(LockStatus::Stale)) => Some(LockStatus::Stale),
        (Some(LockStatus::Unknown), _) | (_, Some(LockStatus::Unknown)) => {
            Some(LockStatus::Unknown)
        }
        (Some(LockStatus::Current), _) | (_, Some(LockStatus::Current)) => {
            Some(LockStatus::Current)
        }
        (None, None) => None,
    }
}

/// `opts` as `writer` can carry them out: `--rewrite` lifts a declared bound only for a writer that
/// [widens one](ToolWrite::widens_declared_bounds), and `--downgrade-pinned` repins only for a
/// writer that [repins](ToolWrite::repins_exact_pins). A tool with no writer carries out neither.
///
/// The options are boxed because the pass's future holds them across every trial, and a
/// `RunOpts` inline in that future overflows a small thread stack.
pub(super) fn opts_for_writer(opts: &RunOpts, writer: Option<&dyn ToolWrite>) -> Box<RunOpts> {
    Box::new(RunOpts {
        rewrite: if writer.is_some_and(ToolWrite::widens_declared_bounds) {
            opts.rewrite
        } else {
            cooldown_core::RewriteMode::Auto
        },
        downgrade_pinned: opts.downgrade_pinned && writer.is_some_and(ToolWrite::repins_exact_pins),
        ..opts.clone()
    })
}

async fn build_published_project(
    ws: &Workspace,
    writer: &dyn ToolWrite,
    pctx: &super::ProjectCtx,
    progress: &ProjectProgress,
    acc: &mut UpgradeAccum,
) {
    acc.build_requested = true;
    progress.phase("building updated project");
    match ws
        .build_project(writer, &pctx.project, &pctx.project.root)
        .await
    {
        Ok(report) => {
            acc.build_ok = Some(acc.build_ok.unwrap_or(true) && report.ok);
            if !report.ok {
                // Build failures quote the tool's stderr, which can embed credentialed registry
                // URLs on private indexes — redact like every other diagnostic detail.
                acc.errors.push(
                    Diagnostic::new(
                        DiagnosticKind::ToolFailed,
                        cooldown_core::redact::url_secrets(&report.detail),
                    )
                    .with_tool(pctx.tool.as_str())
                    .with_project(pctx.rel_path.as_str()),
                );
            }
        }
        Err(error) => {
            acc.build_ok = Some(false);
            acc.errors.push(diag_from_error(
                &error,
                pctx.tool,
                pctx.rel_path.as_str(),
                None,
            ));
        }
    }
}

fn read_only_mutator_diag(pctx: &super::ProjectCtx) -> Diagnostic {
    Diagnostic::new(
        DiagnosticKind::Config,
        format!(
            "{} adapter is read-only; upgrade/fix is not supported",
            pctx.tool
        ),
    )
    .with_tool(pctx.tool.as_str())
    .with_project(pctx.rel_path.as_str())
    .with_path(pctx.manifest_report_path())
}

/// Records a failure raised for one project before anything about it was staged or written.
///
/// `--allow-stale-lock` is documented as downgrading a stale or absent lock from a failure to a
/// warning, and nothing has been touched at this point, so honouring it here is exactly the skip
/// the flag promises: the project contributes a warning and no rows, and the run's exit is decided
/// by the projects it could evaluate. Every other failure stays an error, and so does the same lock
/// met later — once a trial is under way the project's state is in play and a silent skip would
/// hide it.
fn record_pre_mutation_failure(
    acc: &mut UpgradeAccum,
    error: &cooldown_core::CoreError,
    pctx: &super::ProjectCtx,
    opts: &RunOpts,
) {
    let diagnostic = diag_from_error(error, pctx.tool, pctx.rel_path.as_str(), None);
    if opts.allow_stale_lock && matches!(error, cooldown_core::CoreError::StaleLock(_)) {
        acc.warnings
            .push(super::stale_evaluation_skipped(diagnostic));
    } else {
        acc.errors.push(diagnostic);
    }
}

/// Distills the accumulated per-project state into the final report: dedupes and sorts the rows,
/// derives the counts, folds edge outcomes into strict/meta, and decides the exit.
fn finalize_outcome(opts: &RunOpts, mut acc: UpgradeAccum) -> UpgradeOutcome {
    let mut edge_items: Vec<UpgradeItem> = std::mem::take(&mut acc.edge_items)
        .into_iter()
        .map(|row| row.item)
        .collect();
    dedupe_edge_items(&mut edge_items);
    acc.items.append(&mut edge_items);
    // Changes are planned/applied in the (now-sorted) dependency order, but sort the report
    // items explicitly so the output is stable, status-first (errored/skipped lead, applied last).
    // A `--dry-run` runs the same whole-graph resolve against a throwaway copy, so its items carry
    // the real applied/skipped outcome and sort identically to the real run.
    acc.items.sort_by(|a, b| {
        a.project
            .cmp(&b.project)
            .then_with(|| a.sort_rank().cmp(&b.sort_rank()))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.from.cmp(&b.from))
    });
    let applied = acc
        .items
        .iter()
        .filter(|item| item.edge.is_none() && item.applied)
        .count();
    // Every non-applied, non-errored change is a skip — including the `needs --major` rows because a
    // held-back cross-major is a skip.
    // The renderer breaks out how many of them need `--major`.
    let skipped = acc
        .items
        .iter()
        .filter(|item| item.skipped.is_some())
        .count();
    let err_count = acc.items.iter().filter(|item| item.error.is_some()).count() + acc.errors.len();
    let edges_corrected = count_edge_actions(
        &acc.items,
        &[
            EdgeBindingAction::Restored,
            EdgeBindingAction::Canonicalized,
        ],
    );
    let edges_rebound = count_edge_actions(&acc.items, &[EdgeBindingAction::Rebound]);
    let edges_held = count_edge_actions(&acc.items, &[EdgeBindingAction::Held]);
    let edges_unaddressable = count_edge_actions(&acc.items, &[EdgeBindingAction::Unaddressable]);
    // Held and unaddressable edges make a corrective policy incomplete.
    // Plain `rebound` rows do not: under a corrective policy they are allowed planned follows, and
    // under policy `none` observation is the contract.
    acc.strict_incomplete |= edges_held > 0 || edges_unaddressable > 0;

    let exit = if err_count > 0 || acc.build_ok == Some(false) {
        Exit::Environment
    } else if opts.strict && acc.strict_incomplete {
        Exit::Policy
    } else {
        Exit::Ok
    };

    let committed = acc.items.iter().filter(|item| item.applied).count();
    let meta = upgrade_meta(opts, &acc, committed);
    let summary = UpgradeSummary {
        applied,
        skipped,
        errors: err_count,
        edges_corrected,
        edges_rebound,
        edges_held,
        edges_unaddressable,
    };
    UpgradeOutcome {
        meta,
        summary,
        items: acc.items,
        warnings: acc.warnings,
        errors: acc.errors,
        exit,
    }
}

/// The number of edge rows whose action is one of `actions`.
fn count_edge_actions(items: &[UpgradeItem], actions: &[EdgeBindingAction]) -> usize {
    items
        .iter()
        .filter(|item| {
            item.edge
                .as_ref()
                .is_some_and(|edge| actions.contains(&edge.action))
        })
        .count()
}

/// Drops edge rows that duplicate an earlier one exactly (same project, packages, versions, and
/// outcome).
/// Version rows are never touched.
fn dedupe_edge_items(items: &mut Vec<UpgradeItem>) {
    let mut seen = HashSet::new();
    items.retain(|item| {
        let Some(edge) = &item.edge else {
            return true;
        };
        seen.insert((
            item.project.clone(),
            item.name.clone(),
            item.registry.clone(),
            item.from.clone(),
            item.to.clone(),
            edge.dependent.clone(),
            edge.dependent_version.clone(),
            edge.dependent_source.clone(),
            edge.action.wire_value(),
            edge.detail.clone(),
        ))
    });
}

/// `mutations` counts every reported change present in the committed result.
fn upgrade_meta(opts: &RunOpts, acc: &UpgradeAccum, mutations: usize) -> UpgradeMeta {
    UpgradeMeta {
        applied: mutations > 0,
        dry_run: opts.dry_run,
        lock_status: if opts.dry_run { None } else { acc.lock_status },
        build: BuildInfo {
            requested: acc.build_requested,
            ok: acc.build_ok,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{
        EdgeRow, UpgradeAccum, UpgradeItem, combine_lock_status, dedupe_edge_items,
        finalize_outcome, merge_upgrade_accum,
    };
    use crate::app::RunOpts;
    use crate::app::UpgradeEdgeInfo;
    use cooldown_core::{EdgeBindingAction, LockStatus, UpdateKind};

    fn edge_item(registry: &str) -> UpgradeItem {
        UpgradeItem {
            name: "dep".to_string(),
            tool: "cargo".to_string(),
            project: ".".to_string(),
            direct: false,
            downgrade: false,
            members: Vec::new(),
            registry: Some(registry.to_string()),
            from: "1.0.0".to_string(),
            to: "2.0.0".to_string(),
            kind: UpdateKind::Major,
            applied: true,
            skipped: None,
            error: None,
            edge: Some(UpgradeEdgeInfo {
                dependent: "consumer".to_string(),
                dependent_version: "1.0.0".to_string(),
                dependent_source: None,
                action: EdgeBindingAction::Rebound,
                detail: None,
            }),
            security: None,
        }
    }

    /// Folding projects is order-independent for the run-level flags: one failed build fails
    /// the run whichever lane reports it, a passed build counts only when none failed, and the
    /// build request survives a project that never built.
    #[test]
    fn merged_projects_fold_build_state_commutatively() {
        let built = |ok: bool| UpgradeAccum {
            build_requested: true,
            build_ok: Some(ok),
            ..UpgradeAccum::default()
        };
        for (first, second) in [(built(true), built(false)), (built(false), built(true))] {
            let mut run = UpgradeAccum::default();
            merge_upgrade_accum(&mut run, first);
            merge_upgrade_accum(&mut run, second);
            assert_eq!(run.build_ok, Some(false));
            assert!(run.build_requested);
        }

        let mut run = UpgradeAccum::default();
        merge_upgrade_accum(&mut run, UpgradeAccum::default());
        merge_upgrade_accum(&mut run, built(true));
        assert_eq!(run.build_ok, Some(true));

        let mut run = UpgradeAccum::default();
        merge_upgrade_accum(&mut run, UpgradeAccum::default());
        assert_eq!(run.build_ok, None);
        assert!(!run.build_requested);
    }

    /// The lock status folds to the worst side whichever lane reports it: a stale project makes
    /// the run stale, an unknown outranks current, and a project without a status leaves the
    /// other's.
    #[test]
    fn merged_lock_status_takes_the_worst_side_commutatively() {
        use LockStatus::{Current, Stale, Unknown};
        for (left, right, expected) in [
            (Some(Stale), Some(Current), Some(Stale)),
            (Some(Stale), Some(Unknown), Some(Stale)),
            (Some(Unknown), Some(Current), Some(Unknown)),
            (Some(Current), None, Some(Current)),
            (Some(Unknown), None, Some(Unknown)),
            (None, None, None),
        ] {
            assert_eq!(combine_lock_status(left, right), expected);
            assert_eq!(combine_lock_status(right, left), expected);
        }
    }

    #[test]
    fn edge_deduplication_preserves_distinct_target_sources() {
        let mut items = vec![
            edge_item("crates.io"),
            edge_item("git+https://example.com/dep#abcdef"),
        ];

        dedupe_edge_items(&mut items);

        assert_eq!(items.len(), 2);
    }

    #[test]
    fn committed_rebound_is_counted_and_marks_the_run_applied() {
        let mut acc = UpgradeAccum::default();
        acc.edge_items.push(EdgeRow {
            requirement: cooldown_core::RequirementId {
                holder: "diesel".to_owned(),
                slot: "uuid".to_owned(),
            },
            item: edge_item("crates.io"),
        });

        let outcome = finalize_outcome(&RunOpts::default(), acc);

        assert_eq!(outcome.summary.applied, 0);
        assert_eq!(outcome.summary.edges_rebound, 1);
        assert!(outcome.meta.applied);
    }
}

#[cfg(test)]
mod relabel_tests {
    use super::{UpgradeAccum, relabel_copy_paths, replace_path_prefix};
    use camino::Utf8Path;
    use cooldown_core::{Diagnostic, DiagnosticKind};

    /// The copy root is replaced wherever it ends a path component, and a sibling temp directory
    /// that merely shares it as a prefix is left alone.
    #[test]
    fn a_copy_root_is_replaced_only_at_a_path_boundary() {
        let text = "Cargo.lock is stale in /tmp/copy; see /tmp/copy/Cargo.toml (not /tmp/copy-2/x)";
        assert_eq!(
            replace_path_prefix(text, "/tmp/copy", "/repo/svc"),
            "Cargo.lock is stale in /repo/svc; see /repo/svc/Cargo.toml (not /tmp/copy-2/x)"
        );
        // A sentence-ending period is a boundary, before whitespace, the end, or punctuation; a
        // dotted suffix is another file name.
        assert_eq!(
            replace_path_prefix(
                "resolved in /tmp/copy. kept /tmp/copy.bak (see /tmp/copy.) and /tmp/copy...",
                "/tmp/copy",
                "/repo"
            ),
            "resolved in /repo. kept /tmp/copy.bak (see /repo.) and /repo..."
        );
    }

    /// A staging ancestor that is a filesystem root spells the copy root as nothing, so the
    /// separator that follows is not doubled — `/` is a root on Windows as well as here, and a
    /// drive root behaves the same.
    #[test]
    fn a_filesystem_root_source_does_not_double_the_separator() {
        let mut acc = UpgradeAccum::default();
        acc.errors.push(Diagnostic::new(
            DiagnosticKind::StaleLock,
            "uv.lock is stale in /tmp/copy/app",
        ));
        acc.errors.push(Diagnostic::new(
            DiagnosticKind::StaleLock,
            "resolver failed in /tmp/copy (exit 1)",
        ));
        relabel_copy_paths(&mut acc, Utf8Path::new("/tmp/copy"), Utf8Path::new("/"));
        assert_eq!(acc.errors[0].message, "uv.lock is stale in /app");
        // The bare copy root keeps the root separator rather than vanishing.
        assert_eq!(acc.errors[1].message, "resolver failed in / (exit 1)");
        // A drive root is the shape this takes on Windows, the one platform where a backslash
        // separates; here it is an ordinary character and the rewrite would keep it.
        #[cfg(windows)]
        assert_eq!(
            replace_path_prefix("stale in C:\\scratch\\app", "C:\\scratch", "D:\\"),
            "stale in D:\\app"
        );
    }

    /// Every field a copy run can publish a path into is relabeled: a diagnostic's message and
    /// path, and a row's skip reason and error.
    #[test]
    fn every_published_field_is_relabeled() {
        let mut acc = UpgradeAccum::default();
        acc.errors.push(
            Diagnostic::new(DiagnosticKind::StaleLock, "stale in /tmp/copy")
                .with_path("/tmp/copy/Cargo.toml"),
        );
        acc.items.push(crate::app::UpgradeItem {
            name: "left-pad".into(),
            tool: "pnpm".into(),
            project: ".".into(),
            direct: true,
            downgrade: false,
            members: Vec::new(),
            registry: None,
            from: "1.0.0".into(),
            to: "1.1.0".into(),
            kind: cooldown_core::UpdateKind::Minor,
            applied: false,
            skipped: Some(crate::app::SkippedInfo {
                reason: cooldown_core::SkipReason::ResolverConflict,
                message: "resolver failed in /tmp/copy".into(),
                offending: Some("/tmp/copy/lib".into()),
            }),
            error: None,
            edge: None,
            security: None,
        });

        relabel_copy_paths(
            &mut acc,
            Utf8Path::new("/tmp/copy"),
            Utf8Path::new("/repo/svc"),
        );

        assert_eq!(acc.errors[0].message, "stale in /repo/svc");
        assert_eq!(acc.errors[0].path.as_deref(), Some("/repo/svc/Cargo.toml"));
        let skipped = acc.items[0].skipped.as_ref().expect("skipped");
        assert_eq!(skipped.message, "resolver failed in /repo/svc");
        assert_eq!(skipped.offending.as_deref(), Some("/repo/svc/lib"));
    }
}
