//! Shared mutation flow for `upgrade` and `fix`: plan the version changes, apply them as one batch,
//! re-lock, verify the resolved graph against the cooldown gate, and reconcile or roll back.
//!
//! `upgrade` is optimistic about transitives: a forward move that floats a too-fresh transitive up is
//! tried with a reconcile pass that matures the floated-up nodes back down to their newest matured
//! version.
//! Cargo retries up to three older adoptable targets on the selected line when remediation cannot
//! settle the candidate, with companions co-planned and the graph restored before each attempt.
//! A trial whose violation cannot be cleared is restored and partitioned.
//! The run installs the best verified trial and reports why it held the remaining changes.
//! By default no committed lock has a cooldown violation that the upgrade did not start with.
//! `fix` is the dual, downgrading too-fresh pins.

mod executor;
mod lock_report;
mod run_staled;

pub(super) use self::run_staled::{lock_report_path, tools_with_several_projects};

pub(super) use self::executor::{CopyOutcome, Judged, PlannedCopy, upgrade_verdict};
use self::executor::{PlanMode, ProjectRunStatus, ProjectUpgradeExecutor, candidate_scope};
use self::lock_report::{EdgeBaseline, LockTrail, ProjectLock, fix_loss_warnings};
use self::run_staled::{CurrentAtStart, ProjectPass, TurnLock, refresh_gate, run_pass};
use super::dependent_locks::ObservedLocks;
use super::lanes::LaneAccess;
use super::{
    BuildInfo, Exit, ProjectProgress, RunOpts, SkippedInfo, UpgradeItem, UpgradeMeta, UpgradeRow,
    UpgradeSummary, Workspace, diag_from_error,
};
use cooldown_core::{
    AcceptedPublication, BaselineViolation, Dependency, Diagnostic, DiagnosticKind,
    EdgeBindingAction, FileImages, IsolatedMutation, IsolatedMutationStrategy, LockStatus,
    MutationExecution, PackageId, ToolRead, ToolWrite, Version,
};
use futures::future::BoxFuture;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

/// The result of `upgrade`: the plan that was applied (or, with `--dry-run`, the plan that would
/// be), plus the re-lock/build status and the exit it implies.
pub struct UpgradeOutcome {
    /// Whether anything was applied, the final lock-verification result, and the build outcome.
    pub meta: UpgradeMeta,
    /// Applied / skipped / error counts.
    pub summary: UpgradeSummary,
    /// One entry per planned change a trial decided, marked applied, skipped (with reason), or
    /// errored, and per release a lock gained or lost that no applied change reports; a change
    /// whose trial failed before deciding it is covered by [`Self::errors`].
    pub items: Vec<UpgradeRow>,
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
    pub(super) errors: Vec<Diagnostic>,
    /// Non-fatal diagnostics other than those that say what a plan held (see [`Held`]).
    pub(super) warnings: Vec<Diagnostic>,
    /// Whether something other than a hold leaves a `--strict` run incomplete.
    pub(super) strict_incomplete: bool,
    /// What the passes of each project held, by [`lock_key`], until the run reports it (see
    /// [`report_holds`](Self::report_holds)).
    pub(super) held: BTreeMap<(&'static str, String), Held>,
    /// Whether the pass the run asked for planned its project to the end, so it decides what the
    /// project holds (see [`merge_rerun`]).
    pub(super) planned: bool,
    /// `None` until a build is attempted; `Some(false)` once any project's build fails.
    pub(super) build_ok: Option<bool>,
    pub(super) build_requested: bool,
    /// The last verified status of each project's lock, by [`lock_key`]: a later step's verdict
    /// on a project, such as a failed refresh of a lock an earlier pass left current, replaces an
    /// earlier one, and the run reports the worst of them.
    /// A project its run never verified has no entry.
    pub(super) lock_statuses: BTreeMap<(&'static str, String), LockStatus>,
    /// The versions outside a configured `max-major` this project's passes authorized, which a
    /// later refresh of its lock may keep (see [`run_staled`]).
    pub(super) allowed_crossings: HashSet<BaselineViolation>,
    /// What the project's pass read and settled, which only `outdated`'s dry run collects (see
    /// [`Workspace::dry_run_upgrade`]).
    pub(super) facts: Option<PlanFacts>,
    /// What the passes owned of each project's lock, in the order of their steps, from which
    /// [`Workspace::report_lock_moves`] reports the lock's applied rows once the run is over.
    locks: Vec<ProjectLock>,
    /// Whether a lock the run owned ends other than it started, which counts as an applied
    /// mutation even where no row may report it.
    lock_written: bool,
}

/// Why `writer` cannot change the project at all, if it cannot.
/// The caller has leased the project.
///
/// A preview asks for the source, since its copy need not be in the same workspace.
pub(super) async fn update_refusal(
    writer: &dyn ToolWrite,
    pctx: &super::ProjectCtx,
) -> Option<Diagnostic> {
    let error = writer.check_update(&pctx.project).await.err()?;
    let mut diagnostic = diag_from_error(&error, pctx.tool, pctx.rel_path.as_str(), None)
        .with_path(pctx.manifest_report_path());
    // An interruption is recognized by its message.
    if matches!(error, cooldown_core::CoreError::UnverifiedLock(_)) {
        diagnostic.message = format!("No dependency changes were planned. {}", diagnostic.message);
    }
    Some(diagnostic)
}

impl UpgradeAccum {
    /// Moves what the passes held among the rows and warnings the run reports.
    fn report_holds(&mut self) {
        let held = std::mem::take(&mut self.held).into_values();
        for hold in held.flat_map(|held| held.holds.into_iter().chain(held.brought_in)) {
            self.strict_incomplete |= hold.incomplete;
            match hold.report {
                HoldReport::Row(item) => self.items.push(*item),
                HoldReport::Warning(warning) => self.warnings.push(warning),
            }
        }
    }
}

/// What the passes over a project held.
#[derive(Default)]
pub(super) struct Held {
    /// What the last passes that planned the project to the end decided (see [`merge_rerun`]).
    pub(super) holds: Vec<Hold>,
    /// The releases the passes brought in that `--transitive allow` leaves in place.
    /// A rerun finds them in the lock and need not hold them again, so its verdict does not
    /// replace these.
    pub(super) brought_in: Vec<Hold>,
    /// The releases of the graph the last pass left, unless it broke off or could not read it.
    pub(super) left: Option<HashSet<LockedRelease>>,
}

impl Held {
    /// Adds what a `later` pass held, and drops what it left no release for.
    pub(super) fn then(&mut self, later: Held) {
        self.holds.extend(later.holds);
        self.brought_in.extend(later.brought_in);
        self.left = later.left;
        if let Some(left) = &self.left {
            self.holds.retain(|hold| hold.stands(left));
            self.brought_in.retain(|hold| hold.stands(left));
        }
    }
}

/// One thing a pass held.
pub(super) struct Hold {
    /// The release that is in place because of the hold, for a downgrade or a violation; `None`
    /// for an upgrade, which its own pass settles, and for a note about several.
    pub(super) release: Option<LockedRelease>,
    pub(super) report: HoldReport,
    /// Whether it leaves a `--strict` run incomplete.
    pub(super) incomplete: bool,
}

impl Hold {
    /// Whether the hold still says something about a graph of the releases in `left`.
    fn stands(&self, left: &HashSet<LockedRelease>) -> bool {
        self.release
            .as_ref()
            .is_none_or(|release| left.contains(release))
    }
}

/// How the run reports a [`Hold`].
pub(super) enum HoldReport {
    /// A change a pass planned and did not make.
    Row(Box<UpgradeItem>),
    /// What a pass found no change for, such as a violation with no matured older version.
    Warning(Diagnostic),
}

/// A release as a graph read names it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct LockedRelease {
    pub(super) package: PackageId,
    pub(super) version: Version,
}

impl LockedRelease {
    pub(super) fn of(dep: &Dependency) -> Self {
        LockedRelease {
            package: dep.package.clone(),
            version: dep.current.clone(),
        }
    }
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
    /// The other projects' locks the pass has to keep resolvable.
    observed: &'a ObservedLocks,
    access: ProjectExecution,
    defer_build: bool,
    /// What the pass's final edge normalization measures from, when an earlier step of the run
    /// already mutated the project's lock.
    edge_baseline: Option<EdgeBaseline>,
}

enum ProjectExecution {
    Source,
    /// A throwaway copy of the project and of what its resolver reads beside it.
    Copy {
        /// The canonical root of everything copied.
        tree: camino::Utf8PathBuf,
    },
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
            ProjectExecution::Copy { .. } | ProjectExecution::Isolated(_) => Ok(None),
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
            ProjectExecution::Source | ProjectExecution::Copy { .. } => {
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
            ProjectExecution::Copy { tree } => journal
                .shared_files()
                .find(|file| !file.starts_with(tree))
                .map(ToOwned::to_owned),
            ProjectExecution::Isolated(_) => journal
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

/// One pass over a project.
#[derive(Clone, Copy)]
struct PlanPass<'a> {
    pctx: &'a super::ProjectCtx,
    opts: &'a RunOpts,
    mode: PlanMode,
    /// The other projects' locks the pass has to keep resolvable.
    observed: &'a ObservedLocks,
    progress: &'a ProjectProgress,
}

impl Workspace {
    /// Move every dependency to the newest version that has matured past the cooldown, applying
    /// changes one at a time and re-locking after each.
    ///
    /// By default this works the whole resolved graph (`opts.transitive_mode`): direct *and* indirect
    /// deps advance to their newest matured version, so an indirect dep a `fix` rolled back is
    /// re-adopted once its newer version clears the window. `Hide` narrows to direct deps; `Allow`
    /// leaves floated-up transitives in place. After the forward moves, the graph is reconciled —
    /// any too-fresh transitive a re-lock dragged in is rolled back. If a forced fresh transitive
    /// can't be reconciled, that change is restored and reported as skipped, so the lock gets no
    /// violation the upgrade did not start with. It also tries to repair those it found, which can
    /// remain. With `--dry-run` the plan is reported without mutation.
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
        let (observed, warnings) = self.observe_locks(opts).await;
        current_at_start.observed = observed;
        let mut current_at_start = Arc::new(current_at_start);
        // A source mutation holds an exclusive lease, which decides how far the tools' lanes may
        // overlap (see `LaneAccess`); a dry run mutates a copy under a shared one.
        let lanes = self.lanes(opts, LaneAccess::for_mutation(opts));
        let run = self.owned_run(opts);
        let projects = lanes
            .run(|pctx| run_pass(&run, pctx, mode, &current_at_start, None))
            .await;
        let mut acc = UpgradeAccum {
            build_requested: opts.build,
            warnings,
            ..UpgradeAccum::default()
        };
        for ProjectPass { pctx, acc: project } in projects {
            Arc::make_mut(&mut current_at_start).settle(&pctx, &project);
            merge_upgrade_accum(&mut acc, project);
        }
        self.rerun_staled_projects(opts, mode, current_at_start, &mut acc)
            .await;
        acc.report_holds();
        let releases = self.report_lock_moves(opts, &mut acc);
        finalize_outcome(opts, acc, releases)
    }

    /// Plans and applies one project's changes, reporting into its own accumulator.
    ///
    /// A project in `current_at_start` runs through [`Self::run_tracked_project`].
    /// The accumulator starts from the `earlier` evidence the run holds for the project's lock,
    /// so a rerun continues the lock's trail and measures its edges from the run's start.
    #[tracing::instrument(name = "project", skip_all, fields(project = %pctx.rel_path, tool = %pctx.tool))]
    async fn run_plan_project(
        &self,
        pctx: &super::ProjectCtx,
        opts: &RunOpts,
        mode: PlanMode,
        current_at_start: &CurrentAtStart,
        earlier: Option<ProjectLock>,
    ) -> UpgradeAccum {
        let mut acc = UpgradeAccum {
            locks: earlier.into_iter().collect(),
            ..UpgradeAccum::default()
        };
        // A project not yet started when a signal arrived stays untouched.
        if cooldown_core::interrupt::requested() {
            return acc;
        }
        let progress = opts.progress.project(pctx.tool, pctx.rel_path.as_str());
        let Some(reader) = self.adapter(pctx.tool) else {
            return acc;
        };
        let Some(writer) = self.mutator(pctx.tool) else {
            self.hold_read_only_project(reader, pctx, opts, mode, progress, &mut acc)
                .await;
            return acc;
        };
        // A run that writes asks once it has recovered what an interrupted run left behind.
        if !opts.mutates_source() {
            let refusal = match self.project_read_guard(pctx).await {
                Ok(_guard) => update_refusal(writer, pctx).await,
                Err(error) => {
                    let label = pctx.rel_path.as_str();
                    Some(diag_from_error(&error, pctx.tool, label, None))
                }
            };
            if let Some(diagnostic) = refusal {
                acc.errors.push(diagnostic);
                return acc;
            }
        }
        if current_at_start.contains(pctx) {
            self.run_tracked_project(pctx, opts, mode, &progress, current_at_start, &mut acc)
                .await;
        } else {
            let pass = PlanPass {
                pctx,
                opts,
                mode,
                observed: &current_at_start.observed,
                progress: &progress,
            };
            self.run_plan_pass(pass, &mut acc).await;
        }
        acc
    }

    /// Reports what stays as it is in a project whose tool has no writer: every package an
    /// `upgrade` selects, in one warning, or each violation a `fix` would have to remove.
    async fn hold_read_only_project(
        &self,
        reader: &dyn ToolRead,
        pctx: &super::ProjectCtx,
        opts: &RunOpts,
        mode: PlanMode,
        progress: ProjectProgress,
        acc: &mut UpgradeAccum,
    ) {
        let lock = pctx.manifest_report_path();
        let held = |message: String| {
            Diagnostic::new(DiagnosticKind::Held, message)
                .with_tool(pctx.tool.as_str())
                .with_project(pctx.rel_path.as_str())
                .with_path(lock.clone())
        };
        if matches!(mode, PlanMode::Fix { .. }) {
            match self.violations(pctx, opts, progress).await {
                Ok(violations) => {
                    acc.strict_incomplete = !violations.is_empty();
                    acc.warnings.extend(violations.into_iter().map(|pin| {
                        held(format!(
                            "{}@{} is younger than its cooldown, but cooldown cannot change {lock}",
                            pin.name, pin.current
                        ))
                        .with_package(pin.name)
                    }));
                }
                Err(errors) => acc.errors.extend(errors),
            }
            return;
        }
        let selected = match self.project_read_guard(pctx).await {
            Ok(_guard) => {
                self.dependencies_in_scope(reader, pctx, candidate_scope(mode), opts)
                    .await
            }
            Err(error) => Err(error),
        };
        match selected {
            Ok(selected) if selected.deps.is_empty() => {}
            Ok(_) => acc.warnings.push(held(format!(
                "every package is held: cooldown reads {lock} but cannot change it"
            ))),
            Err(error) => {
                let label = pctx.rel_path.as_str();
                acc.errors
                    .push(diag_from_error(&error, pctx.tool, label, None));
            }
        }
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
    ) -> BoxFuture<'a, ()> {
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
            let pass = PlanPass {
                pctx,
                opts,
                mode,
                observed: &current_at_start.observed,
                progress,
            };
            if refreshed && let Some(gate) = refresh_gate(mode) {
                // Only the requested pass builds, so the project is built once, from the state
                // the run leaves it in.
                let gate_opts = RunOpts {
                    build: false,
                    ..opts.clone()
                };
                let errors = acc.errors.len();
                let gate_pass = PlanPass {
                    opts: &gate_opts,
                    mode: gate,
                    ..pass
                };
                self.run_plan_pass(gate_pass, acc).await;
                // The gate judges only the refresh, so it does not decide what the project holds.
                acc.planned = false;
                // A project the gate pass could not settle is reported already, and the
                // requested pass would start from a state the gate never accepted.
                if acc.errors.len() > errors {
                    return;
                }
            }
            self.run_plan_pass(pass, acc).await;
        })
    }

    /// Runs one pass over a project, wherever its adapter runs such a pass, into `acc`.
    async fn run_plan_pass(&self, pass: PlanPass<'_>, acc: &mut UpgradeAccum) {
        let PlanPass {
            pctx,
            opts,
            mode,
            observed,
            progress,
        } = pass;
        let (Some(reader), Some(writer)) = (self.adapter(pctx.tool), self.mutator(pctx.tool))
        else {
            return;
        };
        // Plan only what this writer can carry out, so planning, the held rows, and the plan the
        // writer receives agree on what `--rewrite` and `--downgrade-pinned` may change.
        let opts = &opts_for_writer(opts, Some(writer));
        let mode = mode.for_writer(writer);
        let execution = if opts.mutates_source() {
            writer.mutation_execution()
        } else {
            writer.preview_execution()
        };
        if let MutationExecution::Isolated(strategy) = execution {
            let pass = PlanPass { opts, mode, ..pass };
            self.run_isolated_source_project(pass, strategy, acc).await;
            return;
        }

        // Under `--dry-run`, run the same mutation and verification flow against a throwaway
        // copy assembled from the adapter's declared preview inputs.
        // The source lock and manifest are never written.
        // `dry_copy` keeps the temp tree alive while the executor borrows `dry_pctx`.
        let _dry_copy;
        let dry_pctx;
        let mut dry_roots: Option<(camino::Utf8PathBuf, camino::Utf8PathBuf)> = None;
        let mut access = ProjectExecution::Source;
        let effective_pctx = if opts.mutates_source() {
            pctx
        } else {
            progress.phase("preparing isolated dry-run project");
            let copy = match self.project_read_guard(pctx).await {
                Ok(_guard) => {
                    super::project_copy::ProjectCopy::for_preview(&pctx.project, writer).await
                }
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
                    access = ProjectExecution::Copy {
                        tree: copy.tree().to_owned(),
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

        let edge_baseline = acc.edge_baseline(pctx);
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
                observed,
                access,
                defer_build: false,
                edge_baseline,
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
    /// The fixes the pass moved away from are warned of from the copy's last lock image, as
    /// `upgrade --dry-run` warns of them ([`fix_loss_warnings`]).
    pub(super) async fn dry_run_upgrade(
        &self,
        pctx: &super::ProjectCtx,
        opts: &RunOpts,
        observed: &ObservedLocks,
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
        let pass = PlanPass {
            pctx,
            opts: &opts,
            mode,
            observed,
            progress,
        };
        self.run_plan_pass(pass, &mut acc).await;
        let evidence = acc.locks.iter().find(|lock| lock.is_of(pctx));
        if let (Some(writer), Some(evidence)) = (self.mutator(pctx.tool), evidence) {
            let warnings = fix_loss_warnings(evidence, evidence.last_lock(), writer, opts.dry_run);
            acc.warnings.extend(warnings);
        }
        acc.report_holds();
        acc
    }

    async fn run_isolated_source_project(
        &self,
        pass: PlanPass<'_>,
        strategy: &dyn IsolatedMutationStrategy,
        acc: &mut UpgradeAccum,
    ) {
        let PlanPass {
            pctx,
            opts,
            mode,
            observed,
            progress,
        } = pass;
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
        let edge_baseline = acc.edge_baseline(pctx);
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
                observed,
                access: execution,
                defer_build: true,
                edge_baseline,
            },
            mode,
            &mut project_acc,
        )
        .run()
        .await;
        let lock = match writer.lock_reporting() {
            cooldown_core::LockReporting::Paired { lock }
            | cooldown_core::LockReporting::Unpaired { lock } => Some(lock),
            cooldown_core::LockReporting::NoLock => None,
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
/// Text that names a path in the copy and the same one in the source would then name one path
/// twice, so it says what they are.
fn relabel_copy_paths(acc: &mut UpgradeAccum, copy: &camino::Utf8Path, source: &camino::Utf8Path) {
    if copy == source {
        return;
    }
    let relabel = |text: &mut String| {
        if text.contains(copy.as_str()) {
            let names_both = names_copy_and_source(text, copy, source);
            *text = replace_path_prefix(text, copy.as_str(), source.as_str());
            if names_both {
                text.push_str(
                    "; one of the two is cooldown's copy of the other: name it by a relative path in \
                     the project, since an absolute one leads out of the copy",
                );
            }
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
    for item in &mut acc.items {
        if let Some(error) = &mut item.error {
            relabel_diag(error);
        }
    }
    let held = acc.held.values_mut();
    for hold in held.flat_map(|held| held.holds.iter_mut().chain(&mut held.brought_in)) {
        match &mut hold.report {
            HoldReport::Row(item) => item.skipped.iter_mut().for_each(&relabel_skip),
            HoldReport::Warning(warning) => relabel_diag(warning),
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

/// Whether `text` names a directory of the `copy` and the same one of the `source`, as Cargo does
/// when an absolute `path` leads out of the copy to a package that the copy has as well.
///
/// Cargo names the directory of a package in parentheses.
fn names_copy_and_source(text: &str, copy: &camino::Utf8Path, source: &camino::Utf8Path) -> bool {
    let in_parentheses = text
        .split('(')
        .skip(1)
        .filter_map(|rest| rest.split_once(')'));
    let (copied, others): (Vec<_>, Vec<_>) = in_parentheses
        .map(|(path, _)| camino::Utf8Path::new(path))
        .partition(|path| path.starts_with(copy));
    let in_copy = |below| {
        copied
            .iter()
            .any(|path| path.strip_prefix(copy) == Ok(below))
    };
    others
        .iter()
        .any(|path| path.strip_prefix(source).is_ok_and(in_copy))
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
    target.errors.append(&mut source.errors);
    target.warnings.append(&mut source.warnings);
    target.strict_incomplete |= source.strict_incomplete;
    for (project, held) in source.held {
        target.held.entry(project).or_default().then(held);
    }
    target.planned |= source.planned;
    target.build_requested |= source.build_requested;
    target.build_ok = combine_build_ok(target.build_ok, source.build_ok);
    // A project's passes fold in the order they ran, so its last verdict stands.
    target.lock_statuses.extend(source.lock_statuses);
    target.allowed_crossings.extend(source.allowed_crossings);
    target.facts = target.facts.take().or(source.facts);
    target.lock_written |= source.lock_written;
    for lock in source.locks {
        target.record_lock(lock);
    }
}

/// Folds a rerun of `pctx` into the run, where what the project holds is what the last pass that
/// planned it to the end held: the rerun's holds replace the earlier ones, or go themselves.
/// What either brought in stays as long as the lock has it.
fn merge_rerun(run: &mut UpgradeAccum, pctx: &super::ProjectCtx, mut rerun: UpgradeAccum) {
    let superseded = if rerun.planned { &mut *run } else { &mut rerun };
    if let Some(held) = superseded.held.get_mut(&lock_key(pctx)) {
        held.holds.clear();
    }
    merge_upgrade_accum(run, rerun);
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
/// The publication, or a dry run's preview of it, moves the `lock` its writer writes, if any,
/// from the source preimage to the accepted candidate.
/// One that failed may have installed part of the candidate, which is not the run's to credit,
/// so the source lock must still read as its preimage when the run ends.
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
    let image = |file: &cooldown_core::ProjectMutationFile| {
        (file.path().to_owned(), file.contents().map(<[u8]>::to_vec))
    };
    let (first, last): (FileImages, FileImages) = accepted
        .files()
        .map(|(original, candidate)| (image(original), image(candidate)))
        .unzip();
    let lock = lock.filter(|lock| first.contains_key(camino::Utf8Path::new(lock)));
    if opts.dry_run {
        // A preview publishes nothing, so its accepted candidate is the trail's end.
        if let Some(lock) = lock {
            let preview = LockTrail::Closed { first, last };
            project_acc.record_lock(ProjectLock::of_trail(pctx, lock, preview, None));
        }
        merge_upgrade_accum(acc, project_acc);
        return false;
    }
    let root = Some(pctx.project.root.as_path());
    let preimage = lock.and_then(|lock| Some((lock, LockTrail::start(first, lock)?)));
    progress.phase("publishing accepted project state");
    let publication = match trial.publish(&accepted).await {
        Ok(publication) => publication,
        Err(error) => {
            merge_discarded_trial(acc, project_acc);
            if let Some((lock, unmoved)) = preimage {
                acc.record_lock(ProjectLock::of_trail(pctx, lock, unmoved, root));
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
    if let Some((lock, mut installed)) = preimage {
        if let Some(candidate) = last.get(camino::Utf8Path::new(lock)) {
            installed.left(candidate.as_deref());
        }
        project_acc.record_lock(ProjectLock::of_trail(pctx, lock, installed, root));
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

/// The key the per-project maps of an [`UpgradeAccum`] hold a project under: its tool and path.
pub(super) fn lock_key(pctx: &super::ProjectCtx) -> (&'static str, String) {
    (pctx.tool.as_str(), pctx.rel_path.to_string())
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

/// The order the report lists its rows in: by project, then status first
/// ([`UpgradeItem::sort_rank`]), package name and from version.
///
/// The sort is stable, so rows this leaves tied keep the order they were added in, which the edge
/// rows rely on ([`lock_report`]).
fn report_order(left: &UpgradeItem, right: &UpgradeItem) -> std::cmp::Ordering {
    left.project
        .cmp(&right.project)
        .then_with(|| left.sort_rank().cmp(&right.sort_rank()))
        .then_with(|| left.name.cmp(&right.name))
        .then_with(|| left.from.cmp(&right.from))
}

/// The order of [`report_order`] over every row: an addition or removal sorts among the applied
/// rows by its one version as a change does by its from version, after a change of that version,
/// a removal before an addition, and then by its source label.
fn row_order(left: &UpgradeRow, right: &UpgradeRow) -> std::cmp::Ordering {
    fn version(row: &UpgradeRow) -> &str {
        match row {
            UpgradeRow::Change(item) => &item.from,
            UpgradeRow::Added(entry) | UpgradeRow::Removed(entry) => &entry.version,
        }
    }
    fn side(row: &UpgradeRow) -> u8 {
        match row {
            UpgradeRow::Change(_) => 0,
            UpgradeRow::Removed(_) => 1,
            UpgradeRow::Added(_) => 2,
        }
    }
    fn label(row: &UpgradeRow) -> Option<&str> {
        match row {
            UpgradeRow::Change(_) => None,
            UpgradeRow::Added(entry) | UpgradeRow::Removed(entry) => entry.registry.as_deref(),
        }
    }
    left.project()
        .cmp(right.project())
        .then_with(|| left.sort_rank().cmp(&right.sort_rank()))
        .then_with(|| left.name().cmp(right.name()))
        .then_with(|| version(left).cmp(version(right)))
        .then_with(|| side(left).cmp(&side(right)))
        .then_with(|| label(left).cmp(&label(right)))
}

/// Distills the accumulated per-project state and the rows of the releases the locks gained or
/// lost into the final report: sorts the rows, derives the counts, folds edge outcomes into
/// strict/meta, and decides the exit.
fn finalize_outcome(
    opts: &RunOpts,
    mut acc: UpgradeAccum,
    releases: Vec<UpgradeRow>,
) -> UpgradeOutcome {
    cooldown_core::interrupt::report_once(&mut acc.errors);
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

    let added = releases
        .iter()
        .filter(|row| matches!(row, UpgradeRow::Added(_)))
        .count();
    let removed = releases.len() - added;
    // Changes are planned/applied in the (now-sorted) dependency order, but sort the report
    // rows explicitly so the output is stable, status-first (errored/skipped lead, applied last).
    // A `--dry-run` runs the same whole-graph resolve against a throwaway copy, so its rows carry
    // the real applied/skipped outcome and sort identically to the real run.
    let mut items: Vec<UpgradeRow> = std::mem::take(&mut acc.items)
        .into_iter()
        .map(|item| UpgradeRow::Change(Box::new(item)))
        .chain(releases)
        .collect();
    items.sort_by(row_order);
    let committed = items.iter().filter(|row| row.applied()).count();
    let meta = upgrade_meta(opts, &acc, committed);
    let summary = UpgradeSummary {
        applied,
        added,
        removed,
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
        items,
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

/// `mutations` counts every reported change present in the committed result; a lock the run
/// changed counts too, whatever rows report it.
fn upgrade_meta(opts: &RunOpts, acc: &UpgradeAccum, mutations: usize) -> UpgradeMeta {
    UpgradeMeta {
        applied: mutations > 0 || acc.lock_written,
        dry_run: opts.dry_run,
        lock_status: if opts.dry_run {
            None
        } else {
            acc.lock_statuses.values().fold(None, |worst, status| {
                combine_lock_status(worst, Some(*status))
            })
        },
        build: BuildInfo {
            requested: acc.build_requested,
            ok: acc.build_ok,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Held, Hold, HoldReport, LockedRelease, UpgradeAccum, UpgradeItem, UpgradeRow,
        combine_lock_status, finalize_outcome, merge_discarded_trial, merge_rerun,
        merge_upgrade_accum,
    };
    use crate::app::workspace::tests::project_ctx;
    use crate::app::{Exit, LockEntry, RunOpts, SkippedInfo, UpgradeEdgeInfo};
    use cooldown_core::{
        Diagnostic, DiagnosticKind, EdgeBindingAction, LockStatus, PackageId, SkipReason, ToolId,
        UpdateKind, Version,
    };
    use std::collections::BTreeMap;

    fn edge_item(registry: &str) -> UpgradeItem {
        UpgradeItem {
            index: None,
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
            made_room_for: None,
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

    /// What a pass over `project` that held `name` accumulated, with a warning about it.
    fn held_pass(project: &str, name: &str) -> UpgradeAccum {
        let mut item = edge_item("crates.io");
        name.clone_into(&mut item.name);
        project.clone_into(&mut item.project);
        item.edge = None;
        item.applied = false;
        item.skipped = Some(SkippedInfo {
            reason: SkipReason::ResolverConflict,
            message: "held".to_owned(),
            offending: None,
        });
        let release = LockedRelease {
            package: PackageId::new(ToolId("cargo"), name, None),
            version: Version::new("1.0.0"),
        };
        let warning = Diagnostic::new(DiagnosticKind::Held, name);
        let reports = [
            HoldReport::Row(Box::new(item)),
            HoldReport::Warning(warning),
        ];
        let holds = reports.map(|report| Hold {
            release: Some(release.clone()),
            report,
            incomplete: true,
        });
        let pass = Held {
            holds: holds.into(),
            ..Held::default()
        };
        UpgradeAccum {
            held: BTreeMap::from([(("cargo", project.to_owned()), pass)]),
            ..UpgradeAccum::default()
        }
    }

    /// A rerun that planned to the end replaces what its project held, even with nothing, and leaves
    /// the other projects' holds.
    /// One that stopped before that, or whose trial was discarded, neither replaces nor adds any,
    /// so a change both passes held is not reported twice either.
    #[test]
    fn only_a_rerun_that_planned_replaces_the_holds() {
        let project = project_ctx(ToolId("cargo"), "/repo/fuzz");
        let planned = |rerun: UpgradeAccum| UpgradeAccum {
            planned: true,
            ..rerun
        };
        let mut discarded = UpgradeAccum::default();
        merge_discarded_trial(&mut discarded, planned(held_pass("fuzz", "new")));
        for (rerun, expected) in [
            (planned(held_pass("fuzz", "new")), vec!["new", "other"]),
            (planned(UpgradeAccum::default()), vec!["other"]),
            (held_pass("fuzz", "old"), vec!["old", "other"]),
            (held_pass("fuzz", "new"), vec!["old", "other"]),
            (discarded, vec!["old", "other"]),
        ] {
            let mut run = planned(held_pass("fuzz", "old"));
            merge_upgrade_accum(&mut run, held_pass("ws", "other"));

            merge_rerun(&mut run, &project, rerun);

            run.report_holds();
            let outcome = finalize_outcome(&RunOpts::default(), run, Vec::new());
            let mut rows: Vec<&str> = outcome.items.iter().map(UpgradeRow::name).collect();
            let mut warnings: Vec<&str> = outcome
                .warnings
                .iter()
                .map(|warning| warning.message.as_str())
                .collect();
            rows.sort_unstable();
            warnings.sort_unstable();
            assert_eq!((&rows, &warnings), (&expected, &expected));
        }
    }

    /// `--strict` fails for what the last plan held and for what something else left incomplete,
    /// and not for what only an earlier plan held.
    #[test]
    fn a_replaced_hold_no_longer_fails_strict() {
        let project = project_ctx(ToolId("cargo"), "/repo/fuzz");
        let opts = RunOpts {
            strict: true,
            ..RunOpts::default()
        };
        for (strict_incomplete, rerun, expected) in [
            (false, UpgradeAccum::default(), Exit::Ok),
            (true, UpgradeAccum::default(), Exit::Policy),
            (false, held_pass("fuzz", "new"), Exit::Policy),
        ] {
            let mut run = UpgradeAccum {
                strict_incomplete,
                ..held_pass("fuzz", "old")
            };
            let rerun = UpgradeAccum {
                planned: true,
                ..rerun
            };

            merge_rerun(&mut run, &project, rerun);

            run.report_holds();
            assert_eq!(finalize_outcome(&opts, run, Vec::new()).exit, expected);
        }
    }

    #[test]
    fn committed_rebound_is_counted_and_marks_the_run_applied() {
        let mut acc = UpgradeAccum::default();
        acc.items.push(edge_item("crates.io"));

        let outcome = finalize_outcome(&RunOpts::default(), acc, Vec::new());

        assert_eq!(outcome.summary.applied, 0);
        assert_eq!(outcome.summary.edges_rebound, 1);
        assert!(outcome.meta.applied);
    }

    /// Additions and removals sort among the applied rows by package and version, a removal
    /// before an addition of one version and then by source label, and count apart from the
    /// applied version changes; a run that only added releases still applied something.
    #[test]
    fn releases_sort_among_the_applied_rows_and_count_apart() {
        let entry = |name: &str, version: &str, registry: Option<&str>| LockEntry {
            name: name.to_owned(),
            tool: "cargo".to_owned(),
            project: ".".to_owned(),
            registry: registry.map(str::to_owned),
            version: version.to_owned(),
        };
        let mut skipped = edge_item("crates.io");
        skipped.edge = None;
        skipped.applied = false;
        skipped.skipped = Some(crate::app::SkippedInfo {
            reason: cooldown_core::SkipReason::NeedsMajor,
            message: "needs --major".to_owned(),
            offending: None,
        });
        let mut acc = UpgradeAccum::default();
        acc.items.push(skipped.clone());
        let releases = vec![
            UpgradeRow::Added(entry("dep", "1.0.0", Some("sparse:b.example"))),
            UpgradeRow::Added(entry("anstream", "1.0.0", Some("crates.io"))),
            UpgradeRow::Added(entry("dep", "1.0.0", Some("sparse:a.example"))),
            UpgradeRow::Removed(entry("dep", "1.0.0", Some("sparse:b.example"))),
        ];

        let outcome = finalize_outcome(&RunOpts::default(), acc, releases);

        assert_eq!(
            outcome.items,
            [
                UpgradeRow::Change(Box::new(skipped)),
                UpgradeRow::Added(entry("anstream", "1.0.0", Some("crates.io"))),
                UpgradeRow::Removed(entry("dep", "1.0.0", Some("sparse:b.example"))),
                UpgradeRow::Added(entry("dep", "1.0.0", Some("sparse:a.example"))),
                UpgradeRow::Added(entry("dep", "1.0.0", Some("sparse:b.example"))),
            ]
        );
        let summary = &outcome.summary;
        assert_eq!(
            (
                summary.applied,
                summary.added,
                summary.removed,
                summary.skipped
            ),
            (0, 3, 1, 1)
        );
        assert!(outcome.meta.applied);
    }

    mod relabel {
        use super::super::{
            Hold, HoldReport, UpgradeAccum, relabel_copy_paths, replace_path_prefix,
        };
        use camino::Utf8Path;
        use cooldown_core::{Diagnostic, DiagnosticKind};

        /// The copy root is replaced wherever it ends a path component, and a sibling temp directory
        /// that merely shares it as a prefix is left alone.
        #[test]
        fn a_copy_root_is_replaced_only_at_a_path_boundary() {
            let text =
                "Cargo.lock is stale in /tmp/copy; see /tmp/copy/Cargo.toml (not /tmp/copy-2/x)";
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

        /// Cargo names a package of the copy and the original of it, which read as one path once the
        /// copy's is spelled as the source's.
        #[test]
        fn a_path_in_the_copy_and_in_the_source_is_explained() {
            let relabeled = |message: &str| {
                let mut acc = UpgradeAccum::default();
                let diagnostic = Diagnostic::new(DiagnosticKind::ToolFailed, message);
                acc.errors.push(diagnostic);
                relabel_copy_paths(&mut acc, Utf8Path::new("/tmp/copy"), Utf8Path::new("/repo"));
                acc.errors.remove(0).message
            };
            for (named, reported) in [
                ("(/tmp/copy/a) and a (/repo/a)", "(/repo/a) and a (/repo/a)"),
                // The package at the root of the workspace
                ("(/tmp/copy) and a (/repo)", "(/repo) and a (/repo)"),
            ] {
                let message = relabeled(&format!("packages a {named} are different"));
                let start = format!("packages a {reported} are different; one of the two is ");
                assert!(message.starts_with(&start), "{message}");
            }
            // Two packages of one name
            for (named, reported) in [
                (
                    "(/tmp/copy/a) and a (/tmp/copy/b)",
                    "(/repo/a) and a (/repo/b)",
                ),
                (
                    "(/tmp/copy/a) and a (/repo/a-fork)",
                    "(/repo/a) and a (/repo/a-fork)",
                ),
            ] {
                assert_eq!(
                    relabeled(&format!("packages a {named} are different")),
                    format!("packages a {reported} are different")
                );
            }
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
                replace_path_prefix(r"stale in C:\scratch\app", r"C:\scratch", r"D:\"),
                r"stale in D:\app"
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
            let item = crate::app::UpgradeItem {
                index: None,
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
                made_room_for: None,
            };
            let warning = Diagnostic::new(DiagnosticKind::Held, "held in /tmp/copy");
            let reports = [
                HoldReport::Row(Box::new(item)),
                HoldReport::Warning(warning),
            ];
            let holds = reports.map(|report| Hold {
                release: None,
                report,
                incomplete: true,
            });
            let project = ("pnpm", ".".to_owned());
            acc.held.entry(project).or_default().holds.extend(holds);

            relabel_copy_paths(
                &mut acc,
                Utf8Path::new("/tmp/copy"),
                Utf8Path::new("/repo/svc"),
            );

            acc.report_holds();
            assert_eq!(acc.errors[0].message, "stale in /repo/svc");
            assert_eq!(acc.errors[0].path.as_deref(), Some("/repo/svc/Cargo.toml"));
            assert_eq!(acc.warnings[0].message, "held in /repo/svc");
            let skipped = acc.items[0].skipped.as_ref().expect("skipped");
            assert_eq!(skipped.message, "resolver failed in /repo/svc");
            assert_eq!(skipped.offending.as_deref(), Some("/repo/svc/lib"));
        }
    }
}
