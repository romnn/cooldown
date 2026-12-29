//! `check` — the CI gate. Fail-closed: a stale lock, a too-fresh non-baselined pin, or any error
//! attributable to a dependency you couldn't evaluate forces a non-zero exit. Evaluates the
//! resolved graph (direct + transitive) by default.

use super::advisories::{ClassifiedAdvisories, ProjectAdvisories};
use super::lanes::{LaneAccess, OwnedRun};
use super::lock::ProjectAccessWriteGuard;
use super::read::ReadProjectCtx;
use super::{
    CheckItem, CheckMeta, CheckStatus, CheckSummary, Exit, FetchedRelease, LockReportAction,
    ProjectProgress, RunOpts, TransitiveGate, UnjudgedItem, Window, Workspace, age_days,
    diag_from_error, lock_report_outcome, render_window, stale_evaluation_skipped,
};
use cooldown_core::{
    DepScope, Dependency, Diagnostic, DiagnosticKind, LockVerifyReport, Origin, Resolution,
    ResolveKind, ResolveQuery, Status, SyncAdmissionScope, check_pin_advised, resolve,
};
use std::collections::BTreeSet;
use std::sync::Arc;

/// If a `Native`-origin layer declared a STRICTER (larger) bare window than the one that won, the
/// repo/global policy has weakened the project's stated intent. Returns the native window's days.
fn stricter_native_days(res: &Resolution) -> Option<f64> {
    let applied = res
        .trace
        .iter()
        .find(|s| s.field == "default" && s.applied)
        .and_then(|s| s.min_age_days)?;
    let native_max = res
        .trace
        .iter()
        .filter(|s| s.layer == Origin::Native && s.field == "default")
        .filter_map(|s| s.min_age_days)
        .fold(None, |acc: Option<f64>, d| {
            Some(acc.map_or(d, |a| a.max(d)))
        });
    match native_max {
        Some(n) if n > applied + 1e-9 => Some(n),
        _ => None,
    }
}

/// The result of `check`: the gate verdict, the findings, and the exit code that encodes it.
pub struct CheckOutcome {
    /// The scope of the evaluation (graph vs direct-only, environment vs all artifacts).
    pub meta: CheckMeta,
    /// Per-status counts across all evaluated pins.
    pub summary: CheckSummary,
    /// The findings: violations, acknowledged pins, unknown-age pins, and per-dependency errors.
    pub items: Vec<CheckItem>,
    /// Non-fatal diagnostics (stale lock under `--allow-stale-lock`, yanked pins, stricter-native).
    pub warnings: Vec<Diagnostic>,
    /// Project-level errors that fail the gate even when individual pins can be judged.
    pub errors: Vec<Diagnostic>,
    /// The gate verdict as a process exit; see [`Exit`].
    pub exit: Exit,
}

/// The mutable state accumulated while gating one project, folded into the run's accumulator in project
/// order: the per-status tallies, the findings, and the non-fatal diagnostics.
/// Finalized into a [`CheckOutcome`].
#[derive(Default)]
struct CheckAccum {
    admitted_versions: Vec<cooldown_core::AdmittedVersion>,
    checked: usize,
    skipped_stale_projects: usize,
    /// Whether a project already explained an empty selection, so the run-level note is redundant.
    empty_selection_noted: bool,
    direct: usize,
    exempt: usize,
    acknowledged: usize,
    allowed: usize,
    unknown_age: usize,
    violations: usize,
    /// How many evaluated pins are security-relevant (the locked version is an advisory's fix).
    security_relevant: usize,
    /// Set when a stricter-native override tripped under `strict-native`.
    stricter_native_tripped: bool,
    items: Vec<CheckItem>,
    unjudged: Vec<UnjudgedItem>,
    warnings: Vec<Diagnostic>,
    errors: Vec<Diagnostic>,
}

impl CheckAccum {
    /// Folds one project's tallies and findings into the run's.
    fn merge(&mut self, mut project: CheckAccum) {
        self.checked += project.checked;
        self.skipped_stale_projects += project.skipped_stale_projects;
        self.empty_selection_noted |= project.empty_selection_noted;
        self.direct += project.direct;
        self.exempt += project.exempt;
        self.acknowledged += project.acknowledged;
        self.allowed += project.allowed;
        self.unknown_age += project.unknown_age;
        self.violations += project.violations;
        self.security_relevant += project.security_relevant;
        self.stricter_native_tripped |= project.stricter_native_tripped;
        self.items.append(&mut project.items);
        self.unjudged.append(&mut project.unjudged);
        self.warnings.append(&mut project.warnings);
        self.errors.append(&mut project.errors);
    }
}

/// The outcome of the fail-closed lock-currency probe: continue evaluating, or skip this project.
enum LockProbe {
    /// The locked versions can be judged independently of any recorded verification error.
    Continue,
    /// The stale lock was accepted as a warning; do not inspect a graph Cargo would have to update.
    StaleAllowed,
    /// The lock could not be soundly evaluated; this project is skipped.
    Skip,
}

/// Gates one project, accumulating into its own [`CheckAccum`].
struct CheckRunner<'a> {
    ws: &'a Workspace,
    opts: &'a RunOpts,
    scope: DepScope,
    acc: CheckAccum,
    /// Whether this run collects the exact versions cooldown admits, as `sync` does: every one
    /// inside [`admission_scope`](Self::admission_scope), with its age, since the adapter decides
    /// which of them its native gate needs.
    collect_admissions: bool,
    /// The locked versions whose verdicts the collected admissions need; the others are left
    /// unevaluated.
    admission_scope: SyncAdmissionScope,
}

/// `check --transitive hide` skips evaluating transitive deps; every other mode (including
/// `allow`) gates the full resolved graph.
fn check_scope(opts: &RunOpts) -> DepScope {
    if opts.transitive_mode == TransitiveGate::Hide {
        DepScope::Direct
    } else {
        DepScope::Graph
    }
}

/// Whether cooldown admits a locked version exactly, so a native exemption list may exempt that
/// version: its verdict passes or exempts it, or a baseline entry acknowledges it (`acknowledged`),
/// its publish time is known, and it is a registry release.
///
/// `sync` and the upgrade gate both decide native exemptions through this one predicate, so a
/// version an upgrade records natively is one the next `sync` keeps.
/// A pseudo-version is exempt as well, but it is never an exact registry admission.
pub(crate) fn admits_exactly(
    verdict: &cooldown_core::PinVerdict,
    locked: &cooldown_core::Release,
    acknowledged: bool,
) -> bool {
    (matches!(verdict.status, Status::UpToDate | Status::Exempt) || acknowledged)
        && verdict.published_at.is_some()
        && locked.quality != cooldown_core::ReleaseQuality::Pseudo
}

impl Workspace {
    /// Gate the resolved graph: exit non-zero if anything is younger than its cooldown (the CI
    /// gate).
    ///
    /// Fail-closed: a stale lock, a per-dependency evaluation error, or (under
    /// `--fail-on-unknown-age`) an unknown publish time forces a non-zero [`Exit`]. Evaluates the
    /// full graph by default, or direct deps under `--transitive hide`.
    pub async fn check(&self, opts: &RunOpts) -> CheckOutcome {
        // `--lock` refreshes each project under an exclusive lease, which decides how far the
        // tools' lanes may overlap (see `LaneAccess`).
        let lanes = self.lanes(opts, LaneAccess::for_lock_refresh(opts));
        let run = self.owned_run(opts);
        let projects = lanes
            .run(|pctx| {
                let (run, pctx) = (Arc::clone(&run), pctx.clone());
                async move {
                    let OwnedRun { workspace, opts } = &*run;
                    let progress = opts.progress.project(pctx.tool, pctx.rel_path.as_str());
                    let mut runner = CheckRunner::new(workspace, opts);
                    runner.run_project(&pctx, progress).await;
                    runner.acc
                }
            })
            .await;
        let mut acc = CheckAccum::default();
        for project in projects {
            acc.merge(project);
        }
        finalize_check(self, opts, acc)
    }

    /// The pins of `pctx` younger than their cooldown, judged as [`check`](Self::check) judges
    /// them but without proving the lock current, or every reason one could not be judged.
    pub(crate) async fn violations(
        &self,
        pctx: &super::ProjectCtx,
        opts: &RunOpts,
        progress: ProjectProgress,
    ) -> Result<Vec<CheckItem>, Vec<Diagnostic>> {
        let Some(read) = self.read_project_ctx(pctx, opts, progress) else {
            return Ok(Vec::new());
        };
        let mut runner = CheckRunner::new(self, opts);
        let deps = match self.project_read_guard(pctx).await {
            Ok(_guard) => runner.read_dependencies(pctx, &read).await,
            Err(error) => {
                let label = &read.project_label;
                return Err(vec![diag_from_error(&error, pctx.tool, label, None)]);
            }
        };
        if let Some(deps) = deps {
            runner.evaluate_dependencies(pctx, &read, deps).await;
        }
        let CheckAccum {
            mut items,
            mut errors,
            ..
        } = runner.acc;
        // The registry answers in any order.
        items.sort_by(|a, b| (&a.name, &a.current).cmp(&(&b.name, &b.current)));
        errors.extend(items.iter_mut().filter_map(|item| item.error.take()));
        if !errors.is_empty() {
            return Err(errors);
        }
        items.retain(|item| item.status == CheckStatus::Violation);
        Ok(items)
    }

    /// Evaluate native exact-version admissions while the caller holds the sync lease.
    ///
    /// Every admitted locked version inside `scope` is returned with its age, mature ones
    /// included: the adapter knows which window its native gate applies, so it decides which need
    /// an entry.
    /// A version outside `scope` is neither fetched nor judged, so a registry failure on it leaves
    /// the evaluation complete.
    /// Reuses the check gate without refreshing the lock or acquiring another lease, which would
    /// deadlock against the caller's exclusive access.
    /// A frozen resolver probe would reject the very pins whose exact native admissions are missing,
    /// so sync reads the existing graph directly and leaves currency verification to check.
    pub(crate) async fn sync_admitted_versions(
        &self,
        pctx: &super::ProjectCtx,
        opts: &RunOpts,
        scope: SyncAdmissionScope,
        warnings: &mut Vec<Diagnostic>,
    ) -> Result<Vec<cooldown_core::AdmittedVersion>, Box<Diagnostic>> {
        let progress = opts.progress.project(pctx.tool, pctx.rel_path.as_str());
        let Some(read) = self.read_project_ctx(pctx, opts, progress) else {
            return Err(Box::new(Diagnostic::new(
                DiagnosticKind::Config,
                "missing sync read adapter",
            )));
        };
        let mut runner = CheckRunner::new(self, opts);
        // Native policy serves every locked registry version even when the command hides transitives.
        runner.scope = DepScope::Graph;
        runner.collect_admissions = true;
        runner.admission_scope = scope;
        if let Some(deps) = runner.read_whole_lock(pctx, &read).await {
            runner.evaluate_dependencies(pctx, &read, deps).await;
        }
        // A fail-open advisory read cannot safely revoke a permission that relied on that feed.
        let advisory_error = runner
            .acc
            .warnings
            .iter()
            .find(|warning| warning.kind == DiagnosticKind::AdvisorySourceUnavailable)
            .cloned();
        warnings.append(&mut runner.acc.warnings);
        if let Some(error) = runner
            .acc
            .errors
            .into_iter()
            .next()
            .or_else(|| runner.acc.items.into_iter().find_map(|item| item.error))
            .or(advisory_error)
        {
            return Err(Box::new(error));
        }
        let mut admitted = runner.acc.admitted_versions;
        admitted.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.version.as_str().cmp(right.version.as_str()))
        });
        admitted.dedup();
        Ok(admitted)
    }
}

impl<'a> CheckRunner<'a> {
    fn new(ws: &'a Workspace, opts: &'a RunOpts) -> Self {
        CheckRunner {
            ws,
            opts,
            scope: check_scope(opts),
            acc: CheckAccum::default(),
            collect_admissions: false,
            admission_scope: SyncAdmissionScope::Every,
        }
    }

    /// Records a project that encloses the selection yet contributed no row, which also makes
    /// the run-level empty-selection note redundant.
    fn note_empty_project(&mut self, pctx: &super::ProjectCtx, evaluated: usize) {
        if let Some(note) = self.ws.empty_project_note(pctx, self.opts, evaluated) {
            self.acc.warnings.push(note);
            self.acc.empty_selection_noted = true;
        }
    }

    async fn run_project(&mut self, pctx: &'a super::ProjectCtx, progress: ProjectProgress) {
        let Some(read) = self.ws.read_project_ctx(pctx, self.opts, progress) else {
            return;
        };

        let (refreshed, refresh_guard) = self.refresh_lock(pctx, &read).await;
        if matches!(&refreshed, Some(LockProbe::Skip)) {
            return;
        }
        let read_guard = if refresh_guard.is_some() {
            None
        } else {
            match self.ws.project_read_guard(pctx).await {
                Ok(guard) => Some(guard),
                Err(error) => {
                    self.acc.errors.push(diag_from_error(
                        &error,
                        pctx.tool,
                        &read.project_label,
                        None,
                    ));
                    return;
                }
            }
        };
        let lock_probe = match refreshed {
            Some(probe) => probe,
            None => {
                self.probe_lock(read.adapter, pctx, &read.project_label)
                    .await
            }
        };
        if matches!(lock_probe, LockProbe::StaleAllowed) {
            self.acc.skipped_stale_projects += 1;
            return;
        }
        if matches!(lock_probe, LockProbe::Skip) {
            return;
        }

        let deps = match self.read_dependencies(pctx, &read).await {
            Some(deps) => {
                let unjudged = self.read_unjudged(pctx, &read).await;
                let deps = self.confirm_verified_inputs(pctx, &read, deps).await;
                if deps.is_some() {
                    self.acc.unjudged.extend(unjudged);
                }
                deps
            }
            None => None,
        };
        // The leases cover the project reads above; what follows reads no project file.
        // ast-grep-ignore: no-explicit-drop
        drop(read_guard);
        // ast-grep-ignore: no-explicit-drop
        drop(refresh_guard);
        if let Some(deps) = deps {
            self.evaluate_dependencies(pctx, &read, deps).await;
        }
    }

    /// Hands back `deps` once the adapter confirms that the inputs its lock verification proved
    /// current are the ones the graph was just read from, or `None` after recording why not.
    ///
    /// The graph is read after the verdict, so an input that changed in between would otherwise
    /// be evaluated under a verdict it never earned.
    async fn confirm_verified_inputs(
        &mut self,
        pctx: &super::ProjectCtx,
        read: &ReadProjectCtx<'_>,
        deps: Vec<Dependency>,
    ) -> Option<Vec<Dependency>> {
        match read.adapter.confirm_verified_inputs(&pctx.project).await {
            Ok(()) => Some(deps),
            Err(err) => {
                self.acc.errors.push(
                    diag_from_error(&err, pctx.tool, &read.project_label, None)
                        .with_path(pctx.manifest_report_path()),
                );
                None
            }
        }
    }

    /// Every locked dependency of the project, whatever `--package` and the member scope select.
    ///
    /// The native exemption list `sync` rebuilds is project-wide and the native gate verifies every
    /// locked entry, so a selection that judged fewer pins would revoke the exemptions of the pins
    /// it left out.
    async fn read_whole_lock(
        &mut self,
        pctx: &super::ProjectCtx,
        read: &ReadProjectCtx<'_>,
    ) -> Option<Vec<Dependency>> {
        match read
            .adapter
            .dependencies(&pctx.project, DepScope::Graph)
            .await
        {
            Ok(deps) => Some(deps),
            Err(error) => {
                self.acc.errors.push(diag_from_error(
                    &error,
                    pctx.tool,
                    &read.project_label,
                    None,
                ));
                None
            }
        }
    }

    /// The locked packages the gate says nothing about.
    async fn read_unjudged(
        &mut self,
        pctx: &super::ProjectCtx,
        read: &ReadProjectCtx<'_>,
    ) -> Vec<UnjudgedItem> {
        let packages = read.adapter.unjudged(&pctx.project).await;
        let packages = packages.unwrap_or_else(|error| {
            let error = diag_from_error(&error, pctx.tool, &read.project_label, None);
            self.acc.errors.push(error);
            Vec::new()
        });
        packages
            .into_iter()
            .filter(|package| Workspace::package_in_scope(self.opts, &package.name))
            .map(|package| UnjudgedItem {
                name: package.name,
                tool: pctx.tool.as_str().to_string(),
                project: read.project_label.clone(),
                version: package.version,
                source: package.source,
            })
            .collect()
    }

    async fn read_dependencies(
        &mut self,
        pctx: &super::ProjectCtx,
        read: &ReadProjectCtx<'_>,
    ) -> Option<Vec<Dependency>> {
        let locked = read.adapter.locked_dependencies(&pctx.project, self.scope);
        let scoped = async {
            self.ws
                .scope_read_dependencies(read.adapter, pctx, self.opts, locked.await?)
                .await
        };
        let deps = match scoped.await {
            Ok(scoped) => {
                self.acc.warnings.extend(scoped.notices);
                scoped.deps
            }
            Err(error) => {
                self.acc.errors.push(diag_from_error(
                    &error,
                    pctx.tool,
                    &read.project_label,
                    None,
                ));
                return None;
            }
        };
        Some(deps)
    }

    async fn evaluate_dependencies(
        &mut self,
        pctx: &super::ProjectCtx,
        read: &ReadProjectCtx<'_>,
        mut deps: Vec<Dependency>,
    ) {
        self.note_empty_project(pctx, deps.len());

        // Identities must be adapter-confirmed before they are queried, matched, or counted
        // (see `ToolRead::confirm_advisory_identities`) — and only when the feed will run.
        if super::advisories::advisory_fetch_policy(pctx).is_some() {
            read.adapter
                .confirm_advisory_identities(&pctx.project, &mut deps)
                .await;
        }
        let advisory_fetch = self.ws.fetch_project_advisories(
            read.adapter,
            pctx,
            &read.project_label,
            super::advisories::AdvisoryPackages::from_deps(&deps),
            self.opts,
            &read.progress,
        );
        let (advisories, fetched) = match self.admission_scope.clone() {
            SyncAdmissionScope::Every => {
                read.progress
                    .phase(format!("checking {} resolved dependencies", deps.len()));
                let release_fetch = self.ws.fetch_locked_releases(
                    read.adapter,
                    deps,
                    &read.fetch,
                    &read.progress,
                    self.opts.fanout(),
                );
                let (advisory_fetch, fetched) = tokio::join!(advisory_fetch, release_fetch);
                let advisories =
                    advisory_fetch.record(&mut self.acc.warnings, &mut self.acc.errors);
                (advisories, fetched)
            }
            SyncAdmissionScope::Bounded { floor, packages } => {
                // The feed decides which packages the scope keeps, so the release fetch waits for
                // it, while the feed is still asked about every package.
                let advisories = advisory_fetch
                    .await
                    .record(&mut self.acc.warnings, &mut self.acc.errors);
                let (scoped, skipped): (Vec<_>, Vec<_>) = deps.into_iter().partition(|dep| {
                    self.admission_may_matter(
                        pctx,
                        read,
                        advisories.as_ref(),
                        dep,
                        floor,
                        &packages,
                    )
                });
                // The stricter-native warning needs no release metadata, so a skipped package
                // still earns it.
                for dep in &skipped {
                    self.note_stricter_native(pctx, &read.project_label, dep);
                }
                read.progress
                    .phase(format!("checking {} resolved dependencies", scoped.len()));
                let fetched = self
                    .ws
                    .fetch_locked_releases(
                        read.adapter,
                        scoped,
                        &read.fetch,
                        &read.progress,
                        self.opts.fanout(),
                    )
                    .await;
                (advisories, fetched)
            }
        };
        for FetchedRelease {
            dependency: dep,
            result,
        } in fetched
        {
            self.gate_pin(pctx, read, advisories.as_ref(), &dep, result);
        }
    }

    /// Whether `dep`'s verdict can matter to an admission evaluation bounded to the versions
    /// cooldown may admit while younger than `floor` and to every version of `packages`.
    ///
    /// cooldown admits a version that its window passes, that an `allow` exempts, or that the
    /// baseline acknowledges ([`admits_exactly`]).
    /// Only a window whose cutoff reaches past `floor` passes a version younger than it, and the
    /// advisory feed can shorten a window only for a package it names, so the rest are judged
    /// from policy alone, by the resolution [`check_pin_advised`] makes.
    /// The comparison is strict: a version published exactly at a cutoff `floor` before the run
    /// is as old as `floor`, which the native gate no longer holds as young.
    fn admission_may_matter(
        &self,
        pctx: &super::ProjectCtx,
        read: &ReadProjectCtx<'_>,
        advisories: Option<&ProjectAdvisories>,
        dep: &Dependency,
        floor: jiff::SignedDuration,
        packages: &BTreeSet<String>,
    ) -> bool {
        if packages.contains(&dep.package.name)
            || advisories.is_some_and(|advisories| advisories.names(dep))
        {
            return true;
        }
        let now = self.ws.now();
        let query = ResolveQuery {
            tool: read.resolve.tool,
            package: &dep.package.name,
            registry: dep.package.registry.as_deref(),
            project: read.resolve.project,
            kind: ResolveKind::CurrentPin,
        };
        let window = resolve(&pctx.policy.layers, &query, now).window;
        window.exempt
            || now
                .checked_sub(floor)
                .ok()
                .is_none_or(|young_from| window.cutoff(now) > young_from)
            || self.ws.baseline.is_acknowledged(
                pctx.tool.as_str(),
                &read.project_label,
                &dep.package.name,
                dep.current.as_str(),
                dep.package.registry.as_deref(),
                now,
            )
    }

    /// Records the stricter-native warning for `dep`, when repo or global policy overrides a
    /// stricter native window, and trips the gate under `strict-native`.
    fn note_stricter_native(
        &mut self,
        pctx: &super::ProjectCtx,
        project_label: &str,
        dep: &Dependency,
    ) {
        if let Some(diag) = self.stricter_native_warning(pctx, project_label, dep) {
            self.acc.warnings.push(diag);
            if pctx.policy.strict_native {
                self.acc.stricter_native_tripped = true;
            }
        }
    }

    /// Run the fail-closed lock-currency probe for one project, recording any diagnostic.
    ///
    /// `--allow-stale-lock` downgrades a genuine stale/absent-lock result to a warning; a
    /// tool/transient failure stays fail-closed.
    async fn probe_lock(
        &mut self,
        adapter: &dyn cooldown_core::ToolRead,
        pctx: &super::ProjectCtx,
        project_label: &str,
    ) -> LockProbe {
        match adapter.verify_lock_current(&pctx.project).await {
            Ok(report) => self.handle_lock_report(report, pctx, project_label),
            Err(err) => self.handle_lock_error(&err, pctx, project_label),
        }
    }

    async fn refresh_lock(
        &mut self,
        pctx: &super::ProjectCtx,
        read: &ReadProjectCtx<'_>,
    ) -> (Option<LockProbe>, Option<ProjectAccessWriteGuard>) {
        let project_label = read.project_label.as_str();
        match self
            .ws
            .refresh_project_lock(pctx, self.opts, &read.progress)
            .await
        {
            Ok(refresh) => {
                self.acc.warnings.extend(refresh.warnings);
                let probe = match refresh.report {
                    Ok(report) => {
                        report.map(|report| self.handle_lock_report(report, pctx, project_label))
                    }
                    Err(error) => Some(self.handle_lock_error(&error, pctx, project_label)),
                };
                (probe, refresh.guard)
            }
            Err(err) => (
                Some(self.handle_lock_error(&err, pctx, project_label)),
                None,
            ),
        }
    }

    fn handle_lock_report(
        &mut self,
        report: LockVerifyReport,
        pctx: &super::ProjectCtx,
        project_label: &str,
    ) -> LockProbe {
        let stale = report.status == cooldown_core::LockStatus::Stale;
        let outcome = lock_report_outcome(
            report,
            pctx.tool,
            project_label,
            &pctx.manifest_report_path(),
            self.opts.allow_stale_lock,
        );
        match outcome.action {
            LockReportAction::Continue => {
                if let Some(diagnostic) = outcome.diagnostic {
                    self.acc.warnings.push(if stale {
                        stale_evaluation_skipped(diagnostic)
                    } else {
                        diagnostic
                    });
                }
                if stale {
                    LockProbe::StaleAllowed
                } else {
                    LockProbe::Continue
                }
            }
            LockReportAction::Skip => {
                if let Some(diagnostic) = outcome.diagnostic {
                    self.acc.errors.push(diagnostic);
                }
                LockProbe::Skip
            }
        }
    }

    fn handle_lock_error(
        &mut self,
        err: &cooldown_core::CoreError,
        pctx: &super::ProjectCtx,
        project_label: &str,
    ) -> LockProbe {
        let diag = diag_from_error(err, pctx.tool, project_label, None)
            .with_path(pctx.manifest_report_path());
        let downgradable = matches!(
            diag.kind,
            DiagnosticKind::StaleLock | DiagnosticKind::NotFound
        );
        if self.opts.allow_stale_lock && downgradable {
            self.acc.warnings.push(stale_evaluation_skipped(diag));
            LockProbe::StaleAllowed
        } else {
            self.acc.errors.push(diag);
            match err {
                cooldown_core::CoreError::UnverifiedLock(_) => LockProbe::Continue,
                _ => LockProbe::Skip,
            }
        }
    }

    /// Evaluate one fetched pin: tally it, emit any finding, and surface yanked/stricter-native
    /// warnings.
    fn gate_pin(
        &mut self,
        pctx: &super::ProjectCtx,
        read: &ReadProjectCtx<'_>,
        advisories: Option<&ProjectAdvisories>,
        dep: &Dependency,
        result: cooldown_core::Result<cooldown_core::Release>,
    ) {
        let project_label = read.project_label.as_str();
        self.acc.checked += 1;
        if dep.direct {
            self.acc.direct += 1;
        }
        let locked = match result {
            Ok(l) => l,
            Err(e) => {
                // A failure attributable to one dependency → an item with status:"error".
                let diag = diag_from_error(&e, pctx.tool, project_label, Some(&dep.package.name));
                self.acc
                    .items
                    .push(error_item(dep, project_label, pctx.tool.as_str(), diag));
                return;
            }
        };
        // A yanked pin is reported by `check` and `outdated`; `sync` collects admissions only.
        if locked.yanked && !self.collect_admissions {
            self.acc.warnings.push(
                Diagnostic::new(DiagnosticKind::Yanked, "locked version is yanked")
                    .with_tool(pctx.tool.as_str())
                    .with_project(project_label)
                    .with_package(&dep.package.name)
                    .with_version(dep.current.as_str()),
            );
        }

        // Classify against the locked release alone: the pin-side advisory test is the exact
        // "is this version a fix?" match, which needs no candidate ordering.
        let advised = advisories
            .and_then(|project| project.classify(read.adapter, dep, std::slice::from_ref(&locked)));
        let advisory_ctx = advised.as_ref().map(ClassifiedAdvisories::context);
        let pv = check_pin_advised(
            dep,
            &locked,
            advisory_ctx.as_ref(),
            &pctx.policy.layers,
            &read.resolve,
            self.ws.now(),
        );
        if pv.security.is_some() {
            self.acc.security_relevant += 1;
        }
        self.note_stricter_native(pctx, project_label, dep);

        let baseline_acked = pv.status == Status::CurrentInCooldown
            && self.ws.baseline.is_acknowledged(
                pctx.tool.as_str(),
                project_label,
                &dep.package.name,
                dep.current.as_str(),
                dep.package.registry.as_deref(),
                self.ws.now(),
            );
        // `check --transitive allow` permits a too-fresh *transitive* dep without failing the gate;
        // it is reported but non-fatal, with the distinct `Allowed` status so it stays auditable
        // apart from a baselined acknowledgment. A per-version baseline record wins over the blanket
        // policy.
        let allowed_transitive = self.opts.transitive_mode == TransitiveGate::Allow && !dep.direct;
        // An `allow`-exempt pin needs its own exact admission too, because `sync` writes its
        // selector package-wide only when cooldown exempts every release the selector matches.
        self.record_native_admission(
            dep,
            pv.published_at,
            admits_exactly(&pv, &locked, baseline_acked),
        );
        if pv.status == Status::Exempt {
            self.acc.exempt += 1;
            return;
        }
        let status = match CheckStatus::from_pin_status(pv.status, baseline_acked) {
            Some(CheckStatus::Violation) if allowed_transitive => Some(CheckStatus::Allowed),
            other => other,
        };

        let Some(status) = status else {
            return; // mature pass → counted in `checked`, not a finding
        };

        match status {
            CheckStatus::Violation => self.acc.violations += 1,
            CheckStatus::Acknowledged => self.acc.acknowledged += 1,
            CheckStatus::Allowed => self.acc.allowed += 1,
            CheckStatus::UnknownAge => self.acc.unknown_age += 1,
            CheckStatus::Error => {}
        }

        self.acc.items.push(CheckItem {
            name: dep.package.name.clone(),
            tool: pctx.tool.as_str().to_string(),
            project: project_label.to_string(),
            members: dep.members.clone(),
            registry: dep.package.registry.clone(),
            direct: dep.direct,
            current: dep.current.to_string(),
            published_at: pv.published_at.map(|p| p.to_string()),
            age_days: pv.published_at.map(|p| age_days(p, self.ws.now())),
            window: render_window(&pv.window, self.ws.now()),
            status,
            graph_held: pv.graph_held,
            graph_floor: pv.graph_floor.map(|v| v.to_string()),
            security: pv
                .security
                .as_ref()
                .map(|security| super::security_info(security, &dep.current)),
            error: None,
        });
    }

    fn record_native_admission(
        &mut self,
        dep: &Dependency,
        published_at: Option<jiff::Timestamp>,
        admitted: bool,
    ) {
        if admitted
            && self.collect_admissions
            && let Some(published_at) = published_at
        {
            self.acc
                .admitted_versions
                .push(cooldown_core::AdmittedVersion {
                    name: dep.package.name.clone(),
                    version: dep.current.clone(),
                    age: self.ws.now().duration_since(published_at),
                });
        }
    }

    /// The stricter-native diagnostic for a pin, when repo/global policy overrides a stricter
    /// declared native window. Returns `None` when no native layer is stricter.
    fn stricter_native_warning(
        &self,
        pctx: &super::ProjectCtx,
        project_label: &str,
        dep: &Dependency,
    ) -> Option<Diagnostic> {
        let q = ResolveQuery {
            tool: pctx.tool,
            package: &dep.package.name,
            registry: dep.package.registry.as_deref(),
            project: &pctx.rel_path,
            kind: ResolveKind::CurrentPin,
        };
        let res = resolve(&pctx.policy.layers, &q, self.ws.now());
        let native_days = stricter_native_days(&res)?;
        Some(
            Diagnostic::new(
                DiagnosticKind::StricterNative,
                format!(
                    "repo/global policy ({:.0}d) overrides a stricter native min-age ({:.0}d)",
                    res.window.effective_min_age_days(self.ws.now()),
                    native_days
                ),
            )
            .with_tool(pctx.tool.as_str())
            .with_project(project_label)
            .with_package(&dep.package.name),
        )
    }
}

/// Sorts the merged findings and folds the tallies into the run's verdict.
fn finalize_check(ws: &Workspace, opts: &RunOpts, mut acc: CheckAccum) -> CheckOutcome {
    // Locked-release metadata is fetched concurrently (`buffer_unordered`); sort for a stable
    // report and `--json`, status-first so gate violations lead.
    acc.items.sort_by(|a, b| {
        a.project
            .cmp(&b.project)
            .then_with(|| a.status.sort_rank().cmp(&b.status.sort_rank()))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.current.cmp(&b.current))
    });
    let err_count = acc.items.iter().filter(|item| item.error.is_some()).count() + acc.errors.len();
    let summary = CheckSummary {
        checked: acc.checked,
        skipped_stale_projects: acc.skipped_stale_projects,
        direct: acc.direct,
        exempt: acc.exempt,
        acknowledged: acc.acknowledged,
        allowed: acc.allowed,
        unknown_age: acc.unknown_age,
        errors: err_count,
        violations: acc.violations,
        security_relevant: acc.security_relevant,
    };
    let meta = CheckMeta {
        scope: if check_scope(opts) == DepScope::Graph {
            "lockfile-graph".into()
        } else {
            "direct-only".into()
        },
        artifact_scope: if opts.all_artifacts {
            "all".into()
        } else {
            "environment".into()
        },
        unjudged: std::mem::take(&mut acc.unjudged),
    };
    let exit = check_exit(&acc, err_count, opts);
    // An error already explains an empty run; otherwise a run that evaluated nothing must say so,
    // or the gate passes on zero dependencies without a word.
    if err_count == 0
        && !acc.empty_selection_noted
        && let Some(note) = ws.empty_run_note(opts, acc.checked, acc.skipped_stale_projects)
    {
        acc.warnings.push(note);
    }

    CheckOutcome {
        meta,
        summary,
        items: acc.items,
        warnings: acc.warnings,
        errors: acc.errors,
        exit,
    }
}

/// Map the tallies to the fail-closed exit code: errors/unknown-age first, then a tripped
/// stricter-native gate, then any violation.
fn check_exit(acc: &CheckAccum, err_count: usize, opts: &RunOpts) -> Exit {
    let unknown_fail = opts.fail_on_unknown_age && acc.unknown_age > 0;
    if err_count > 0 || unknown_fail {
        Exit::Environment
    } else if acc.stricter_native_tripped {
        Exit::Usage // --fail-on-stricter-native / strict-native tripped
    } else if acc.violations > 0 {
        Exit::Policy
    } else {
        Exit::Ok
    }
}

fn error_item(dep: &Dependency, project: &str, tool: &str, diag: Diagnostic) -> CheckItem {
    CheckItem {
        name: dep.package.name.clone(),
        tool: tool.to_string(),
        project: project.to_string(),
        members: dep.members.clone(),
        registry: dep.package.registry.clone(),
        direct: dep.direct,
        current: dep.current.to_string(),
        published_at: None,
        age_days: None,
        window: Window {
            min_age_days: 0.0,
            source: "n/a".into(),
            clamped_by: None,
            shortened_by: None,
        },
        status: CheckStatus::Error,
        graph_held: false,
        graph_floor: None,
        security: None,
        error: Some(diag),
    }
}

#[cfg(test)]
mod tests {
    use super::{CheckAccum, admits_exactly, error_item, finalize_check};
    use crate::app::{RunOpts, RunScope, Workspace};
    use camino::Utf8Path;
    use cooldown_core::{
        Dependency, Diagnostic, DiagnosticKind, PackageId, ReleaseQuality, ToolId, Version,
    };

    /// A verdict of `status` over a release published at a known instant when `published`.
    fn verdict(status: cooldown_core::Status, published: bool) -> cooldown_core::PinVerdict {
        cooldown_core::PinVerdict {
            status,
            window: cooldown_core::ResolvedWindow {
                spec: cooldown_core::WindowSpec::MinAge(jiff::SignedDuration::from_hours(24 * 14)),
                decided_by: cooldown_core::Origin::Default,
                decided_selector: cooldown_core::Selector::Default,
                floor: None,
                floor_origin: None,
                exempt: false,
                exempt_origin: None,
                shortened_by: None,
                advisory_floor: None,
                advisory_floor_origin: None,
            },
            graph_held: false,
            graph_floor: None,
            published_at: published.then_some(jiff::Timestamp::UNIX_EPOCH),
            security: None,
        }
    }

    fn release(quality: ReleaseQuality) -> cooldown_core::Release {
        cooldown_core::Release {
            version: Version::new("1.0.0"),
            order: cooldown_core::ReleaseOrder(Vec::new()),
            major: cooldown_core::MajorKey("1".to_string()),
            major_number: Some(1),
            kind_from_current: None,
            beyond_declared_bound: false,
            beyond_latest_tag: false,
            needs_rust: None,
            published_at: None,
            yanked: false,
            quality,
        }
    }

    /// A version is admitted exactly when its verdict passes, exempts it, or a baseline entry
    /// acknowledges it, and only with a known publish time on a registry release: a pin still in
    /// cooldown, one of unknown age, and a pseudo-version earn no native exemption.
    #[test]
    fn exact_admission_needs_a_passing_verdict_a_known_age_and_a_registry_release() {
        use cooldown_core::Status;
        let stable = release(ReleaseQuality::Stable);
        assert!(admits_exactly(
            &verdict(Status::UpToDate, true),
            &stable,
            false
        ));
        assert!(admits_exactly(
            &verdict(Status::Exempt, true),
            &stable,
            false
        ));
        assert!(admits_exactly(
            &verdict(Status::CurrentInCooldown, true),
            &stable,
            true
        ));

        assert!(!admits_exactly(
            &verdict(Status::CurrentInCooldown, true),
            &stable,
            false
        ));
        assert!(!admits_exactly(
            &verdict(Status::UpToDate, false),
            &stable,
            false
        ));
        assert!(!admits_exactly(
            &verdict(Status::UpToDate, true),
            &release(ReleaseQuality::Pseudo),
            false
        ));
    }

    fn diagnostic(message: &str) -> Diagnostic {
        Diagnostic::new(DiagnosticKind::Config, message)
    }

    fn dependency() -> Dependency {
        Dependency {
            package: PackageId::new(ToolId("cargo"), "serde", None),
            advisory_identity: None,
            current: Version::new("1.0.0"),
            current_quality: ReleaseQuality::Stable,
            direct: true,
            artifacts: Vec::new(),
            graph_floor: None,
            graph_ceiling: None,
            declared_bound: None,
            members: Vec::new(),
            pinned: false,
            hold_edges: Vec::new(),
        }
    }

    /// Folding two projects sums every tally, keeps every flag either project raised, and keeps
    /// the findings and diagnostics in fold order, so the run reads as the sequential fold
    /// would.
    #[test]
    fn merged_projects_fold_every_tally_flag_and_finding() {
        let mut first = CheckAccum {
            checked: 3,
            skipped_stale_projects: 1,
            empty_selection_noted: true,
            direct: 2,
            exempt: 1,
            acknowledged: 1,
            unknown_age: 1,
            violations: 1,
            security_relevant: 1,
            ..CheckAccum::default()
        };
        first.warnings.push(diagnostic("first warning"));
        first.items.push(error_item(
            &dependency(),
            ".",
            "cargo",
            diagnostic("first item"),
        ));
        let mut second = CheckAccum {
            checked: 4,
            direct: 1,
            allowed: 2,
            violations: 2,
            stricter_native_tripped: true,
            ..CheckAccum::default()
        };
        second.warnings.push(diagnostic("second warning"));
        second.errors.push(diagnostic("second error"));
        second.items.push(error_item(
            &dependency(),
            "py",
            "uv",
            diagnostic("second item"),
        ));

        let mut run = CheckAccum::default();
        run.merge(first);
        run.merge(second);

        assert_eq!(
            (
                run.checked,
                run.skipped_stale_projects,
                run.direct,
                run.exempt,
                run.acknowledged,
                run.allowed,
                run.unknown_age,
                run.violations,
                run.security_relevant,
            ),
            (7, 1, 3, 1, 1, 2, 1, 3, 1)
        );
        assert!(run.empty_selection_noted);
        assert!(run.stricter_native_tripped);
        let warnings: Vec<&str> = run
            .warnings
            .iter()
            .map(|warning| warning.message.as_str())
            .collect();
        assert_eq!(warnings, ["first warning", "second warning"]);
        assert_eq!(run.errors.len(), 1);
        let projects: Vec<&str> = run.items.iter().map(|item| item.project.as_str()).collect();
        assert_eq!(projects, [".", "py"]);
    }

    /// A project that already explained an empty selection keeps the run-level note away,
    /// whichever project it was.
    #[test]
    fn a_noted_empty_selection_suppresses_the_run_level_note() {
        let opts = RunOpts {
            scope: RunScope::new(Utf8Path::new("/repo"), Utf8Path::new("/repo/sub")),
            ..RunOpts::default()
        };
        let mut noted = CheckAccum::default();
        noted.merge(CheckAccum {
            empty_selection_noted: true,
            ..CheckAccum::default()
        });

        let ws = Workspace::without_projects();
        let with_note = finalize_check(&ws, &opts, CheckAccum::default());
        let without_note = finalize_check(&ws, &opts, noted);

        assert_eq!(with_note.warnings.len(), 1, "{:?}", with_note.warnings);
        assert!(
            without_note.warnings.is_empty(),
            "{:?}",
            without_note.warnings
        );
    }
}
