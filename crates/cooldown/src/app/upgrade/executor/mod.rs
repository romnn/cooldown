use super::lock_report::{
    AbandonedFix, ProjectLock, TrailBreak, VerifiedBatch, fix_loss_warning, kept_lock,
};
use super::{
    Held, Hold, HoldReport, LockedRelease, ProjectExecution, UpgradeAccum, UpgradeCtx, lock_key,
    update_refusal,
};
mod batch;
mod outcome;
mod planning;
mod report;
mod room;
mod transitive_gate;

use self::batch::{
    BatchEvidence, BatchOutcome, CommittedBatch, HoldAttestation, VerifiedBatchReport,
    indeterminate_trial, trial_errors,
};
use self::outcome::Provenance;
pub(crate) use self::outcome::{CopyOutcome, PlannedCopy};
pub(super) use self::planning::candidate_scope;
use self::planning::{
    EffectiveHold, admitting_cutoff, crosses_line, current_line_target, dep_resolve_ctx,
    effective_hold, fix_change, is_downgrade, line_leaving_nodes, lower_adoptable_targets,
    plan_baseline_violations, sort_planned_changes, upgrade_resolve_ctx, upgrade_view,
};
pub(crate) use self::planning::{Judged, UpgradeJudge, target_package_for};
use self::report::conflict_skip_message;
pub(super) use self::report::plan_item;
use self::transitive_gate::{
    BatchGateVerdict, admitted_crossings, insert_graph_violation, newly_introduced_violations,
    package_label,
};
pub(super) use self::transitive_gate::{unauthorized_crossings, violation_identity};
use crate::app::ProjectCtx;
use crate::app::advisories::{
    AdvisoryPackages, ClassifiedAdvisories, ProjectAdvisories, advisory_fetch_policy,
};
use crate::app::change_key::ChangeKey;
use crate::app::check::admits_exactly;
use crate::app::partition::PartitionSearch;
use crate::app::{
    FetchedRelease, SkippedInfo, TransitiveGate, UpgradeItem, Workspace, diag_from_error,
    recovery_diagnostics, stale_evaluation_skipped,
};
use cooldown_core::{
    ApplyReport, BaselineViolation, Candidate, CeilingReason, Change, DepScope, Dependency,
    Diagnostic, DiagnosticKind, EdgePolicy, FetchContext, FixHold, FixVerdict, JudgedPin,
    LockReporting, LockStatus, LockedVersion, MajorKey, MemberRef, NativeAdmissionQuery,
    NativeAssessment, NativeGateQuery, NativeGateRefusal, PackageId, PinWindows, Plan,
    ProjectMutationJournal, ProjectMutationState, Release, ResolveContext, SkipReason, Skipped,
    Status, TargetFallback, UpdateKind, Version, better_downgrade, check_pin_advised,
    check_step_advised, downgrade_candidates, evaluate_advised, evaluate_ceiling_hold_advised,
    evaluate_fix_advised, exceeds_max_major,
};
use futures::future::join_all;
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::ControlFlow;
use std::sync::Arc;

/// The individual fallback retries the writer attested it would refuse, per attempt index.
///
/// A joint fallback trial that applied exactly the accepted set leaves the writer's attestation
/// of which skipped alternatives it would skip again beside that set alone.
/// The attestation holds only while the accepted set is the one it was made against.
#[derive(Default)]
struct AttestedHolds {
    against: Option<HashSet<ChangeKey>>,
    holds: HashMap<usize, HashSet<ChangeKey>>,
}

impl AttestedHolds {
    /// Records the holds the joint trial of `attempt` attested, when it applied exactly
    /// `required`, both as the writer reports it and as the trial verified it.
    fn record(
        &mut self,
        attempt: usize,
        required: &HashSet<ChangeKey>,
        landed: &[Change],
        outcomes: &[BatchOutcome],
    ) {
        let landed: HashSet<ChangeKey> = landed.iter().map(ChangeKey::of).collect();
        let Some(attestation) = outcomes
            .first()
            .and_then(|outcome| outcome.attestation.as_ref())
        else {
            return;
        };
        if landed != *required || attestation.applied != *required {
            return;
        }
        if self.against.as_ref() != Some(required) {
            self.holds.clear();
            self.against = Some(required.clone());
        }
        self.holds.insert(attempt, attestation.holds.clone());
    }

    /// Whether the writer attested it would refuse `alternative` retried at `attempt` beside
    /// exactly `required`.
    fn covers(&self, attempt: usize, required: &HashSet<ChangeKey>, alternative: &Change) -> bool {
        self.against.as_ref() == Some(required)
            && self
                .holds
                .get(&attempt)
                .is_some_and(|holds| holds.contains(&ChangeKey::of(alternative)))
    }
}

/// The changes an upgrade plans now, and the nodes it plans once their requirers have settled.
struct PlannedUpgrade {
    changes: Vec<Change>,
    /// The undeclared nodes every requirer of which leaves its line in `changes`.
    deferred: HashSet<(String, String)>,
}

/// Whether the executor moves dependencies *forward* (`upgrade`) or *backward* to a compliant
/// version (`fix`). The trial/rollback/verify machinery is shared; only planning differs.
#[derive(Clone, Copy)]
pub(super) enum PlanMode {
    /// `upgrade`: move deps to the newest matured version — direct deps across majors when allowed,
    /// and matured in-range transitives the resolver would otherwise leave behind (a requirement
    /// only forces the minimum it needs, so a matured transitive can sit unadopted forever).
    Upgrade {
        /// How transitive deps are handled (`--transitive <mode>`): `Enforce` and `Allow` advance
        /// them, `Hide` narrows planning to direct deps.
        transitive: TransitiveGate,
    },
    /// `fix`: downgrade deps whose locked version is too fresh to the newest matured older version.
    Fix {
        /// How too-fresh transitive deps are handled (`--transitive <mode>`): `Enforce` downgrades
        /// them too, `Allow` reports but leaves them, `Hide` skips them entirely (direct-only).
        transitive: TransitiveGate,
        /// Downgrade and rewrite exact-pinned deps too (`--downgrade-pinned`); otherwise a pinned
        /// violation is left in place with a warning.
        downgrade_pinned: bool,
    },
}

impl PlanMode {
    /// The `--transitive` gate this run plans and gates under — the single source both the
    /// candidate scope and the post-apply residual gate read, so a contradictory pairing is not
    /// constructible past the mode itself.
    pub(super) const fn transitive_mode(self) -> TransitiveGate {
        match self {
            PlanMode::Upgrade { transitive } | PlanMode::Fix { transitive, .. } => transitive,
        }
    }

    /// The mode as `writer` can carry it out: `--downgrade-pinned` stays on only for a writer
    /// that [repins exact pins](cooldown_core::ToolWrite::repins_exact_pins).
    pub(super) fn for_writer(self, writer: &dyn cooldown_core::ToolWrite) -> Self {
        match self {
            PlanMode::Fix {
                transitive,
                downgrade_pinned,
            } => PlanMode::Fix {
                transitive,
                downgrade_pinned: downgrade_pinned && writer.repins_exact_pins(),
            },
            PlanMode::Upgrade { .. } => self,
        }
    }
}

/// Backstop on the `fix`/reconcile fixpoint loop: a downgrade can lower another dep's floor and
/// make it newly fixable (an umbrella module freeing its submodules), so planning re-runs after each
/// round until nothing new is planned. Real graphs converge in a few rounds; this only guards a
/// pathological cycle from looping forever.
const MAX_FIX_ROUNDS: usize = 12;

/// How far an adapter searches for the targets of one batch (see [`Plan::fast`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetSearch {
    /// Every combination the adapter knows to try.
    Exhaustive,
    /// The shortened search `upgrade --fast` selects for its forward upgrade trials.
    ///
    /// Remediation batches never take it, so reconciling a trial back within policy is searched
    /// as thoroughly as in a full run.
    Fast,
}

/// A `fix` downgrade that could not be planned, deferred so the caller emits it only once the
/// fixpoint settles — a dep held in an early round may become fixable in a later one, so its warning
/// would be stale if emitted eagerly.
struct FixWarning {
    release: LockedRelease,
    message: String,
}

/// What planning knew of a change, which tells whether a hold of it is over once the pass ends.
#[derive(Clone)]
struct PlannedMove {
    change: Change,
    /// The locked release the change moves, under its own module path for a Go move onto another
    /// major.
    release: LockedRelease,
    /// The versions a copy can be at with nothing of the change left to make: from its target on,
    /// in the order of the package's releases, and for a package no member declares, any on another
    /// major, which its requirers moved to.
    /// Empty for a downgrade, whose hold is over only once its release is gone.
    reaches: Vec<Version>,
    /// A declared package in the same release still waiting for its own window.
    cooling_companion: Option<String>,
}

/// What trying a round's rooms came to.
#[derive(Default)]
struct RoomSearch {
    outcomes: Vec<BatchOutcome>,
    /// Whether one of the rooms landed, which ends the search.
    landed: bool,
    /// The pins the rooms that did not land leave held.
    warnings: Vec<FixWarning>,
}

/// One round of `fix` planning: downgrades, unfixable violations, and metadata failures.
struct FixPlan {
    plan: Vec<Change>,
    changes: Vec<Change>,
    rejected: Vec<RejectedUpgrade>,
    warnings: Vec<FixWarning>,
    /// The rollbacks that re-enter an advisory, each told as the step of its planned change and
    /// keyed by that change.
    ///
    /// Handed to the batch apply, which records each note only once its change's landing is
    /// verified (the committed-batch seam) — published at plan time, a note would survive a
    /// rejected apply or a restored batch and claim a rollback that never happened.
    /// Even then the note is a fix the change abandoned, warned of from the lock the run leaves
    /// (see [`AbandonedFix`](super::lock_report::AbandonedFix)).
    /// They never mark the run incomplete: the change each one annotates did apply.
    ///
    /// Keyed by [`ChangeKey`] — source version included — because two coexisting
    /// copies of one package can converge on the same rollback target while only one of them
    /// re-enters the advisory.
    notes: HashMap<ChangeKey, String>,
    /// The pins the resolved graph holds, whose rooms a round searches only once its changes
    /// land nothing.
    held: HeldPins,
    errors: Vec<Diagnostic>,
}

/// What a batch's committed rows carry beyond its changes.
#[derive(Default)]
struct BatchProvenance {
    /// The advisory-rollback steps parked for the batch's changes, keyed by the change each one
    /// describes ([`FixPlan::notes`]); a note whose change never verifiably lands is dropped
    /// with the batch, so a rejected apply or a restored batch cannot publish a claim about a
    /// mutation that never happened.
    notes: HashMap<ChangeKey, String>,
    /// The too-fresh package a room batch makes room for. The batch then lands whole or not at
    /// all, and each of its other rows names the package.
    made_room_for: Option<String>,
}

/// The requirer downgrades `fix` tries for one graph-held pin, each with the pin's own
/// downgrade, when a round's ordinary changes land nothing.
struct RoomPlan {
    held: String,
    /// The rooms in the order to try them, each one batch.
    proposals: Vec<RoomProposal>,
    /// The warning the pin is held with when the resolver refuses every proposal.
    refused: FixWarning,
    /// The warning the pin is held with when its proposals are not all tried.
    untried: FixWarning,
}

struct RoomProposal {
    changes: Vec<Change>,
    notes: Vec<(ChangeKey, String)>,
}

/// One dependency as a fix round evaluated it: its releases, its verdict, and its advisories.
type EvaluatedDep<'p> = (
    Dependency,
    Vec<Release>,
    FixVerdict,
    Option<ClassifiedAdvisories<'p>>,
);

/// One dependency of a round's graph as the room search reads it, with its releases.
type HeldDep = (Dependency, Vec<Release>);

/// The too-fresh pins a round's resolved graph holds, beside the round's graph.
#[derive(Default)]
struct HeldPins {
    /// The round's evaluated dependencies, kept only when it holds a pin.
    graph: Vec<HeldDep>,
    pins: Vec<GraphHeldPin>,
}

impl HeldPins {
    /// Each pin's warning without a room search, for a round that searches none.
    fn unsearched(&self) -> Vec<FixWarning> {
        self.pins
            .iter()
            .filter_map(|pin| {
                let (dep, releases) = self.graph.get(pin.index)?;
                Some(pin.warning(dep, releases, None))
            })
            .collect()
    }

    /// The locked release of each pin.
    fn releases(&self) -> impl Iterator<Item = LockedRelease> {
        self.pins.iter().filter_map(|pin| {
            let (dep, _) = self.graph.get(pin.index)?;
            Some(LockedRelease::of(dep))
        })
    }
}

/// What a stalled round's room search planned: the rooms to try and the pins' warnings.
#[derive(Default)]
struct RoundRooms {
    rooms: Vec<RoomPlan>,
    warnings: Vec<FixWarning>,
    errors: Vec<Diagnostic>,
}

/// A too-fresh pin the resolved graph holds, waiting for its room search.
struct GraphHeldPin {
    /// Its position in the round's graph ([`HeldPins::graph`]).
    index: usize,
    /// The newest older version that would do, which the graph excludes.
    excluded: Version,
    effective: EffectiveHold,
}

impl GraphHeldPin {
    /// The warning the pin is held with, saying why `fix` could not move its requirers when
    /// `obstacle` does.
    fn warning(
        &self,
        dep: &Dependency,
        releases: &[Release],
        obstacle: Option<&str>,
    ) -> FixWarning {
        graph_hold_warning(dep, releases, &self.effective, &self.excluded, obstacle)
    }
}

/// The tool's per-release requirements, read through the workspace for the room search.
struct WorkspaceAdmission<'a> {
    ws: &'a Workspace,
    reader: &'a dyn cooldown_core::ToolRead,
}

impl room::Admission for WorkspaceAdmission<'_> {
    async fn admitting(
        &self,
        requirer: &PackageId,
        dependency: &PackageId,
        version: &Version,
    ) -> cooldown_core::Result<Option<Vec<Version>>> {
        self.ws
            .releases_admitting(self.reader, requirer, dependency, version)
            .await
    }
}

/// What limits the rooms a fix round makes. In `upgrade`'s reconcile, rooms are made only for
/// the violations in `rooms_for`, those absent at the start of the upgrade, and a planned package
/// never moves below its version at the start of the trial, which `trial` has.
#[derive(Clone, Copy)]
struct RoomLimits<'a> {
    rooms_for: Option<&'a HashSet<BaselineViolation>>,
    trial: &'a [Change],
}

/// The most rooms `fix` tries for one held pin in a round, newest held version first.
const MAX_ROOM_TRIALS: usize = 3;

/// The step of a rollback that re-enters an advisory the current pin escapes — a security bump
/// `fix` is about to undo because the bump is younger than even the security window — for the
/// warning that the fix is gone.
///
/// A warning, not a hold: `fix` exists to make `check` pass and the feed is explicitly not a
/// vulnerability gate, so the verdict is unchanged and the user decides (`baseline` the pin to
/// keep it, or accept the rollback).
/// Silence is the one thing that would be wrong.
///
/// The message matches the run's mood: a dry run *would* roll the pin back, a real run *is*
/// rolling it back — and even then the caller holds the note until the rollback verifiably
/// lands (see [`FixPlan`]'s `notes`).
fn reintroduction_step(
    dep: &Dependency,
    releases: &[Release],
    target: &Version,
    advisories: Option<&cooldown_core::AdvisoryContext<'_>>,
    dry_run: bool,
) -> Option<String> {
    let advisories = advisories?;
    let release_of = |version: &Version| releases.iter().find(|rel| rel.version == *version);
    let (current, target) = (release_of(&dep.current)?, release_of(target)?);
    let reintroduced =
        cooldown_core::advisories_reintroduced_by(advisories.advisories, current, target);
    let ids: Vec<&str> = reintroduced
        .iter()
        .map(|advisory| advisory.id.as_str())
        .collect();
    if ids.is_empty() {
        return None;
    }
    let rollback = if dry_run {
        format!("would roll it back to {}, re-entering", target.version)
    } else {
        format!("rolling it back to {} re-enters", target.version)
    };
    Some(format!(
        "{}@{} is younger than its cooldown; {rollback} {}",
        dep.package.name,
        dep.current,
        ids.join(", ")
    ))
}

/// What `fix` does with one too-fresh pin.
enum FixStep {
    /// Downgrade the pin to this version.
    Downgrade(Version),
    /// The resolved graph excludes this version, the newest older one that would do: only moving
    /// the requirers that hold the pin reaches it.
    GraphHeld(Version),
    /// Leave the pin in place, with the warning saying why.
    Hold(FixWarning),
    /// Leave the pin in place without a word.
    Leave,
}

/// What the run's options let `fix` do with a too-fresh pin.
#[derive(Clone, Copy)]
struct FixAuthority {
    transitive: TransitiveGate,
    downgrade_pinned: bool,
}

/// Decides what `fix` does with the too-fresh `dep`: downgrade it to its target, or leave it in
/// place with the deferred warning `fix` surfaces once the fixpoint settles — a dep held in an
/// early round may become fixable in a later one.
///
/// `immovable` is what prevents the run from downgrading `dep`, and `repins_exact_pins` whether the
/// writer repins an exact pin ([`ToolWrite::repins_exact_pins`]).
fn fix_step(
    dep: &Dependency,
    fix: &FixVerdict,
    immovable: Option<room::Immovable>,
    repins_exact_pins: bool,
) -> FixStep {
    let pin = format!("{}@{}", dep.package.name, dep.current);
    let hold = |message: String| {
        FixStep::Hold(FixWarning {
            release: LockedRelease::of(dep),
            message,
        })
    };
    match immovable {
        // `check` passes an acknowledged version, and an unselected one is not this run's to report.
        Some(room::Immovable::Acknowledged | room::Immovable::Unselected) => {
            return FixStep::Leave;
        }
        // `--transitive allow` leaves a too-fresh transitive in place (still reported).
        // `hide` never reaches here — transitives aren't in scope.
        Some(room::Immovable::TransitiveAllowed) => {
            return hold(format!(
                "{pin} is younger than its cooldown; left in place by --transitive allow"
            ));
        }
        Some(room::Immovable::Pinned) => {
            // An exact pin is a deliberate choice: warn and leave it unless `--downgrade-pinned`,
            // which is no remedy where the writer cannot repin it.
            let remedy = if repins_exact_pins {
                "downgrade it manually or rerun with --downgrade-pinned"
            } else {
                "lower the pin in its manifest to downgrade it"
            };
            return hold(format!(
                "{pin} is pinned and younger than its cooldown; {remedy}"
            ));
        }
        None => {}
    }
    if let Some(target) = &fix.target {
        return FixStep::Downgrade(target.clone());
    }
    let reason = match &fix.held {
        Some(FixHold::Graph(excluded)) => return FixStep::GraphHeld(excluded.clone()),
        Some(FixHold::Yanked) => "every eligible older version that has matured is yanked",
        Some(FixHold::Ineligible) => {
            "no older version that has matured is eligible (on another major, a prerelease, or past a declared bound)"
        }
        Some(FixHold::NoneMatured) | None => "no older version is known to have matured",
    };
    hold(format!(
        "{pin} is younger than its cooldown and {reason}; `baseline` it or wait"
    ))
}

/// The warning `fix` holds a graph-held pin with: the requirer whose requirement excludes
/// `excluded`, and `obstacle`, why `fix` could not move the requirers itself.
fn graph_hold_warning(
    dep: &Dependency,
    releases: &[Release],
    effective: &EffectiveHold,
    excluded: &Version,
    obstacle: Option<&str>,
) -> FixWarning {
    let pin = format!("{}@{}", dep.package.name, dep.current);
    let excluded = format!("{excluded}, the newest matured release fix could move to");
    let obstacle = obstacle
        .map(|obstacle| format!(", and {obstacle}"))
        .unwrap_or_default();
    // Attribution names the genuine obstacle: a compliant requirer whose requirement excludes
    // that version.
    let message = match effective.strictest_holder(releases) {
        Some(holder) => format!(
            "{pin} is younger than its cooldown, but {} {} requires `{}`, which excludes {excluded}{obstacle}; baseline it or relax that dependency",
            holder.requirer, holder.requirer_version, holder.requirement
        ),
        None => format!(
            "{pin} is younger than its cooldown, but the resolved graph excludes {excluded}{obstacle}; baseline it or relax the dependency forcing it"
        ),
    };
    FixWarning {
        release: LockedRelease::of(dep),
        message,
    }
}

/// Drops the `candidates` of `dep` below where `upgrade`'s trial found its copy: below the highest
/// start among the `trial`'s changes that end or start on the copy's compatibility line. Whichever
/// of them produced the copy started no higher, so the copy never moves below its own start,
/// however an earlier round moved it on that line; a start the releases do not know drops them
/// all.
fn floor_at_trial_start(
    dep: &Dependency,
    releases: &[Release],
    trial: &[Change],
    candidates: &mut Vec<Version>,
) {
    let release = |version: &Version| releases.iter().find(|release| release.version == *version);
    let Some(line) = release(&dep.current).map(|release| &release.major) else {
        return;
    };
    let on_line =
        |version: &Version| release(version).is_some_and(|release| release.major == *line);
    let mut floor = None;
    for change in trial.iter().filter(|change| {
        change.package == dep.package && (on_line(&change.from) || on_line(&change.to))
    }) {
        let Some(start) = release(&change.from).map(|release| &release.order) else {
            candidates.clear();
            return;
        };
        floor = floor.max(Some(start));
    }
    if let Some(floor) = floor {
        candidates
            .retain(|candidate| release(candidate).is_some_and(|release| release.order >= *floor));
    }
}

/// Why the room search could not move the requirers of a graph-held pin, as its warning says.
fn blocked_obstacle(blocked: &room::Blocked) -> String {
    use room::{Blocked, Immovable};
    match blocked {
        Blocked::OutOfScope((name, version))
        | Blocked::Immovable((name, version), Immovable::Unselected) => {
            format!("{name} {version} is not among the dependencies fix may move")
        }
        Blocked::Immovable((name, version), Immovable::Pinned) => {
            format!("{name} {version} is pinned (rerun with --downgrade-pinned to move it)")
        }
        Blocked::Immovable((name, version), Immovable::TransitiveAllowed) => {
            format!("--transitive allow leaves {name} {version} in place")
        }
        Blocked::Immovable((name, version), Immovable::Acknowledged) => {
            format!("the baseline acknowledges {name} {version}")
        }
        Blocked::NoRelease((name, version)) => {
            format!("no release of {name} older than {version} that has matured admits it")
        }
    }
}

struct MutationTerminated;

type MutationFlow = ControlFlow<MutationTerminated>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProjectRunStatus {
    Complete,
    Terminated,
}

/// Where in a project's run the dependency graph is being read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GraphRead {
    /// The first read, before anything about the project has been staged or written.
    Initial,
    /// A re-read after a round of the trial applied changes.
    Replan,
}

enum UpgradeTrialResult {
    Settled(Box<VerifiedTrial>),
    Blocked(TrialBlock),
    Aborted(Vec<BatchOutcome>),
}

/// The files and evidence of one resolution, including any reconciliation and native edits.
struct VerifiedTrial {
    files: ProjectMutationState,
    graph: Arc<Vec<Dependency>>,
    state: TrialState,
    outcomes: Vec<BatchOutcome>,
    landed: Vec<Change>,
    superseded: Vec<Change>,
}

impl VerifiedTrial {
    fn settled(&self, change: &Change) -> bool {
        contains_upgrade(&self.landed, change) || contains_upgrade(&self.superseded, change)
    }
}

#[derive(Clone)]
enum TrialBlock {
    Policy(PolicyResidual),
    Held(SkippedInfo),
}

impl TrialBlock {
    fn reject(self, change: Change) -> RejectedUpgrade {
        RejectedUpgrade {
            change,
            block: self,
        }
    }
}

/// The policy violations a trial's graph introduces beyond its fixed baseline.
#[derive(Clone, Default)]
struct PolicyResidual {
    /// Pins younger than their cooldown that reconciliation could not mature down.
    cooldown: Vec<BaselineViolation>,
    /// Versions outside their package's configured `max-major` that nothing authorized (see
    /// [`admitted_crossings`]).
    max_major: Vec<BaselineViolation>,
    /// Declared packages on another major than before, which takes `--major`.
    major_steps: Vec<BaselineViolation>,
}

impl PolicyResidual {
    fn is_empty(&self) -> bool {
        self.cooldown.is_empty() && self.max_major.is_empty() && self.major_steps.is_empty()
    }
}

/// A held candidate with the policy violations or native resolver explanation from its trial.
struct RejectedUpgrade {
    change: Change,
    block: TrialBlock,
}

impl RejectedUpgrade {
    /// Whether the resolver held the candidate, which other moves beside it can change.
    fn held_by_resolver(&self) -> bool {
        matches!(&self.block, TrialBlock::Held(skip) if matches!(
            skip.reason, SkipReason::ResolverConflict | SkipReason::GraphCeilingHeld
        ))
    }
}

/// The alternative targets of one planned change, in the order they are retried.
struct FallbackTargets {
    /// Older targets on the planned target's line, newest first.
    lower: Vec<Change>,
    /// The newest target on the current version's line, when the planned target leaves it.
    current_line: Option<Change>,
    /// Whether the planned target leaves the current version's line.
    leaves_line: bool,
}

struct UpgradeSearch {
    plan: Vec<Change>,
    baseline: TrialState,
    graph: Arc<Vec<Dependency>>,
    rollback: TrialRollback,
    best: Option<Box<VerifiedTrial>>,
    /// The candidates still without a landed target, which the fallbacks retry.
    rejected: Vec<RejectedUpgrade>,
    /// The candidates of which an older release landed: nothing retries them, and the report still
    /// says why the planned one was refused.
    lowered: Vec<RejectedUpgrade>,
}

impl UpgradeSearch {
    fn accepted(&self) -> &[Change] {
        self.best.as_ref().map_or(&[], |trial| &trial.landed)
    }

    /// Keep a verified resolution until another preserves its moves and adds one.
    /// A superseded copy has left the graph, so there is no move left to preserve.
    fn consider(
        &mut self,
        mut trial: Box<VerifiedTrial>,
        planned: &HashMap<ChangeKey, PlannedMove>,
    ) -> Result<bool, TrialBlock> {
        let accepted = self.accepted();
        // Earlier passes have already written their moves. The final graph can
        // still answer an upgrade if the last requirer of that copy left.
        let lost = accepted
            .iter()
            .find(|change| !trial.settled(change))
            .or_else(|| {
                self.baseline.landed.iter().find(|change| {
                    !planned
                        .get(&ChangeKey::of(change))
                        .is_some_and(|earlier| upgrade_answered(earlier, &self.graph, &trial.graph))
                })
            });
        if let Some(lost) = lost {
            return Err(TrialBlock::Held(SkippedInfo {
                reason: SkipReason::ResolverConflict,
                message: format!(
                    "its trial did not keep the accepted move of {} {} → {}",
                    lost.package.name, lost.from, lost.to
                ),
                offending: Some(lost.package.name.clone()),
            }));
        }
        let improved = trial
            .landed
            .iter()
            .any(|change| !contains_upgrade(accepted, change));
        if improved || self.best.is_none() {
            // The original group owns its holds, even if a fallback held another target too.
            // Reconciliation keeps its own rows.
            if let Some(batch) = trial.outcomes.first_mut() {
                batch.items.retain(|item| item.skipped.is_none());
            }
            self.best = Some(trial);
        }
        Ok(improved)
    }

    /// Drops the holds that the verified resolution answers, by the rule of the final report.
    fn drop_answered(&mut self, planned: &HashMap<ChangeKey, PlannedMove>) {
        if let Some(best) = &self.best {
            self.rejected.retain(|item| {
                !planned
                    .get(&ChangeKey::of(&item.change))
                    .is_some_and(|planned| upgrade_answered(planned, &self.graph, &best.graph))
            });
        }
    }
}

/// What one residual-gate pass found in the locked graph.
#[derive(Default)]
struct GraphGate {
    /// The too-fresh, non-baselined violations, each mapped to whether a conservative `fix` gate
    /// can prove it reducible.
    violations: HashMap<BaselineViolation, bool>,
    /// The violations `--transitive allow` or `hide` leaves in place: those of packages the project
    /// does not declare.
    waived: HashSet<BaselineViolation>,
    /// Every locked version outside its package's configured `max-major`.
    ceiling_crossings: HashSet<BaselineViolation>,
    /// Every declared package the upgrade moved to another major without `--major`.
    major_steps: HashSet<BaselineViolation>,
    /// Every locked version the pass judged, by package.
    locked: LockedPins,
    /// Every locked registry version with the gate's verdict on it, collected only for a writer
    /// that records native admissions (see [`accepts_native_admissions`]).
    ///
    /// [`accepts_native_admissions`]: cooldown_core::ToolWrite::accepts_native_admissions
    pins: Vec<JudgedPin>,
}

/// The step of a package is judged by its name and version, whichever index a copy comes from.
fn declaration_id(dep: &Dependency) -> PackageId {
    dep.package.clone().with_index(None)
}

/// The locked versions of a graph, by package.
type LockedPins = HashMap<PackageId, Vec<LockedPin>>;

/// One locked version, as the start of a step an upgrade makes.
struct LockedPin {
    version: Version,
    major: MajorKey,
    direct: bool,
}

/// What the policy holds against the step an upgrade made a package take.
#[derive(Default)]
struct StepVerdict {
    /// Whether a declared package left the majors it was declared on, without `--major`.
    crosses_major: bool,
    /// The verdict on the version for a step of its kind, when it is too young for one.
    young: Option<cooldown_core::PinVerdict>,
}

/// A residual-gate pass and the writer's native assessment of the graph it judged.
struct JudgedGraph {
    gate: GraphGate,
    native: NativeAssessment,
}

/// The evolving per-project state during upgrade trials.
#[derive(Clone)]
struct TrialState {
    /// Installed moves need protection in later searches, but must not be requested again.
    landed: Arc<Vec<Change>>,
    /// In-cooldown, non-baselined pins present before the next trial.
    baseline_violations: HashSet<BaselineViolation>,
    /// Those of them that the transitive mode leaves in place (see [`GraphGate::waived`]).
    waived_violations: HashSet<BaselineViolation>,
    /// Locked versions outside their package's configured `max-major` before the next trial.
    ///
    /// Kept apart from [`baseline_violations`](Self::baseline_violations), which also reaches the
    /// adapters as [`Plan::baseline_violations`]: a version outside its ceiling is not one.
    ceiling_crossings: HashSet<BaselineViolation>,
    /// The versions outside a configured `max-major` the run authorizes (see
    /// [`admitted_crossings`]).
    allowed_crossings: HashSet<BaselineViolation>,
    /// Declared packages on another major than the run found them on, without `--major`.
    major_steps: HashSet<BaselineViolation>,
    /// Whether the last committed batch introduced transitive cooldown violations to reconcile.
    reconcile_needed: bool,
}

/// The pre-trial journal paired with the exact cooldown-produced state it may replace.
#[derive(Default)]
enum TrialRollback {
    #[default]
    Empty,
    Captured {
        journal: ProjectMutationJournal,
        expected: ProjectMutationState,
    },
}

impl TrialRollback {
    fn preserve(&mut self, journal: &ProjectMutationJournal) -> cooldown_core::Result<()> {
        // The journal's preimage is what cooldown owns, while the disk may already hold an edit
        // made since the journal was captured, which a rollback must refuse rather than adopt.
        let state = journal.state_for(journal)?;
        match self {
            TrialRollback::Captured {
                journal: rollback,
                expected,
            } => {
                // A file an earlier batch of the trial left must still read as it left it, or a
                // trial restore would write the trial's preimage over the change made since.
                expected.ensure_continued_by(journal)?;
                preserve_rollback_entries(rollback, journal)?;
                expected.extend_missing(state)?;
            }
            TrialRollback::Empty => {
                *self = TrialRollback::Captured {
                    journal: journal.clone(),
                    expected: state,
                };
            }
        }
        Ok(())
    }

    fn accept(&mut self, state: ProjectMutationState) -> cooldown_core::Result<()> {
        let TrialRollback::Captured { expected, .. } = self else {
            return Err(cooldown_core::CoreError::System(
                "cannot accept a trial before preserving its rollback state".to_string(),
            ));
        };
        expected.replace(state)
    }

    fn restore(&mut self) -> cooldown_core::Result<()> {
        match self {
            TrialRollback::Empty => Ok(()),
            TrialRollback::Captured { journal, expected } => expected.restore_journal(journal),
        }
    }

    fn install(&mut self, winner: &mut VerifiedTrial) -> cooldown_core::Result<()> {
        let Self::Captured { journal, expected } = self else {
            return Err(cooldown_core::CoreError::System(
                "cannot install a trial without its journal".to_string(),
            ));
        };
        for baseline in winner
            .outcomes
            .iter()
            .filter_map(|batch| batch.baseline.as_ref())
        {
            baseline.validate(&winner.files, journal)?;
        }
        // A later trial may have touched more paths, which the winner left at their baseline.
        if winner.files.files().len() < journal.files().len() {
            winner.files.extend_missing(journal.state_for(journal)?)?;
        }
        cooldown_core::interrupt::ensure_not_requested("installing the verified trial")?;
        journal.install_if_unchanged(expected, &winner.files)
    }

    /// The state the trial's files are expected in: what its batches left, or the preimage once
    /// it was restored.
    fn expected(&self) -> Option<&ProjectMutationState> {
        match self {
            TrialRollback::Empty => None,
            TrialRollback::Captured { expected, .. } => Some(expected),
        }
    }
}

/// The cohesive per-project upgrade state machine: dependency discovery, planning, group trials,
/// rollback, and final verification.
pub(super) struct ProjectUpgradeExecutor<'a, 'b> {
    ws: &'a Workspace,
    ctx: UpgradeCtx<'b>,
    project_label: String,
    mode: PlanMode,
    acc: &'a mut UpgradeAccum,
    lock_refreshed_by_apply: bool,
    /// Adapter-owned edge state before the run's first mutation of this project's lock, which
    /// the final edge normalization measures from.
    initial_edge_snapshot: Option<Vec<u8>>,
    /// Run-level lock baseline shared with duplicate guards.
    initial_duplicate_snapshot: Option<std::sync::Arc<[u8]>>,
    /// Correction provenance from committed batches, pending validation against the final lock.
    committed_edge_rebinds: Vec<cooldown_core::EdgeRebind>,
    /// Packages whose only requirement is a manifest constraint with no lock entry (a build backend).
    /// Their floor raise has no lock interaction, so they are applied in their own batch — a lock
    /// conflict elsewhere in the same run must not roll back (and mislabel) an independent adoption.
    manifest_only: HashSet<PackageId>,
    /// The workspace members the scope and exclude policy dropped from this project's rows, handed
    /// to every batch as [`Plan::excluded_members`] so the adapter neither moves them nor counts
    /// their declarations as workspace evidence.
    excluded_members: Vec<MemberRef>,
    /// The pass's evidence for its writer's lock, if the writer writes one, handed to the run's
    /// accumulator when the pass ends.
    ///
    /// Boxed because the pass holds the executor by value across its awaits, and the trial
    /// futures must fit a small thread stack.
    lock: Option<Box<ProjectLock>>,
    /// The security provenance of planned changes.
    ///
    /// The report's rows are built from [`Change`]s, which carry no policy provenance, so the
    /// advisory evidence that made a target adoptable is parked here rather than pushed into the
    /// apply instruction.
    /// Keyed by [`ChangeKey`], source version included: two coexisting copies of one package can
    /// converge on the same target while an advisory affects only one copy's current version,
    /// and only that copy's row is security-relevant.
    security_by_change: HashMap<ChangeKey, crate::app::SecurityInfo>,
    /// The cutoff each planned change's target was admitted under, parked beside the plan for the
    /// same reason as [`security_by_change`](Self::security_by_change) and handed to the adapter
    /// as [`Plan::target_cutoffs`].
    cutoff_by_change: HashMap<ChangeKey, Option<jiff::Timestamp>>,
    /// The policy every batch hands the adapter for what a resolve moves beyond its targets, built
    /// once for the project's execution.
    pin_policy: std::sync::Arc<cooldown_core::PinPolicy>,
    /// The alternative targets of each planned change, as the writer's [`TargetFallback`] selects
    /// them.
    ///
    /// Alternatives reuse the original planning evidence across trials.
    /// They are only ever read from here: they come from the graph the planner read, never from a
    /// trial that already moved it.
    fallback_changes: HashMap<ChangeKey, FallbackTargets>,
    /// The advisory relevance of locked pins, keyed by `(name, version, registry)`, captured on
    /// every residual-gate pass ([`graph_violations`](Self::graph_violations)).
    ///
    /// [`security_by_change`](Self::security_by_change) covers only rows the planner produced;
    /// a resolver-induced collateral change has no planned row, so its report provenance — and
    /// its rollback warning, when the resolver rolls a fix back as consistency churn — comes
    /// from what the gate already computed about the graph's pins: the pre-batch pass covered
    /// every `from` version, the post-batch pass every `to`. Entries for versions no longer
    /// locked are never looked up again; they are not pruned.
    pin_security: HashMap<PinSecurityKey, cooldown_core::SecurityRelevance>,
    /// Advisories that positively affect a locked pin (an enumerated-affected or orderable-range
    /// match), captured alongside [`pin_security`](Self::pin_security) on every gate pass.
    ///
    /// The forward half of fix-loss detection: a committed move off an exact fix version warns
    /// *forward* only when the landing version is provably affected again (an OSV range that
    /// reintroduces the vulnerability). Without this positive evidence, either every routine
    /// upgrade past a fix boundary would warn or none would.
    pin_affected: HashMap<PinSecurityKey, Vec<cooldown_core::AdvisoryId>>,
    /// The dependency set the most recent residual-gate pass read — the post-apply graph, by
    /// the time a batch report is being committed.
    ///
    /// [`capture_reintroduction_evidence`](Self::capture_reintroduction_evidence) needs the
    /// *dependency* (identity, spelling) behind a committed change's landing version to
    /// re-classify its advisories against a full release list; the gate already materialized
    /// exactly that set, so it is kept instead of re-reading the graph.
    last_gate_graph: Arc<Vec<Dependency>>,
    /// The graph the pass began with.
    starting_graph: Arc<Vec<Dependency>>,
    /// The locked versions an upgrade began with, which every step it makes starts from.
    ///
    /// Empty under `fix`, whose moves lead away from too-young versions rather than to new ones.
    starting_pins: LockedPins,
    /// The too-young versions an upgrade began with, and so did not introduce, even where one
    /// batch drops a version and a later one brings it back.
    starting_violations: HashSet<BaselineViolation>,
    /// What planning knew of each change, under every key a row of it can carry.
    planned_moves: HashMap<ChangeKey, PlannedMove>,
    /// The graph the pass left, once it ran to its end.
    left_graph: Option<Arc<Vec<Dependency>>>,
    /// The warnings that say what the pass held.
    held_warnings: Vec<Hold>,
    /// See [`Held::brought_in`].
    brought_in: Vec<Hold>,
    /// The candidates whose search for a target came to an end.
    searched: HashSet<ChangeKey>,
    /// Advisory-package identities a top-up tried and could not cover.
    ///
    /// A feed that just failed will fail the same way next round, so retrying would re-query it
    /// and repeat its warning once per round. (Stale top-up data is not a failure: it merges
    /// annotate-only — see [`ProjectAdvisories`]'s flag-only handling.)
    top_up_declined: HashSet<String>,
    /// Package names already reported as carrying no advisory identity (source not provably in
    /// the ecosystem), seeded by the initial fetch's exclusions.
    ///
    /// A re-lock can introduce an unproven package mid-run; it is safely never queried, but the
    /// narrowed coverage must be said out loud exactly once — the gate re-reads the graph every
    /// pass, so without this set the same package would warn every round (or, before it
    /// existed, never).
    unproven_reported: HashSet<String>,
    /// The project's fetched advisories, set once before planning.
    ///
    /// Advising the planner AND the graph gate from the same data is load-bearing under the
    /// shorten mode: a freshly-adopted security fix is itself a young pin, so an unadvised
    /// residual gate would immediately roll back the very change the advised planner just made.
    /// `Arc` so the per-round borrow of the planning loops is a refcount bump, not a deep copy
    /// of the advisory map.
    advisories: Option<std::sync::Arc<ProjectAdvisories>>,
    /// The canonical shared files the project's write guard leases for the whole run, which
    /// bound the shared files a source mutation may journal.
    leased_shared_files: Vec<camino::Utf8PathBuf>,
    /// How young each violation the residual gate met was against its window, as
    /// `<age>/<window>` in [`compact_duration`]'s units, such as `3d/7d` or `5h/12h`.
    ///
    /// A residual hold names its offender with this detail; like
    /// [`pin_security`](Self::pin_security), entries for versions no longer locked are never
    /// looked up again and are not pruned.
    violation_ages: HashMap<BaselineViolation, String>,
    /// The publish time of every locked registry version a gate pass judged, collected only for
    /// a writer that records native admissions, which lets the native gate skip a lock it has
    /// nothing to refuse in (see [`NativeGateQuery::published`]).
    ///
    /// A version's publish time never changes, so entries from earlier passes stay valid.
    published_times: HashMap<LockedVersion, jiff::Timestamp>,
    /// What the writer's native gate makes of the lock the run starts from, asked once, with the
    /// first batch (see [`judge_starting_lock`](Self::judge_starting_lock)).
    starting_verdict: StartingVerdict,
    /// The first-plan copy each tried change moves, traced only while `outdated`'s dry run
    /// collects what the pass settled (see [`settle_copies`](Self::settle_copies)).
    provenance: Provenance,
}

/// The writer's native gate's verdict on the lock a run starts from.
#[derive(Debug)]
enum StartingVerdict {
    /// Not asked yet, or never, for a writer without a native gate.
    Unasked,
    /// Every version the gate refuses there, none when it accepts the lock.
    ///
    /// The tool's own window made them unacceptable, so each earns an exact exemption while the
    /// lock still holds it.
    /// The run did not bring them in, so a trial's native verdict counts only the others, as the
    /// residual gate counts only the violations absent at the start; a version a trial makes the
    /// gate refuse anew, such as one whose inherited exemption a newly written list masks, still
    /// counts.
    Refused(HashSet<LockedVersion>),
    /// The verdict could not be read in full, so no version is known to have been refused before
    /// the run: none earns an exemption on that verdict, and every refusal a trial meets counts.
    Incomplete,
}

impl StartingVerdict {
    /// The versions the gate refuses in the starting lock, when its verdict was read in full.
    fn refused(&self) -> Option<&HashSet<LockedVersion>> {
        match self {
            StartingVerdict::Refused(versions) => Some(versions),
            StartingVerdict::Unasked | StartingVerdict::Incomplete => None,
        }
    }
}

impl<'a, 'b> ProjectUpgradeExecutor<'a, 'b> {
    pub(super) fn new(
        ws: &'a Workspace,
        ctx: UpgradeCtx<'b>,
        mode: PlanMode,
        acc: &'a mut UpgradeAccum,
    ) -> Self {
        let pin_policy = std::sync::Arc::new(cooldown_core::PinPolicy {
            layers: ctx.pctx.policy.layers.clone(),
            tool: ctx.pctx.tool,
            project: ctx.pctx.rel_path.clone(),
        });
        let lock = match ctx.writer.lock_reporting() {
            LockReporting::Paired { lock } | LockReporting::Unpaired { lock } => {
                // A source lock is read again once the run ends, while a preview's copy is gone
                // by then and an isolated trial's publication reports its own trail.
                let root = matches!(ctx.access, ProjectExecution::Source)
                    .then_some(ctx.pctx.project.root.as_path());
                Some(Box::new(ProjectLock::new(ctx.pctx, lock, root)))
            }
            LockReporting::NoLock => None,
        };
        ProjectUpgradeExecutor {
            ws,
            project_label: ctx.pctx.rel_path.to_string(),
            mode,
            ctx,
            acc,
            lock_refreshed_by_apply: false,
            initial_edge_snapshot: None,
            initial_duplicate_snapshot: None,
            committed_edge_rebinds: Vec::new(),
            manifest_only: HashSet::new(),
            excluded_members: Vec::new(),
            lock,
            security_by_change: HashMap::new(),
            cutoff_by_change: HashMap::new(),
            pin_policy,
            fallback_changes: HashMap::new(),
            pin_security: HashMap::new(),
            pin_affected: HashMap::new(),
            last_gate_graph: Arc::default(),
            starting_graph: Arc::default(),
            starting_pins: HashMap::new(),
            starting_violations: HashSet::new(),
            planned_moves: HashMap::new(),
            left_graph: None,
            held_warnings: Vec::new(),
            brought_in: Vec::new(),
            searched: HashSet::new(),
            top_up_declined: HashSet::new(),
            unproven_reported: HashSet::new(),
            advisories: None,
            leased_shared_files: Vec::new(),
            violation_ages: HashMap::new(),
            published_times: HashMap::new(),
            starting_verdict: StartingVerdict::Unasked,
            provenance: Provenance::default(),
        }
    }

    fn record_leased_shared_files(
        &mut self,
        guard: Option<&crate::app::lock::ProjectAccessWriteGuard>,
    ) {
        self.leased_shared_files = guard
            .map(|guard| guard.shared_files().map(ToOwned::to_owned).collect())
            .unwrap_or_default();
    }

    pub(super) fn run(&mut self) -> impl std::future::Future<Output = ProjectRunStatus> {
        // Keep the executor's async state out of project orchestration and tracing wrappers.
        Box::pin(async move {
            let status = self.run_inner().await;
            self.settle_pass().await;
            self.report_lock();
            status
        })
    }

    /// Settles what the pass did with each copy its first plan read, from the graph the pass
    /// left, when `outdated`'s dry run collects it and a plan ran.
    async fn settle_copies(&mut self) {
        if self
            .acc
            .facts
            .as_ref()
            .is_none_or(|facts| facts.copies.is_none())
        {
            return;
        }
        let graph = self.final_graph().await;
        let UpgradeAccum {
            facts,
            items,
            errors,
            ..
        } = &mut *self.acc;
        if let Some(copies) = facts.as_mut().and_then(|facts| facts.copies.as_mut()) {
            outcome::settle(copies, &self.provenance, items, errors, graph.as_deref());
        }
    }

    /// Settles what the pass held against the graph it left, since a move of the pass can have
    /// answered a hold after it was decided.
    ///
    /// A pass that broke off or could not read that graph keeps all of its holds.
    async fn settle_pass(&mut self) {
        if let Some(graph) = &self.left_graph {
            self.acc.items.retain(|item| {
                item.skipped.is_none()
                    || item.downgrade
                    || self
                        .planned_moves
                        .get(&ChangeKey::of_item(item))
                        .is_none_or(|planned| {
                            !upgrade_answered(planned, &self.starting_graph, graph)
                        })
            });
        }
        // Both reports read the holds that survived the final graph.
        self.settle_copies().await;
        let rows = self.acc.items.extract_if(.., |item| item.skipped.is_some());
        let held: Vec<_> = rows.collect();
        self.note_fast_holds(&held);
        let mut holds = std::mem::take(&mut self.held_warnings);
        holds.extend(held.into_iter().map(|mut item| {
            let planned = self.planned_moves.get(&ChangeKey::of_item(&item));
            if let Some(note) = planned.and_then(|plan| plan.cooling_companion.as_ref())
                && let Some(skip) = &mut item.skipped
                && matches!(
                    skip.reason,
                    SkipReason::ResolverConflict | SkipReason::GraphCeilingHeld
                )
            {
                skip.message = format!("{} · in the same release, {note}", skip.message);
            }
            let reason = item.skipped.as_ref().map(|skipped| skipped.reason);
            Hold {
                release: planned
                    .filter(|_| item.downgrade)
                    .map(|planned| planned.release.clone()),
                incomplete: reason.is_some_and(|reason| !conservative_hold(reason, self.mode)),
                report: HoldReport::Row(Box::new(item)),
            }
        }));
        let graph = self.left_graph.take();
        let held = self.acc.held.entry(lock_key(self.ctx.pctx)).or_default();
        held.then(Held {
            holds,
            brought_in: std::mem::take(&mut self.brought_in),
            left: graph.map(|graph| graph.iter().map(LockedRelease::of).collect()),
        });
    }

    /// Lets the project's own configuration explain the holds that a flag or a looser requirement
    /// cannot lift.
    ///
    /// Only the explanation changes: the adapter's reasons are conservative like those they replace.
    async fn name_project_holds(&mut self, graph: &[Dependency]) {
        // An entry that holds another copy says nothing about a declaration that left it.
        let declared = graph.iter().filter(|dep| dep.direct);
        let declared: HashSet<_> = declared.map(LockedRelease::of).collect();
        let mode = self.mode;
        let conservative = |item: &UpgradeItem| {
            let skipped = item.skipped.as_ref();
            skipped.is_some_and(|skipped| conservative_hold(skipped.reason, mode))
        };
        let rows = self.acc.items.iter().filter(|item| conservative(item));
        let mut changes: Vec<Change> = rows
            .filter_map(|item| self.planned_moves.get(&ChangeKey::of_item(item)))
            .filter(|planned| declared.contains(&planned.release))
            .map(|planned| planned.change.clone())
            .collect();
        let holds = match self.static_holds(&mut changes).await {
            Ok(holds) => holds,
            Err(error) => {
                self.acc.warnings.push(self.project_diag(&error, None));
                return;
            }
        };
        let holds: HashMap<_, _> = holds
            .into_iter()
            .map(|hold| (ChangeKey::of(&hold.change), hold.block))
            .collect();
        let rows = self.acc.items.iter_mut();
        for item in rows.filter(|item| conservative(item)) {
            if let Some(TrialBlock::Held(info)) = holds.get(&ChangeKey::of_item(item)) {
                item.skipped = Some(info.clone());
            }
        }
    }

    /// Reads the graph the pass leaves, and explains its holds by it, while it still holds the
    /// project.
    async fn read_left_graph(&mut self) {
        let graph = if self.acc.items.iter().any(|item| item.applied) {
            let project = &self.ctx.pctx.project;
            let read = self.ctx.reader.dependencies(project, DepScope::Graph).await;
            let Ok(graph) = read else {
                tracing::warn!(
                    "could not read the graph the pass left, so its holds stay as decided"
                );
                return;
            };
            Arc::new(graph)
        } else {
            Arc::clone(&self.starting_graph)
        };
        self.name_project_holds(&graph).await;
        self.left_graph = Some(graph);
    }

    /// The whole graph the pass left, with its build-backend requirements, or `None` after
    /// recording why it could not be read.
    ///
    /// The planning scope stays out of this read: a move can land under a name `--package`
    /// filters out, such as a Go module's next major path, while each copy's own declaration
    /// still decides whose bindings count.
    async fn final_graph(&mut self) -> Option<Vec<Dependency>> {
        let project = &self.ctx.pctx.project;
        let read = match &self.left_graph {
            Some(graph) => Ok(graph.to_vec()),
            None => self.ctx.reader.dependencies(project, DepScope::Graph).await,
        };
        let mut deps = match read {
            Ok(deps) => deps,
            Err(error) => {
                self.record_project_error(&error, None);
                return None;
            }
        };
        // A build backend has no lock entry, so only its manifest shows a raised floor; without
        // it such a move reads as not landed.
        if let Ok(constraints) = self.ctx.reader.manifest_constraints(project).await {
            deps.extend(constraints);
        }
        Some(deps)
    }

    /// Hands the pass's evidence for the project's lock to the run's accumulator, once its steps
    /// are over.
    ///
    /// The evidence carries the security facts the pass knows about version endpoints: the
    /// planner's verdicts and the gate's facts about locked versions.
    /// A preview's trail ends here, while its copy still exists.
    fn report_lock(&mut self) {
        let Some(mut lock) = self.lock.take() else {
            return;
        };
        for (key, security) in &self.security_by_change {
            lock.security.note_verdict(key.clone(), security.clone());
        }
        let tool = self.ctx.pctx.tool;
        for ((name, version, registry), relevance) in &self.pin_security {
            let version = Version::new(version.clone());
            let security = crate::app::workspace::security_info(relevance, &version);
            let package = PackageId::new(tool, name.clone(), registry.clone());
            lock.security.note_pin(package, version, security);
        }
        if matches!(self.ctx.access, ProjectExecution::Copy { .. }) {
            let paired = matches!(
                self.ctx.writer.lock_reporting(),
                LockReporting::Paired { .. }
            );
            lock.end_preview(&self.ctx.pctx.project.root, paired);
        }
        self.acc.record_lock(*lock);
    }

    /// Notes the files a step's journal captured for the project's lock. The first step also
    /// reads the member manifests needed to pair moves across the run.
    ///
    /// An isolated trial's publication reports the trail of the source lock itself, so its steps
    /// in the trial's copy are not followed.
    async fn observe_lock(&mut self, journal: &ProjectMutationJournal) {
        if let Some(lock) = &mut self.lock
            && !matches!(self.ctx.access, ProjectExecution::Isolated(_))
        {
            let project = &self.ctx.pctx.project;
            let manifests = if lock.trail.is_none()
                && matches!(
                    self.ctx.writer.lock_reporting(),
                    LockReporting::Paired { .. }
                ) {
                match self.ctx.writer.lock_report_manifest_paths(project).await {
                    Ok(paths) => paths,
                    Err(error) => {
                        tracing::debug!(%error, "could not discover manifests for lock reporting");
                        Vec::new()
                    }
                }
            } else {
                Vec::new()
            };
            lock.found(journal.files(), &project.root, manifests);
        }
    }

    /// Starts the lock's trail at the lock on disk before a build, which can rewrite it outside
    /// cooldown's checked writes, when no step of the pass captured it yet, so the build's change
    /// counts as the run's.
    fn observe_lock_before_build(&mut self) {
        if let Some(lock) = &mut self.lock
            && !matches!(self.ctx.access, ProjectExecution::Isolated(_))
        {
            lock.found_on_disk(&self.ctx.pctx.project.root);
        }
    }

    /// Notes that the pass's latest step left its files as `state` expects them.
    fn retain_lock(&mut self, state: &ProjectMutationState) {
        if let Some(lock) = &mut self.lock {
            lock.left(state.files());
        }
    }

    async fn run_inner(&mut self) -> ProjectRunStatus {
        let guard = match self.ctx.write_guard().await {
            Ok(guard) => guard,
            Err(error) => {
                self.record_project_error(&error, None);
                return ProjectRunStatus::Terminated;
            }
        };
        self.record_leased_shared_files(guard.as_ref());
        let recovery_result = match guard.as_ref() {
            Some(guard) => {
                self.ctx
                    .writer
                    .recover_pending_mutation(&self.ctx.pctx.project, guard.coordination())
                    .await
            }
            None => Ok(cooldown_core::MutationRecovery::settled(
                cooldown_core::RecoveryDisposition::Unchanged,
            )),
        };
        let recovery = match recovery_result {
            Ok(recovery) => recovery,
            Err(error) => {
                self.record_project_error(&error, None);
                return ProjectRunStatus::Terminated;
            }
        };
        self.acc.warnings.extend(recovery_diagnostics(
            recovery,
            self.ctx.pctx.tool,
            self.ctx.pctx.rel_path.as_str(),
        ));
        // The duplicate-copy gate lives in Cargo and pnpm's settlement; elsewhere the flag
        // would be silently inert, so a run that asked for it is told, as a usage note a script
        // can see (the same shape `--lock` uses for an adapter without a refresh).
        if self.ctx.opts.fail_on_new_duplicate && !self.ctx.writer.guards_duplicate_copies() {
            self.acc.warnings.push(
                Diagnostic::new(
                    DiagnosticKind::Config,
                    format!(
                        "--fail-on-new-duplicate: {} has no duplicate-copy guard (Cargo and pnpm judge the settled lock), so the flag has no effect here",
                        self.ctx.pctx.tool.as_str()
                    ),
                )
                .with_tool(self.ctx.tool_name())
                .with_project(self.project_label.clone()),
            );
        }
        self.ctx.progress.phase("resolving dependency graph");
        if guard.is_some()
            && let Some(diagnostic) = update_refusal(self.ctx.writer, self.ctx.pctx).await
        {
            self.record_lock_status(LockStatus::Unknown);
            self.acc.errors.push(diagnostic);
            return ProjectRunStatus::Terminated;
        }
        let Some(deps) = self.scoped_deps(GraphRead::Initial).await else {
            return ProjectRunStatus::Terminated;
        };
        self.fetch_advisories(deps.clone()).await;
        let verb = match self.mode {
            PlanMode::Upgrade { .. } => "upgrades",
            PlanMode::Fix { .. } => "downgrades",
        };
        self.ctx
            .progress
            .phase(format!("planning {verb} for {} dependencies", deps.len()));

        if let Err(error) = self.read_edge_snapshot().await {
            self.record_project_error(&error, None);
            return ProjectRunStatus::Terminated;
        }
        let Some(mut state) = self.initial_trial_state().await else {
            return ProjectRunStatus::Terminated;
        };
        let mutation = match self.mode {
            PlanMode::Upgrade { .. } => self.run_upgrade(deps, &mut state).await,
            PlanMode::Fix {
                transitive,
                downgrade_pinned,
            } => {
                let authority = FixAuthority {
                    transitive,
                    downgrade_pinned,
                };
                self.fix_to_fixpoint(deps, authority, &mut state).await
            }
        };

        self.acc.allowed_crossings.extend(state.allowed_crossings);
        if mutation.is_break() {
            return ProjectRunStatus::Terminated;
        }
        self.acc.planned = true;

        // The final pass reconciles run-level observation with committed correction evidence, so
        // temporary batch limitations and overwritten corrections cannot survive in the report.
        // A writer without an edge snapshot has no edge bindings to audit.
        if let Some(snapshot) = self.initial_edge_snapshot.take()
            && self.normalize_edges(snapshot).await.is_break()
        {
            return ProjectRunStatus::Terminated;
        }

        if self.finalize().await.is_break() {
            return ProjectRunStatus::Terminated;
        }
        self.read_left_graph().await;
        ProjectRunStatus::Complete
    }

    /// Reads the writer's edge snapshot, which the duplicate guards share and the final edge
    /// normalization measures from.
    async fn read_edge_snapshot(&mut self) -> cooldown_core::Result<()> {
        let snapshot = self
            .ctx
            .writer
            .lock_edge_snapshot(&self.ctx.pctx.project)
            .await?;
        self.initial_duplicate_snapshot = snapshot.as_deref().map(std::sync::Arc::from);
        self.initial_edge_snapshot = snapshot;
        Ok(())
    }

    /// Final edge-binding enforcement and run-level audit for this project, measured from the
    /// lock `snapshot` the pass read when it began.
    ///
    /// A project an earlier step of the run already mutated measures from the lock before that
    /// step instead, with the earlier audit as committed evidence, once the pass's own first step
    /// is known to have found the lock the earlier steps left ([`EdgeBaseline::continued_by`]).
    /// A pass that found another lock, such as one the user edited after the pass read its
    /// snapshot, has nothing that describes the lock it would change, so it writes nothing,
    /// reports no edge row, and leaves a corrective policy incomplete.
    /// The enforcement's writes are checked against a state the pass owns, so it holds whatever
    /// the enforcement wrote whether the enforcement succeeds or fails.
    /// The audit is recorded with the lock it measured from and the lock it left, so the report
    /// keeps its rows only while those are the lock's first and last images.
    ///
    /// [`EdgeBaseline::continued_by`]: super::lock_report::EdgeBaseline::continued_by
    async fn normalize_edges(&mut self, snapshot: Vec<u8>) -> MutationFlow {
        let plan = Plan {
            edge_policy: self.ctx.pctx.edge_policy,
            evaluated_at: Some(self.ws.now()),
            ..Plan::default()
        };
        let mutation = match self
            .ctx
            .prepare_mutation(&plan, &self.leased_shared_files)
            .await
        {
            Ok(mutation) => mutation,
            Err(error) => {
                self.record_project_error(&error, None);
                return ControlFlow::Break(MutationTerminated);
            }
        };
        self.observe_lock(mutation.journal()).await;
        let (before, mut committed) = match self.ctx.edge_baseline.take() {
            None => (snapshot, Vec::new()),
            Some(baseline) => {
                let Some(baseline) = baseline.continued_by(self.lock.as_deref(), &snapshot) else {
                    self.acc.strict_incomplete |= matches!(
                        self.ctx.pctx.edge_policy,
                        EdgePolicy::Preserve | EdgePolicy::Canonicalize
                    );
                    self.acc.warnings.push(
                        Diagnostic::new(
                            DiagnosticKind::LockConflict,
                            "the edge bindings were left as found, since the lock changed between two of cooldown's steps, so no edge row reports them",
                        )
                        .with_tool(self.ctx.tool_name())
                        .with_project(self.project_label.clone()),
                    );
                    return ControlFlow::Continue(());
                };
                (baseline.before, baseline.committed)
            }
        };
        committed.append(&mut self.committed_edge_rebinds);
        let mut owned = match mutation.journal().state_for(mutation.journal()) {
            Ok(owned) => owned,
            Err(error) => {
                self.record_project_error(&error, None);
                return ControlFlow::Break(MutationTerminated);
            }
        };
        let normalized = self
            .ctx
            .writer
            .normalize_lock_edges(
                &mutation,
                &mut owned,
                self.ctx.pctx.edge_policy,
                Some(&before),
                &committed,
            )
            .await;
        self.retain_lock(&owned);
        match normalized {
            Ok(report) => {
                for warning in report.warnings {
                    self.acc.warnings.push(
                        warning
                            .with_tool(self.ctx.tool_name())
                            .with_project(self.project_label.clone()),
                    );
                }
                let mut rebinds = Vec::new();
                for rebind in report.rebinds {
                    match rebind.validate() {
                        Ok(()) => rebinds.push(rebind),
                        Err(error) => {
                            self.record_project_error(&error, Some(&rebind.dependency.name));
                        }
                    }
                }
                if let Some(lock) = &mut self.lock {
                    lock.audit_edges(Some(before), owned.files(), rebinds, report.incomplete);
                }
                ControlFlow::Continue(())
            }
            Err(error) => {
                self.record_project_error(&error, None);
                ControlFlow::Break(MutationTerminated)
            }
        }
    }

    /// Fetches the project's advisories once, before planning, so the planner and every
    /// subsequent graph gate judge from the same feed data.
    ///
    /// The fetch covers `deps` (the planning scope) joined with the raw, unscoped graph,
    /// because the residual gate judges the whole graph (see
    /// [`graph_violations`](Self::graph_violations)) and a pin outside the fetch set would be
    /// gated unadvised — rolling back the very security fix the advised planner adopted.
    /// A package a later re-lock introduces is picked up by
    /// [`top_up_advisories`](Self::top_up_advisories), which extends this snapshot without
    /// disturbing it.
    async fn fetch_advisories(&mut self, mut deps: Vec<Dependency>) {
        if advisory_fetch_policy(self.ctx.pctx).is_none() {
            // `fetch_project_advisories` would be inert; skip the graph read below too.
            self.advisories = None;
            return;
        }
        // Without a wired source there is nothing to query, but the fetch still runs: it reports
        // that no feed implements the selected `source` rather than certifying silently.
        if self.ws.advisory_source.is_some()
            && let Ok(graph) = self
                .ctx
                .reader
                .dependencies(&self.ctx.pctx.project, DepScope::Graph)
                .await
        {
            deps.extend(graph);
        }
        // Identities must be adapter-confirmed before they are queried or counted (see
        // `ToolRead::confirm_advisory_identities`); the policy gate above already proved the
        // feed will run.
        self.ctx
            .reader
            .confirm_advisory_identities(&self.ctx.pctx.project, &mut deps)
            .await;
        let packages = AdvisoryPackages::from_deps(&deps);
        // The fetch reports these exclusions itself; remembering them here keeps a later
        // top-up's report scoped to packages a re-lock *newly* introduced.
        self.unproven_reported
            .extend(packages.excluded_names().iter().cloned());
        let fetch = self
            .ws
            .fetch_project_advisories(
                self.ctx.reader,
                self.ctx.pctx,
                &self.project_label,
                packages,
                self.ctx.opts,
                self.ctx.progress,
            )
            .await;
        self.advisories = fetch
            .record(&mut self.acc.warnings, &mut self.acc.errors)
            .map(std::sync::Arc::new);
    }

    /// Extends the advisory snapshot to cover package identities it never queried — the ones a
    /// re-lock introduced after the initial fetch.
    ///
    /// Without this a freshly resolved pin is judged *unadvised*: the residual gate reads its
    /// young age as an ordinary cooldown violation, and reconciliation then rolls it back to the
    /// newest matured release — which, when the new pin is itself the security fix, is the
    /// vulnerable version it replaced.
    ///
    /// Already-queried identities are left exactly as they were, including the ones that came
    /// back with no advisories.
    /// Only *new* keys are added, so the planner's evidence for everything it has already
    /// decided cannot shift underneath a later round — the hazard a wholesale re-fetch would
    /// introduce.
    async fn top_up_advisories(&mut self, deps: &[Dependency]) {
        let Some(existing) = self.advisories.clone() else {
            return;
        };
        // A re-lock can also introduce packages with no advisory identity at all. They are
        // correctly never queried, but that narrows the coverage the initial fetch reported —
        // so say so once per package, even when (especially when) nothing below is queryable.
        let mut fresh_unproven: Vec<&str> = deps
            .iter()
            .filter(|dep| dep.advisory_identity.is_none())
            .map(|dep| dep.package.name.as_str())
            .filter(|name| !self.unproven_reported.contains(*name))
            .collect();
        fresh_unproven.sort_unstable();
        fresh_unproven.dedup();
        if !fresh_unproven.is_empty() {
            self.acc
                .warnings
                .push(crate::app::advisories::top_up_excluded_warning(
                    self.ctx.pctx,
                    &self.project_label,
                    existing.ecosystem(),
                    fresh_unproven.len(),
                ));
            self.unproven_reported
                .extend(fresh_unproven.into_iter().map(str::to_string));
        }
        let unqueried: Vec<String> = existing
            .unqueried(deps)
            .into_iter()
            .filter(|package| !self.top_up_declined.contains(package))
            .collect();
        if unqueried.is_empty() {
            return;
        }
        let topped_up = self
            .ws
            .top_up_project_advisories(
                self.ctx.pctx,
                &self.project_label,
                &existing,
                &unqueried,
                self.ctx.opts,
                self.ctx.progress,
            )
            .await;
        match topped_up.record(&mut self.acc.warnings, &mut self.acc.errors) {
            Some(advisories) => self.advisories = Some(std::sync::Arc::new(advisories)),
            // Asking again every round would re-query a feed that just failed and repeat its
            // warning per round; one report of it is the honest amount.
            None => self.top_up_declined.extend(unqueried),
        }
    }

    async fn initial_trial_state(&mut self) -> Option<TrialState> {
        self.ctx
            .progress
            .phase("checking current resolved graph cooldown");
        let gate = match self.graph_violations().await {
            Ok(gate) => gate,
            Err(error) => {
                self.record_project_error(&error, None);
                return None;
            }
        };
        self.starting_graph = Arc::clone(&self.last_gate_graph);
        let baseline_violations: HashSet<_> = gate.violations.into_keys().collect();
        if matches!(self.mode, PlanMode::Upgrade { .. }) {
            self.starting_pins = gate.locked;
            self.starting_violations.clone_from(&baseline_violations);
        }
        Some(TrialState {
            landed: Arc::default(),
            baseline_violations,
            waived_violations: gate.waived,
            allowed_crossings: gate.ceiling_crossings.clone(),
            ceiling_crossings: gate.ceiling_crossings,
            major_steps: HashSet::new(),
            reconcile_needed: false,
        })
    }

    /// Puts the lock the run starts from to the writer's native gate, once, as the first batch's
    /// `journal` is captured, recording its verdict as
    /// [`starting_verdict`](Self::starting_verdict).
    ///
    /// The journal has validated the write set by then, so a project it refuses never reaches the
    /// verification.
    /// The verification starts from the journal's preimage, and each file it is shown to have
    /// written is put back from that preimage while it still holds what the verification left, so
    /// the starting lock stays byte for byte as it was.
    /// A verification that writes nothing leaves every file as it was, which the put-back only
    /// confirms.
    /// A verification that fails proves nothing about the starting lock, so its verdict is
    /// [`StartingVerdict::Incomplete`]; the final frozen check still judges the lock.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`](cooldown_core::CoreError) when a file no longer holds what cooldown
    /// expects there, such as one someone else changed meanwhile or one a failed verification
    /// left changed, and leaves that file as it is.
    /// Returns one as well when a written file cannot be put back.
    async fn judge_starting_lock(
        &mut self,
        journal: &ProjectMutationJournal,
    ) -> cooldown_core::Result<()> {
        let project = &self.ctx.pctx.project;
        if !matches!(self.starting_verdict, StartingVerdict::Unasked)
            || !self.ctx.writer.accepts_native_admissions(project)
        {
            return Ok(());
        }
        // The probe runs the native tool in the project before any adapter dispatch revalidates
        // it, so a checkout replaced since the journal was captured must stop it here.
        journal.validate_project(&project.root)?;
        self.ctx
            .progress
            .phase("verifying the starting lock against the native release-age policy");
        let mut expected = journal.state_for(journal)?;
        let verdict = self
            .ctx
            .writer
            .native_gate_baseline(
                NativeGateQuery {
                    project,
                    published: &self.published_times,
                    evaluated_at: self.ws.now(),
                },
                &mut expected,
            )
            .await;
        self.starting_verdict = match verdict {
            Ok(refusal) => StartingVerdict::Refused(
                refusal
                    .map(|refusal| refusal.versions.into_iter().collect())
                    .unwrap_or_default(),
            ),
            Err(error) => {
                tracing::debug!(
                    %error,
                    project = %self.ctx.pctx.rel_path,
                    "the native gate's verdict on the starting lock is incomplete"
                );
                StartingVerdict::Incomplete
            }
        };
        for preimage in journal.files() {
            expected.restore_file(preimage)?;
        }
        Ok(())
    }

    /// The versions in a native gate's `refusal` that the starting lock did not already have
    /// refused, or `None` when it refuses nothing new.
    ///
    /// Without a complete verdict on the starting lock, every version it names counts.
    fn new_native_refusal(&self, refusal: Option<NativeGateRefusal>) -> Option<NativeGateRefusal> {
        let NativeGateRefusal { versions, detail } = refusal?;
        let versions: Vec<LockedVersion> = match self.starting_verdict.refused() {
            Some(refused) => versions
                .into_iter()
                .filter(|version| !refused.contains(version))
                .collect(),
            None => versions,
        };
        (!versions.is_empty()).then_some(NativeGateRefusal { versions, detail })
    }

    /// Apply the forward moves, then (under the default transitive mode) reconcile the graph the
    /// re-lock produced: downgrade any too-fresh transitive a forward move floated up, so a single
    /// `upgrade` ends gate-clean — no separate `fix` needed.
    async fn run_upgrade(&mut self, deps: Vec<Dependency>, state: &mut TrialState) -> MutationFlow {
        self.upgrade_with_followers(deps, state).await?;
        self.upgrade_crossings(state).await
    }

    async fn upgrade_with_followers(
        &mut self,
        deps: Vec<Dependency>,
        state: &mut TrialState,
    ) -> MutationFlow {
        let PlannedUpgrade { changes, deferred } = self.plan_upgrade_changes(&deps).await;
        // Each pass's trials are heap-pinned, so the two passes do not share one stack frame.
        let flow = Box::pin(self.apply_upgrade_changes(changes, state)).await;
        if flow.is_break() || deferred.is_empty() {
            return flow;
        }
        // The requirers that were carrying these nodes off their line have settled.
        // A node still at its version was kept by their successors or left behind by a move that
        // did not land, and plans on its own now.
        let Some(deps) = self.scoped_deps(GraphRead::Replan).await else {
            return flow;
        };
        self.provenance.replanned();
        let followers: Vec<_> = deps
            .into_iter()
            .filter(|dep| {
                deferred.contains(&(dep.package.name.clone(), dep.current.as_str().to_string()))
            })
            .collect();
        if followers.is_empty() {
            return flow;
        }
        let judged = self.judge_upgrade_releases(followers, false).await;
        let changes = self.plan_moves(judged.iter().enumerate());
        Box::pin(self.apply_upgrade_changes(changes, state)).await
    }

    /// Requirers must settle first. A crossing can replace a patch of the same copy,
    /// but cannot cost an upgrade already installed by either pass.
    async fn upgrade_crossings(&mut self, state: &mut TrialState) -> MutationFlow {
        if !self.ctx.opts.allow_major
            || candidate_scope(self.mode) != DepScope::Graph
            || !self.ctx.writer.supports_transitive_advance()
        {
            return ControlFlow::Continue(());
        }
        let mut deps = Workspace::scope_dependencies(
            self.ctx.pctx,
            self.ctx.opts,
            self.last_gate_graph.to_vec(),
        )
        .deps;
        deps.retain(|dep| !dep.direct && !dep.hold_edges.is_empty() && dep.graph_ceiling.is_none());
        if deps.is_empty() {
            return ControlFlow::Continue(());
        }
        let judged = self.judge_upgrade_releases(deps, true).await;
        let changes = self.plan_moves(
            judged
                .iter()
                .enumerate()
                .filter(|(_, fact)| fact.result.is_err() || Self::crossing(fact).is_some()),
        );
        if changes.is_empty() {
            return ControlFlow::Continue(());
        }
        Box::pin(self.run_lock_upgrades(changes, state)).await
    }

    /// Applies planned changes: manifest-only build-backend floors in their own batch, then the
    /// lock batch through the policy trials.
    async fn apply_upgrade_changes(
        &mut self,
        planned: Vec<Change>,
        state: &mut TrialState,
    ) -> MutationFlow {
        // Build-backend floor raises ([build-system].requires) have no lock interaction, so apply them
        // in their own batch: a transitive-cooldown rollback of the lock batch must not revert (or
        // mislabel as a conflict) an independent, valid build-backend adoption.
        let (build_changes, lock_changes): (Vec<Change>, Vec<Change>) = planned
            .into_iter()
            .partition(|change| self.manifest_only.contains(&change.package));
        if !build_changes.is_empty() {
            self.ctx
                .progress
                .candidates(&build_changes, "checking build backend updates");
            let decided = build_changes.clone();
            let outcome = self.apply_batch(build_changes, state).await;
            self.ctx.progress.candidates_decided(&decided);
            Self::advance_trial_state(&outcome, state);
            if let ControlFlow::Break(conflict) = self.merge_batch_outcome(outcome) {
                return ControlFlow::Break(conflict);
            }
        }
        self.run_lock_upgrades(lock_changes, state).await
    }

    /// Applies the lock batch, isolating candidates when the joint result violates cooldown policy.
    ///
    /// Every trial starts at the same baseline so a failed alternative cannot affect the next.
    /// Only the best verified trial contributes changes to the report.
    async fn run_lock_upgrades(
        &mut self,
        plan: Vec<Change>,
        state: &mut TrialState,
    ) -> MutationFlow {
        // A held copy can still move partly in any trial, including reconciliation.
        // Keep it in the plan the writer observes, outside the candidates it tries.
        let (candidates, rejected) = match self.partition_upgrades(&plan).await {
            Ok(partition) => partition,
            Err(error) => {
                self.record_project_error(&error, None);
                return ControlFlow::Break(MutationTerminated);
            }
        };
        self.ctx
            .progress
            .candidates(&candidates, "checking upgrade policy");
        let mut search = UpgradeSearch {
            plan,
            baseline: state.clone(),
            graph: Arc::clone(&self.last_gate_graph),
            rollback: TrialRollback::default(),
            best: None,
            rejected,
            lowered: Vec::new(),
        };
        let result = self.search_upgrade_trials(&candidates, &mut search).await;
        self.finish_upgrade_search(search, result, state, &candidates)
    }

    /// Names the planned candidates that stayed held under `--fast`, which a run without it may
    /// still land.
    ///
    /// Only a writer with [`TargetFallback::LowerThenCurrentLine`] has a search `--fast` shortens:
    /// its companion retries and older-version fallback trials are skipped, and the adapter
    /// shortens its joint resolves.
    /// The notice is built from the rows still `held` once the pass settled them, so it names none
    /// that another move answered, whichever trial held it.
    fn note_fast_holds(&mut self, held: &[UpgradeItem]) {
        if !self.ctx.opts.fast
            || self.ctx.writer.target_fallback() != TargetFallback::LowerThenCurrentLine
        {
            return;
        }
        let mut entries: Vec<String> = Vec::new();
        for item in held {
            let key = ChangeKey::of_item(item);
            if !self.searched.contains(&key) {
                continue;
            }
            let move_label = format!("{} {} → {}", item.name, item.from, item.to);
            let older: Vec<&str> = self
                .fallback_changes
                .get(&key)
                .into_iter()
                .flat_map(|targets| &targets.lower)
                .map(|alternative| alternative.to.as_str())
                .collect();
            let entry = if older.is_empty() {
                move_label
            } else {
                format!(
                    "{move_label} (older matured versions not tried: {})",
                    older.join(", ")
                )
            };
            if !entries.contains(&entry) {
                entries.push(entry);
            }
        }
        if entries.is_empty() {
            return;
        }
        let message = format!(
            "--fast shortened the upgrade search, so a run without it (`--no-fast`) may still land some of these held candidates or an older matured version of them: {}",
            entries.join("; ")
        );
        // A usage note rather than a new diagnostic kind, which would be a JSON schema bump.
        let note = Diagnostic::new(DiagnosticKind::Config, message)
            .with_tool(self.ctx.tool_name())
            .with_project(self.project_label.clone());
        self.held_warnings.push(Hold {
            release: None,
            report: HoldReport::Warning(note),
            incomplete: false,
        });
    }

    fn finish_upgrade_search(
        &mut self,
        mut search: UpgradeSearch,
        result: ControlFlow<BatchOutcome>,
        state: &mut TrialState,
        candidates: &[Change],
    ) -> MutationFlow {
        self.last_gate_graph = search.graph;
        let outcomes = match (result, search.best) {
            (ControlFlow::Break(outcome), _) => vec![outcome],
            (ControlFlow::Continue(()), None) => match self.restore_trial(&mut search.rollback) {
                Ok(()) => Vec::new(),
                Err(error) => vec![self.trial_conflict(&error)],
            },
            (ControlFlow::Continue(()), Some(mut winner)) => {
                match search.rollback.install(&mut winner) {
                    Ok(()) => {
                        self.retain_lock(&winner.files);
                        self.last_gate_graph = winner.graph;
                        *state = winner.state;
                        Arc::make_mut(&mut state.landed).extend(winner.landed);
                        winner.outcomes
                    }
                    Err(error) => {
                        let mut outcome = BatchOutcome::default();
                        outcome.errors.push(self.project_diag(&error, None));
                        vec![self.settle_aborted_trial(&mut search.rollback, vec![outcome])]
                    }
                }
            }
        };
        let conflict = outcomes.iter().any(BatchOutcome::has_restore_conflict);
        let flow = self.merge_batch_outcomes(outcomes);
        if !conflict {
            self.record_rejections(search.rejected);
            self.record_rejections(search.lowered);
        }
        // Fallback changes target versions, but progress owns the original planned keys.
        self.ctx.progress.candidates_decided(candidates);
        if flow.is_continue() {
            self.searched.extend(candidates.iter().map(ChangeKey::of));
        }
        flow
    }

    async fn search_upgrade_trials(
        &mut self,
        changes: &[Change],
        search: &mut UpgradeSearch,
    ) -> ControlFlow<BatchOutcome> {
        if !changes.is_empty() {
            let result = match self.try_upgrade_group(changes, search).await? {
                UpgradeTrialResult::Settled(mut trial) => {
                    let holds = self.trial_holds(changes, &mut trial);
                    search
                        .consider(trial, &self.planned_moves)
                        .map(|_| search.rejected.extend(holds))
                }
                UpgradeTrialResult::Aborted(outcomes) => {
                    return ControlFlow::Break(
                        self.settle_aborted_trial(&mut search.rollback, outcomes),
                    );
                }
                UpgradeTrialResult::Blocked(block) => Err(block),
            };
            if let Err(block) = result {
                if let [change] = changes {
                    search.rejected.push(block.reject(change.clone()));
                } else {
                    self.select_safe_upgrade_changes(changes.to_vec(), search)
                        .await?;
                }
            }
        }
        let fallback = self.ctx.writer.target_fallback();
        if fallback == TargetFallback::LowerThenCurrentLine && !self.ctx.opts.fast {
            self.select_lower_line_fallbacks(search).await?;
        }
        if fallback != TargetFallback::None {
            self.select_current_line_fallbacks(search).await?;
        }
        ControlFlow::Continue(())
    }

    /// A resolver hold can become stale as the verified subset grows.
    /// Reconsider it with those companions before trying lower versions.
    async fn select_safe_upgrade_changes(
        &mut self,
        changes: Vec<Change>,
        search: &mut UpgradeSearch,
    ) -> ControlFlow<BatchOutcome> {
        let mut groups = PartitionSearch::new(changes);
        let retry_held_targets = !self.ctx.opts.fast
            && self.ctx.writer.target_fallback() == TargetFallback::LowerThenCurrentLine;
        let mut stale_holds = 0;
        while let Some(group) = groups.next_trial(search.accepted()).or_else(|| {
            if !retry_held_targets || stale_holds == 0 {
                return None;
            }
            let earlier = std::mem::take(&mut stale_holds);
            let retry = search
                .rejected
                .extract_if(..earlier, |hold| hold.held_by_resolver())
                .map(|hold| hold.change)
                .collect();
            groups.push(retry);
            groups.next_trial(search.accepted())
        }) {
            let earlier = search.rejected.len();
            match self
                .try_additions(search, &group.changes, &group.group)
                .await?
            {
                Ok(true) => stale_holds = earlier,
                Ok(false) => {}
                Err(block) => match group.group.as_slice() {
                    [change] => {
                        self.ctx.progress.candidates_decided(&group.group);
                        search.rejected.push(block.reject(change.clone()));
                    }
                    _ => groups.split(group),
                },
            }
        }
        ControlFlow::Continue(())
    }

    /// Try additions beside the accepted moves, keeping their own holds when
    /// the trial preserves the earlier moves.
    async fn try_additions(
        &mut self,
        search: &mut UpgradeSearch,
        changes: &[Change],
        additions: &[Change],
    ) -> ControlFlow<BatchOutcome, Result<bool, TrialBlock>> {
        ControlFlow::Continue(match self.try_upgrade_group(changes, search).await? {
            UpgradeTrialResult::Settled(mut trial) => {
                let held = self.trial_holds(additions, &mut trial);
                match search.consider(trial, &self.planned_moves) {
                    Ok(improved) => {
                        search.rejected.extend(held);
                        Ok(improved)
                    }
                    Err(block) => Err(match held.as_slice() {
                        [only] => only.block.clone(),
                        _ => block,
                    }),
                }
            }
            UpgradeTrialResult::Blocked(block) => Err(block),
            UpgradeTrialResult::Aborted(outcomes) => {
                self.settle_failed_trial(&mut search.rollback, outcomes)?;
                self.ctx.progress.candidates_decided(additions);
                Ok(false)
            }
        })
    }

    /// Restore only when another trial needs the baseline.
    #[tracing::instrument(skip_all, fields(project = %self.ctx.pctx.rel_path, tool = %self.ctx.pctx.tool))]
    async fn try_upgrade_group(
        &mut self,
        changes: &[Change],
        search: &mut UpgradeSearch,
    ) -> ControlFlow<BatchOutcome, UpgradeTrialResult> {
        if let Err(error) = self.restore_trial(&mut search.rollback) {
            return ControlFlow::Break(self.trial_conflict(&error));
        }
        self.last_gate_graph = Arc::clone(&search.graph);
        ControlFlow::Continue(Box::pin(self.run_upgrade_trial(changes, search)).await)
    }

    /// Keep a coupled family together even when only some of its members have another target.
    fn fallback_retry(
        &self,
        search: &UpgradeSearch,
        individual: Option<&ChangeKey>,
        attempt: usize,
        attested: &AttestedHolds,
        required: &HashSet<ChangeKey>,
    ) -> Option<Vec<Change>> {
        let mut retry = search.accepted().to_vec();
        let mut has_alternative = false;
        for item in &search.rejected {
            let key = ChangeKey::of(&item.change);
            if individual.is_some_and(|selected| *selected != key) {
                continue;
            }
            let alternative = self
                .fallback_changes
                .get(&key)
                .and_then(|targets| targets.lower.get(attempt));
            if let Some(change) = alternative {
                if individual.is_some() && attested.covers(attempt, required, change) {
                    return None;
                }
                self.observe_fallback(change);
                has_alternative = true;
            }
            retry.push(alternative.unwrap_or(&item.change).clone());
        }
        has_alternative.then_some(retry)
    }

    fn observe_fallback(&self, change: &Change) {
        cooldown_core::trace::Event::Mutation {
            project: self.ctx.pctx.project.root.as_str(),
            transition: cooldown_core::trace::Mutation::Fallback { change },
        }
        .emit();
    }

    #[tracing::instrument(skip_all, fields(project = %self.ctx.pctx.rel_path, tool = %self.ctx.pctx.tool))]
    async fn select_lower_line_fallbacks(
        &mut self,
        search: &mut UpgradeSearch,
    ) -> ControlFlow<BatchOutcome> {
        // Three attempts jointly and three per candidate bound the search when the family fails.
        let mut attested = AttestedHolds::default();
        let individuals: Vec<_> = search
            .rejected
            .iter()
            .filter(|_| search.rejected.len() > 1)
            .map(|item| ChangeKey::of(&item.change))
            .collect();
        for individual in std::iter::once(None).chain(individuals.iter().map(Some)) {
            for attempt in 0..3 {
                let required = search.accepted().iter().map(ChangeKey::of).collect();
                let Some(retry) =
                    self.fallback_retry(search, individual, attempt, &attested, &required)
                else {
                    continue;
                };
                match self.try_upgrade_group(&retry, search).await? {
                    UpgradeTrialResult::Settled(trial) => {
                        if individual.is_none() {
                            attested.record(attempt, &required, &trial.landed, &trial.outcomes);
                        }
                        if matches!(search.consider(trial, &self.planned_moves), Ok(true))
                            && let Some(best) = &search.best
                        {
                            let among = |moves: &[Change], item: &RejectedUpgrade| {
                                moves
                                    .iter()
                                    .any(|change| same_upgrade_candidate(change, &item.change))
                            };
                            search
                                .rejected
                                .retain(|item| !among(&best.superseded, item));
                            let landed = search
                                .rejected
                                .extract_if(.., |item| among(&best.landed, item));
                            search
                                .lowered
                                .extend(landed.filter(|item| !best.settled(&item.change)));
                            if search.rejected.is_empty() {
                                return ControlFlow::Continue(());
                            }
                            // The pass of the last candidate makes the same attempts.
                            if individual.is_some() || search.rejected.len() == 1 {
                                break;
                            }
                        }
                    }
                    UpgradeTrialResult::Blocked(_) => {}
                    UpgradeTrialResult::Aborted(outcomes) => {
                        self.settle_failed_trial(&mut search.rollback, outcomes)?;
                    }
                }
            }
        }
        ControlFlow::Continue(())
    }

    /// Try coupled moves together before trying independent moves alone.
    /// A successful in-line move leaves the original major hold and its reason intact.
    #[tracing::instrument(skip_all, fields(project = %self.ctx.pctx.rel_path, tool = %self.ctx.pctx.tool))]
    async fn select_current_line_fallbacks(
        &mut self,
        search: &mut UpgradeSearch,
    ) -> ControlFlow<BatchOutcome> {
        let alternatives = self.current_line_alternatives(&search.rejected);
        let individual = alternatives
            .iter()
            .filter(|_| alternatives.len() > 1)
            .map(std::slice::from_ref);
        for group in std::iter::once(alternatives.as_slice()).chain(individual) {
            let accepted = search.accepted();
            let mut retry = accepted.to_vec();
            for change in group {
                if !contains_upgrade(accepted, change) {
                    self.observe_fallback(change);
                    retry.push(change.clone());
                }
            }
            if retry.len() == accepted.len() {
                continue;
            }
            // A joint refusal cannot tell which alternative failed. Keep the
            // security fix's own row once it has been tried individually.
            let report = match group {
                [only] if self.security_by_change.contains_key(&ChangeKey::of(only)) => group,
                _ => &[],
            };
            if let Err(block) = self.try_additions(search, &retry, report).await?
                && let [fix] = report
            {
                search.rejected.push(block.reject(fix.clone()));
            }
        }
        self.try_current_line_companions(search, alternatives).await
    }

    /// Tries the current-line `alternatives` once more, together with the candidates the resolver
    /// held at a target that is on their current line already.
    ///
    /// Crates that are released together resolve only together, so either can need the other.
    /// A companion can also spoil the attempt, so it comes after those without one.
    async fn try_current_line_companions(
        &mut self,
        search: &mut UpgradeSearch,
        alternatives: Vec<Change>,
    ) -> ControlFlow<BatchOutcome> {
        search.drop_answered(&self.planned_moves);
        let companions: Vec<Change> = search
            .rejected
            .iter()
            .filter(|item| {
                item.held_by_resolver()
                    && self
                        .fallback_changes
                        .get(&ChangeKey::of(&item.change))
                        .is_some_and(|targets| !targets.leaves_line)
            })
            .map(|item| item.change.clone())
            .collect();
        if alternatives.is_empty() || companions.is_empty() {
            return ControlFlow::Continue(());
        }
        let mut retry = search.accepted().to_vec();
        for change in alternatives.into_iter().chain(companions) {
            if !contains_upgrade(&retry, &change) {
                retry.push(change);
            }
        }
        let _ = self.try_additions(search, &retry, &[]).await?;
        search.drop_answered(&self.planned_moves);
        ControlFlow::Continue(())
    }

    /// The current-line alternative of each rejected candidate that has one, from the baseline
    /// evidence cached before the first trial.
    ///
    /// A candidate held as not eligible has none: the missing editable requirement (a catalog
    /// pin, a transitive-only dependency) holds every target alike.
    /// A candidate an exact manifest pin holds ([`SkipReason::PinHeld`]) keeps its alternative,
    /// since the pin excludes some targets and may admit the in-line one.
    fn current_line_alternatives(&self, rejected: &[RejectedUpgrade]) -> Vec<Change> {
        rejected
            .iter()
            .filter(|item| {
                !matches!(&item.block, TrialBlock::Held(skip) if skip.reason == SkipReason::NotEligible)
            })
            .filter_map(|item| {
                self.fallback_changes
                    .get(&ChangeKey::of(&item.change))
                    .and_then(|targets| targets.current_line.clone())
            })
            .collect()
    }

    #[tracing::instrument(skip_all, fields(project = %self.ctx.pctx.rel_path, tool = %self.ctx.pctx.tool))]
    async fn run_upgrade_trial(
        &mut self,
        changes: &[Change],
        search: &mut UpgradeSearch,
    ) -> UpgradeTrialResult {
        let mut pending = Vec::new();
        let mut state = search.baseline.clone();
        let rollback = &mut search.rollback;
        let targets = if self.ctx.opts.fast {
            TargetSearch::Fast
        } else {
            TargetSearch::Exhaustive
        };
        let lock_outcome = self
            .apply_batch_with_rollback(
                changes.to_vec(),
                &search.plan,
                &state,
                Some(rollback),
                BatchProvenance::default(),
                targets,
            )
            .await;
        // Skip reconciliation when the lock upgrade made no clean forward progress: nothing floated
        // up, and a broken re-lock probe must not be re-hit.
        let upgraded_cleanly =
            lock_outcome.applied_count() > 0 && lock_outcome.errored_count() == 0;
        Self::advance_trial_state(&lock_outcome, &mut state);
        let lock_committed = lock_outcome.is_committed();
        pending.push(lock_outcome);
        if pending.iter().any(|outcome| outcome.errored_count() > 0) {
            return UpgradeTrialResult::Aborted(pending);
        }
        if !lock_committed {
            return self.verified_trial(changes, rollback, state, pending);
        }
        // Only the default mode downgrades what the update made too young. In the others the residual
        // below holds an update that leaves a declared package so.
        if self.transitive_mode() == TransitiveGate::Enforce
            && upgraded_cleanly
            && state.reconcile_needed
        {
            let mut withheld = search.plan.clone();
            withheld.extend(
                changes
                    .iter()
                    .filter(|change| !search.plan.contains(change))
                    .cloned(),
            );
            pending.extend(
                self.reconcile_to_fixpoint(&mut state, rollback, &withheld)
                    .await,
            );
        }
        if pending.iter().any(|outcome| outcome.errored_count() > 0) {
            return UpgradeTrialResult::Aborted(pending);
        }

        // Baselines acknowledge exact pins; replacing one fresh pin with another still introduces a
        // violation, even if the number of violating copies does not grow.
        let mut introduced =
            newly_introduced_violations(&self.starting_violations, &state.baseline_violations);
        introduced.retain(|violation| !state.waived_violations.contains(violation));
        let residual = PolicyResidual {
            cooldown: introduced,
            // A configured `max-major` is absolute, so it holds in every transitive mode.
            max_major: unauthorized_crossings(&state.ceiling_crossings, &state.allowed_crossings),
            major_steps: state.major_steps.iter().cloned().collect(),
        };
        if !residual.is_empty() {
            return UpgradeTrialResult::Blocked(TrialBlock::Policy(residual));
        }
        match self.settled_trial_block(rollback).await {
            Ok(None) => self.verified_trial(changes, rollback, state, pending),
            Ok(Some(block)) => UpgradeTrialResult::Blocked(block),
            Err(error) => {
                let mut outcome = BatchOutcome::default();
                outcome.errors.push(self.project_diag(&error, None));
                outcome.strict_incomplete = true;
                pending.push(outcome);
                UpgradeTrialResult::Aborted(pending)
            }
        }
    }

    fn verified_trial(
        &self,
        changes: &[Change],
        rollback: &TrialRollback,
        state: TrialState,
        outcomes: Vec<BatchOutcome>,
    ) -> UpgradeTrialResult {
        let Some(files) = rollback.expected() else {
            let mut outcome = BatchOutcome::default();
            outcome.errors.push(self.project_diag(
                &cooldown_core::CoreError::System(
                    "verified trial has no captured files".to_string(),
                ),
                None,
            ));
            return UpgradeTrialResult::Aborted(vec![outcome]);
        };
        let landed = landed_upgrade_changes(changes, &outcomes, &self.last_gate_graph);
        let superseded = changes
            .iter()
            .filter(|change| superseded_upgrade(change, &outcomes))
            .cloned()
            .collect();
        UpgradeTrialResult::Settled(Box::new(VerifiedTrial {
            files: files.clone(),
            graph: Arc::clone(&self.last_gate_graph),
            state,
            outcomes,
            landed,
            superseded,
        }))
    }

    fn trial_holds(&self, group: &[Change], trial: &mut VerifiedTrial) -> Vec<RejectedUpgrade> {
        let mut holds = trial
            .outcomes
            .first_mut()
            .map(|batch| batch.take_holds())
            .unwrap_or_default();
        group
            .iter()
            .filter_map(|change| {
                if trial.settled(change) {
                    return None;
                }
                let key = ChangeKey::of(change);
                let mut reported = change.clone();
                let skip = holds
                    .remove(&key)
                    .or_else(|| {
                        // A cross-major Go hold names the module still in the lock.
                        let original = &self.planned_moves.get(&key)?.release.package;
                        let skip = holds.remove(&key.reported_as(original))?;
                        reported.package.clone_from(original);
                        Some(skip)
                    })
                    .unwrap_or_else(|| SkippedInfo {
                        reason: SkipReason::ResolverConflict,
                        message: unreached_target_detail(change, &trial.graph),
                        offending: None,
                    });
                Some(TrialBlock::Held(skip).reject(reported))
            })
            .collect()
    }

    /// What rejects a trial that would commit, judged on its settled bytes: a version that another
    /// project of the build or the writer's native gate refuses, or another project's lock it leaves
    /// unresolvable.
    ///
    /// Either holds candidates exactly as a cooldown violation does, so isolation and fallback can
    /// still land the others.
    async fn settled_trial_block(
        &mut self,
        rollback: &mut TrialRollback,
    ) -> cooldown_core::Result<Option<TrialBlock>> {
        let refused = self.refused_by_partners().await?;
        if !refused.is_empty() {
            return Ok(Some(TrialBlock::Policy(PolicyResidual {
                cooldown: refused,
                ..PolicyResidual::default()
            })));
        }
        if let Some(refused) = self.native_trial_verdict(rollback).await? {
            return Ok(Some(TrialBlock::Policy(PolicyResidual {
                cooldown: refused,
                ..PolicyResidual::default()
            })));
        }
        Ok(self.other_lock_refusal().await?.map(TrialBlock::Held))
    }

    /// The versions that the trial brings into a build shared with other projects and that the
    /// policy of one of them forbids.
    ///
    /// No project requires these versions itself, so the next `check` judges them for each.
    async fn refused_by_partners(&mut self) -> cooldown_core::Result<Vec<BaselineViolation>> {
        if self.transitive_mode() != TransitiveGate::Enforce {
            return Ok(Vec::new());
        }
        let is_shared = |dep: &&Dependency| dep.graph_ceiling.is_some();
        let start = self.starting_graph.iter().filter(is_shared);
        let start: HashSet<_> = start.map(LockedRelease::of).collect();
        let shared = self.last_gate_graph.iter().filter(is_shared);
        let arrived = shared.filter(|dep| !start.contains(&LockedRelease::of(dep)));
        let arrived: Vec<_> = arrived.cloned().collect();
        if arrived.is_empty() {
            return Ok(Vec::new());
        }
        let partners = self.build_partners().await?;
        let fctx = Workspace::fetch_context(self.ctx.pctx, self.ctx.opts);
        let fetched = self
            .ws
            .fetch_locked_releases(
                self.ctx.reader,
                arrived,
                &fctx,
                self.ctx.progress,
                self.ctx.opts.fanout(),
            )
            .await;
        let mut refused = Vec::new();
        for FetchedRelease {
            dependency: dep,
            result,
        } in fetched
        {
            let locked = result?;
            let verdict = partners.iter().find_map(|partner| {
                let rctx = Workspace::resolve_ctx(partner, self.ctx.opts);
                let layers = &partner.policy.layers;
                let pin = check_pin_advised(&dep, &locked, None, layers, &rctx, self.ws.now());
                let refused = pin.status == Status::CurrentInCooldown
                    && !self.is_acknowledged(&dep, partner.rel_path.as_str());
                refused.then_some(pin)
            });
            if let Some(verdict) = verdict {
                self.record_violation_age(&dep, &verdict);
                refused.push(BaselineViolation {
                    package: dep.package,
                    version: dep.current,
                });
            }
        }
        Ok(refused)
    }

    /// The other projects of the run that share one build with this one.
    async fn build_partners(&self) -> cooldown_core::Result<Vec<&'a ProjectCtx>> {
        // A trial can run in a copy, but the partners are those of the original.
        let source = self.ctx.source_root;
        let reader = self.ctx.reader;
        let Some(build) = reader.shared_build(source).await? else {
            return Ok(Vec::new());
        };
        let others = self.ws.projects().iter().filter(|other| {
            // An advisory could shorten a window, and the run has none for another project.
            let shortens = advisory_fetch_policy(other)
                .is_some_and(|policy| policy.mode == cooldown_core::AdvisoryMode::Shorten);
            other.tool == self.ctx.pctx.tool && other.project.root != source && !shortens
        });
        let others: Vec<_> = others.collect();
        let asked = others.iter().map(|other| &other.project.root);
        let asked: Vec<_> = asked.map(|root| reader.shared_build(root)).collect();
        let answers = others.into_iter().zip(join_all(asked).await);
        // A project that cannot be read is in no build that this one has.
        let partners = answers.filter(|(_, other_build)| {
            (other_build.as_ref()).is_ok_and(|other_build| other_build.as_ref() == Some(&build))
        });
        Ok(partners.map(|(other, _)| other).collect())
    }

    /// How the project's files, as the pass has them now, leave another project's lock
    /// unresolvable, or `None` when they leave every one resolvable.
    async fn other_lock_refusal(&self) -> cooldown_core::Result<Option<SkippedInfo>> {
        let UpgradeCtx {
            observed,
            pctx,
            source_root,
            ..
        } = &self.ctx;
        observed
            .refusal(pctx.tool, source_root, &pctx.project.root)
            .await
    }

    /// The writer's native gate's own verdict on a trial that would commit, reached on its
    /// settled bytes, once its exemptions are written: the versions the gate refuses, as
    /// cooldown violations, or `None` when it accepts the lock.
    ///
    /// The verification runs in the project itself, since only the real tree carries every input
    /// the tool reads, such as a pnpmfile's own imports.
    /// It starts from the trial's state, and only a successful run's write to a file the tool may
    /// write, such as a lock a pnpmfile hook rewrote, joins it, so an acceptance commits that
    /// write and a restore takes it back, while any other change stops the restore.
    /// A verification that passes cannot change a resolution, so the gate's verdict on the graph
    /// still holds.
    async fn native_trial_verdict(
        &mut self,
        rollback: &mut TrialRollback,
    ) -> cooldown_core::Result<Option<Vec<BaselineViolation>>> {
        let project = &self.ctx.pctx.project;
        if !self.ctx.writer.accepts_native_admissions(project) {
            return Ok(None);
        }
        let TrialRollback::Captured { expected, .. } = rollback else {
            return Err(cooldown_core::CoreError::System(
                "cannot verify a trial before preserving its rollback state".to_string(),
            ));
        };
        self.ctx
            .progress
            .phase("verifying the lock against the native release-age policy");
        let refusal = self
            .ctx
            .writer
            .native_gate_refusal(
                NativeGateQuery {
                    project,
                    published: &self.published_times,
                    evaluated_at: self.ws.now(),
                },
                expected,
            )
            .await?;
        // A verification that wrote a file the tool may write, such as a lock a pnpmfile hook
        // rewrote, left the lock as `expected` now holds it.
        self.retain_lock(expected);
        Ok(self
            .new_native_refusal(refusal)
            .map(|refusal| self.refused_violations(&refusal)))
    }

    /// The versions the native gate's `refusal` names, as violations of the graph the last gate
    /// pass read.
    fn refused_violations(&self, refusal: &NativeGateRefusal) -> Vec<BaselineViolation> {
        let tool = self.ctx.pctx.tool;
        refusal
            .versions
            .iter()
            .map(|refused| {
                let named = |dep: &&Dependency| dep.package.name == refused.name;
                let package = self
                    .last_gate_graph
                    .iter()
                    .find(|dep| named(dep) && dep.current == refused.version)
                    .or_else(|| self.last_gate_graph.iter().find(named))
                    .map_or_else(
                        || PackageId::new(tool, refused.name.clone(), None),
                        |dep| dep.package.clone(),
                    );
                BaselineViolation {
                    package,
                    version: refused.version.clone(),
                }
            })
            .collect()
    }

    fn remember_upgrade_fallbacks(
        &mut self,
        change: &Change,
        dep: &Dependency,
        releases: &[Release],
        verdict: &cooldown_core::Verdict,
    ) {
        let fallback = self.ctx.writer.target_fallback();
        if fallback == TargetFallback::None {
            return;
        }
        let lower = if fallback == TargetFallback::LowerThenCurrentLine {
            lower_adoptable_targets(releases, verdict, &change.to)
        } else {
            Vec::new()
        };
        let current_line = dep
            .direct
            .then(|| current_line_target(releases, verdict, &change.from, &change.to))
            .flatten();
        let mut plan = |candidate: &Candidate| self.upgrade_change(candidate, dep, releases);
        let targets = FallbackTargets {
            lower: lower.into_iter().map(&mut plan).collect(),
            current_line: current_line.map(plan),
            leaves_line: crosses_line(releases, &change.from, &change.to),
        };
        self.fallback_changes.insert(ChangeKey::of(change), targets);
    }

    // The advisory evidence lives on the verdict, but the report is built from the
    // `Change` — an apply instruction that deliberately carries no policy provenance —
    // so keep it beside the plan, keyed by the exact (from, target) change it belongs
    // to (see [`ChangeKey`]).
    fn upgrade_change(
        &mut self,
        candidate: &Candidate,
        dep: &Dependency,
        releases: &[Release],
    ) -> Change {
        let target = &candidate.version;
        // Whether this move is a rollback. The forward planner only adopts a strictly newer
        // matured version (`evaluate` filters to `order > current`), so this is currently always
        // false — a too-fresh pin is rolled back by the fix/reconcile pass instead, which flags it
        // directly. Computed rather than hardcoded so the label stays correct if that ever changes.
        let downgrade = is_downgrade(releases, &dep.current, target);
        let change = Change {
            package: target_package_for(releases, dep, target),
            from: dep.current.clone(),
            to: target.clone(),
            kind: candidate.kind,
            downgrade,
            direct: dep.direct,
            members: dep.members.clone(),
        };
        let key = ChangeKey::of(&change);
        if let Some(relevance) = &candidate.security {
            self.security_by_change.insert(
                key.clone(),
                crate::app::workspace::security_info(relevance, &change.to),
            );
        }
        self.cutoff_by_change
            .insert(key, admitting_cutoff(&candidate.window, self.ws.now()));
        self.remember_move(&change, dep, releases);
        change
    }

    /// Fold a batch's report into the run accumulator. Report-only: trial state advances exactly
    /// once, via [`advance_trial_state`](Self::advance_trial_state) right after the batch runs, so
    /// merging (which may happen later, after buffering) can never re-apply or clobber it.
    fn merge_batch_report(&mut self, mut outcome: BatchOutcome) -> MutationFlow {
        let restore_conflict = outcome.has_restore_conflict();
        self.lock_refreshed_by_apply |= outcome.lock_refreshed;
        if let BatchOutcome::Committed { state, .. } = &mut outcome {
            for FixWarning { release, message } in std::mem::take(&mut state.allowed) {
                let package = package_label(&release.package);
                let hold = self.warning_hold(release, &package, message);
                self.brought_in.push(hold);
            }
        }
        if let BatchOutcome::Committed { state, .. } = &mut outcome
            && let Some(evidence) = state.verified.take()
        {
            let BatchEvidence {
                rows,
                floors,
                abandoned_fixes,
                rooms,
            } = *evidence;
            match &mut self.lock {
                Some(lock) => {
                    lock.verified.extend(rows);
                    lock.floors.extend(floors);
                    lock.abandoned_fixes.extend(abandoned_fixes);
                    lock.rooms.extend(rooms);
                }
                // A writer that writes no lock leaves no image to read the fix in, so the graph
                // the batch left decided it is gone (see `fix_loss_step`).
                None => {
                    for fix in abandoned_fixes {
                        let warning = fix_loss_warning(
                            &fix.package,
                            &fix.fixed,
                            &[&fix.step],
                            Some(false),
                            self.ctx.opts.dry_run,
                        );
                        self.acc.warnings.extend(warning.map(|warning| {
                            warning
                                .with_tool(self.ctx.tool_name())
                                .with_project(self.project_label.clone())
                        }));
                    }
                }
            }
        }
        self.committed_edge_rebinds
            .extend(outcome.edge_rebinds.iter().cloned());
        outcome.merge_into(self.acc);
        if restore_conflict {
            if let Some(lock) = &mut self.lock {
                lock.break_off(TrailBreak::Unnamed);
            }
            ControlFlow::Break(MutationTerminated)
        } else {
            ControlFlow::Continue(())
        }
    }

    fn merge_batch_outcome(&mut self, outcome: BatchOutcome) -> MutationFlow {
        self.merge_batch_outcomes([outcome])
    }

    fn merge_batch_outcomes(
        &mut self,
        outcomes: impl IntoIterator<Item = BatchOutcome>,
    ) -> MutationFlow {
        // Once installed, the entire trial belongs in the report even if a signal arrives.
        for outcome in outcomes {
            self.merge_batch_report(outcome)?;
        }
        if cooldown_core::interrupt::requested() {
            ControlFlow::Break(MutationTerminated)
        } else {
            ControlFlow::Continue(())
        }
    }

    /// Advance the trial state with a committed batch's after-graph. Called exactly once per
    /// outcome, immediately after [`apply_batch`](Self::apply_batch) returns; a rolled-back run
    /// resets the state explicitly instead of un-applying outcomes.
    fn advance_trial_state(outcome: &BatchOutcome, state: &mut TrialState) {
        if let Some(committed) = outcome.committed_state() {
            state
                .baseline_violations
                .clone_from(&committed.violations_after);
            state.waived_violations.clone_from(&committed.waived_after);
            state
                .ceiling_crossings
                .clone_from(&committed.crossings_after);
            state.major_steps.clone_from(&committed.major_steps_after);
            state
                .allowed_crossings
                .extend(committed.admitted_crossings.iter().cloned());
            state.reconcile_needed = committed.reconcile_needed;
        }
    }

    /// Reports each change of a policy-blocked trial as held by the package it would lift above
    /// its configured `max-major`, by the declared one it would move to another major, or else by
    /// the young version it would force into the graph.
    ///
    /// The ceiling wins because only a config change can clear it, then the major, which takes a
    /// flag, while time alone clears the rest.
    fn record_unreconciled_skips(&mut self, changes: &[Change], residual: &PolicyResidual) {
        let (reason, violations) = if !residual.max_major.is_empty() {
            (SkipReason::MaxMajorHeld, &residual.max_major)
        } else if !residual.major_steps.is_empty() {
            (SkipReason::NeedsMajor, &residual.major_steps)
        } else {
            (SkipReason::TransitiveInCooldown, &residual.cooldown)
        };
        // Name one offender (sorted for a stable report).
        let offender = violations
            .iter()
            .map(|violation| (package_label(&violation.package), violation))
            .min_by(|(left, _), (right, _)| left.cmp(right));
        // A young offender's message says how young it is against its window.
        let described =
            offender.as_ref().map(
                |(label, violation)| match self.violation_ages.get(*violation) {
                    Some(age) if reason == SkipReason::TransitiveInCooldown => {
                        format!("{label}: {age}")
                    }
                    _ => label.clone(),
                },
            );
        let offender = offender.map(|(label, _)| label);
        for change in changes {
            self.record_change_skip(
                change,
                Some(SkippedInfo {
                    reason,
                    message: conflict_skip_message(
                        reason,
                        described.as_deref(),
                        &change.package.name,
                    ),
                    offending: offender.clone(),
                }),
            );
        }
    }

    /// Reports each rejected candidate as held, with the same strict verdict its skip row would
    /// carry from a committed batch (see [`conservative_hold`]).
    fn record_rejections(&mut self, rejected: Vec<RejectedUpgrade>) {
        for RejectedUpgrade { change, block } in rejected {
            match block {
                TrialBlock::Held(skip) => self.record_change_skip(&change, Some(skip)),
                TrialBlock::Policy(residual) => {
                    self.record_unreconciled_skips(std::slice::from_ref(&change), &residual);
                }
            }
        }
    }

    fn trial_conflict(&self, error: &cooldown_core::CoreError) -> BatchOutcome {
        let mut outcome = BatchOutcome::default();
        outcome.errors.push(self.restore_conflict_diag(error));
        outcome.mark_restore_conflict();
        outcome
    }

    fn restore_trial(&mut self, snapshot: &mut TrialRollback) -> cooldown_core::Result<()> {
        snapshot.restore()?;
        if let Some(restored) = snapshot.expected() {
            self.retain_lock(restored);
        }
        Ok(())
    }

    /// Resolves an aborted trial without claiming which mutations survived a restore conflict.
    fn settle_aborted_trial(
        &mut self,
        snapshot: &mut TrialRollback,
        outcomes: Vec<BatchOutcome>,
    ) -> BatchOutcome {
        match self.restore_trial(snapshot) {
            Ok(()) => trial_errors(outcomes),
            Err(error) => {
                let mut outcome = indeterminate_trial(outcomes);
                outcome.errors.push(self.restore_conflict_diag(&error));
                outcome
            }
        }
    }

    /// A failed addition leaves the earlier winner valid unless ownership was lost or the run stopped.
    fn settle_failed_trial(
        &mut self,
        snapshot: &mut TrialRollback,
        outcomes: Vec<BatchOutcome>,
    ) -> ControlFlow<BatchOutcome> {
        let outcome = self.settle_aborted_trial(snapshot, outcomes);
        if outcome.has_restore_conflict() || cooldown_core::interrupt::requested() {
            return ControlFlow::Break(outcome);
        }
        let diagnostics: Vec<Diagnostic> = outcome
            .errors
            .iter()
            .chain(outcome.items.iter().filter_map(|item| item.error.as_ref()))
            .cloned()
            .collect();
        self.record_fallback_failure(diagnostics);
        ControlFlow::Continue(())
    }

    /// Reports a failed fallback trial or lookup as project errors: an error the failure put on
    /// each of its changes names the project once, without any of those changes.
    fn record_fallback_failure(&mut self, diagnostics: impl IntoIterator<Item = Diagnostic>) {
        for mut diagnostic in diagnostics {
            diagnostic.package = None;
            if !self.acc.errors.contains(&diagnostic) {
                self.acc.errors.push(diagnostic);
            }
        }
        self.acc.strict_incomplete = true;
    }

    /// The project's dependencies in the mode's scope, or `None` after recording why the graph
    /// could not be read.
    ///
    /// A stale or absent lock met on the [`GraphRead::Initial`] read is a skip under
    /// `--allow-stale-lock`: nothing about the project has been touched yet, so the project
    /// contributes a warning and no rows, exactly as it does on the isolated path.
    /// The same lock met on a [`GraphRead::Replan`] stays an error, because by then the trial has
    /// moved the project's state and a silent skip would hide it.
    #[tracing::instrument(skip_all, fields(project = %self.ctx.pctx.rel_path, tool = %self.ctx.pctx.tool))]
    async fn scoped_deps(&mut self, read: GraphRead) -> Option<Vec<Dependency>> {
        let mut scope = candidate_scope(self.mode);
        // Graph-wide *upgrade* planning is additionally gated on the engine: advancing a
        // transitive needs an apply mechanism that can pin a package no manifest declares. An
        // engine without one (npm/yarn/bun per-package landing) would only report every such
        // candidate not-eligible, so it keeps direct-only upgrade planning. `fix` keeps the graph
        // scope regardless — a too-fresh transitive must at least be reported.
        if matches!(self.mode, PlanMode::Upgrade { .. })
            && !self.ctx.writer.supports_transitive_advance()
        {
            scope = DepScope::Direct;
        }
        let mut deps = match self
            .ws
            .dependencies_in_scope(self.ctx.reader, self.ctx.pctx, scope, self.ctx.opts)
            .await
        {
            Ok(scoped) => {
                self.excluded_members = scoped.excluded_members;
                // The fixpoint re-reads the graph every round; a notice repeats verbatim, so
                // keep each one once.
                for notice in scoped.notices {
                    if !self.acc.warnings.contains(&notice) {
                        self.acc.warnings.push(notice);
                    }
                }
                scoped.deps
            }
            Err(error) => {
                if read == GraphRead::Initial
                    && self.ctx.opts.allow_stale_lock
                    && matches!(error, cooldown_core::CoreError::StaleLock(_))
                {
                    let diagnostic = self.project_diag(&error, None);
                    self.acc.warnings.push(stale_evaluation_skipped(diagnostic));
                } else {
                    self.record_project_error(&error, None);
                }
                return None;
            }
        };
        // Build-backend requirements (`[build-system].requires`) have no lock entry; `upgrade` adopts
        // them by raising the requirement floor like Dependabot. `fix` leaves them alone — it
        // remediates the resolved lock graph, which never contains the build backend, so there is
        // nothing to downgrade.
        if matches!(self.mode, PlanMode::Upgrade { .. }) {
            match self
                .ws
                .manifest_constraints_in_scope(self.ctx.reader, self.ctx.pctx, self.ctx.opts)
                .await
            {
                Ok(constraints) => {
                    // Remember which packages are manifest-only so `run_upgrade` applies them in their
                    // own batch: their floor raise has no lock interaction and must not be rolled back
                    // by an unrelated lock-resolve conflict in the same run.
                    self.manifest_only
                        .extend(constraints.iter().map(|dep| dep.package.clone()));
                    deps.extend(constraints);
                }
                // A build-system read failure is non-fatal: the build backend is an optional additive
                // surface, so warn and continue with the resolved deps rather than failing the project
                // — matching `outdated`, which records the identical failure as a warning.
                Err(error) => tracing::warn!(
                    project = %self.project_label,
                    error = %error,
                    "could not read build-system requirements; skipping build-backend candidates"
                ),
            }
        }
        Some(deps)
    }

    /// The nodes the batch carries off their compatibility line: its planned cross-line moves,
    /// closed over the undeclared nodes that follow them (see [`line_leaving_nodes`]).
    ///
    /// The moves are the ones [`plan_upgrade_changes`](Self::plan_upgrade_changes) plans.
    /// In the first plan only direct dependencies can cross a line.
    fn line_leaving(
        deps: &[Dependency],
        judged: &[FetchedRelease<Judged>],
    ) -> HashSet<(String, String)> {
        let crossing = judged.iter().filter_map(Self::crossing).collect();
        line_leaving_nodes(deps, crossing)
    }

    fn crossing(fact: &FetchedRelease<Judged>) -> Option<(String, String)> {
        let dep = &fact.dependency;
        let Judged { releases, verdict } = fact.result.as_ref().ok()?;
        let target = verdict.adoptable_target.as_ref()?;
        (verdict.status != Status::Held && crosses_line(releases, &dep.current, target))
            .then(|| (dep.package.name.clone(), dep.current.to_string()))
    }

    fn upgrade_judge(&self, allow_transitive_major: bool) -> UpgradeJudge<'_> {
        UpgradeJudge {
            reader: self.ctx.reader,
            pctx: self.ctx.pctx,
            opts: self.ctx.opts,
            now: self.ws.now(),
            advisories: self.advisories.as_deref(),
            allow_transitive_major,
        }
    }

    /// Each pass judges the releases against the requirements of its own graph.
    async fn judge_upgrade_releases(
        &self,
        deps: Vec<Dependency>,
        allow_transitive_major: bool,
    ) -> Vec<FetchedRelease<Judged>> {
        self.ctx.progress.phase(format!(
            "fetching metadata for {} upgrade candidates",
            deps.len()
        ));
        let fctx = Workspace::fetch_context(self.ctx.pctx, self.ctx.opts);
        let judge = self.upgrade_judge(allow_transitive_major);
        self.ws
            .fetch_candidate_releases(
                self.ctx.reader,
                deps,
                &fctx,
                self.ctx.opts.candidate_scope(),
                self.ctx.progress,
                self.ctx.opts.fanout(),
            )
            .await
            .into_iter()
            .map(|FetchedRelease { dependency, result }| FetchedRelease {
                result: result.map(|releases| judge.judge(&dependency, releases)),
                dependency,
            })
            .collect()
    }

    async fn plan_upgrade_changes(&mut self, deps: &[Dependency]) -> PlannedUpgrade {
        let judged = self.judge_upgrade_releases(deps.to_vec(), false).await;
        let leaving = Self::line_leaving(deps, &judged);
        let (followers, ready): (Vec<_>, Vec<_>) =
            judged.iter().enumerate().partition(|(_, fact)| {
                let dep = &fact.dependency;
                !dep.direct
                    && fact.result.is_ok()
                    && leaving.contains(&(dep.package.name.clone(), dep.current.to_string()))
            });
        let changes = self.plan_moves(ready);
        let (deferred_copies, deferred): (Vec<_>, HashSet<_>) = followers
            .into_iter()
            .map(|(copy, fact)| {
                let dep = &fact.dependency;
                (copy, (dep.package.name.clone(), dep.current.to_string()))
            })
            .unzip();
        self.provenance.await_replan(deferred_copies);
        self.record_first_plan(judged);
        PlannedUpgrade { changes, deferred }
    }

    fn plan_moves<'c>(
        &mut self,
        judged: impl IntoIterator<Item = (usize, &'c FetchedRelease<Judged>)>,
    ) -> Vec<Change> {
        let rctx = upgrade_resolve_ctx(self.ctx.pctx, self.ctx.opts);
        let advisories = self.advisories.clone();
        let mut planned = Vec::new();
        for (copy, fact) in judged {
            let dep = &fact.dependency;
            let Judged { releases, verdict } = match &fact.result {
                Ok(judged) => judged,
                Err(error) => {
                    let diagnostic = self.project_diag(error, Some(&dep.package.name));
                    if let Some(origin) = self.origin_of(dep, copy) {
                        self.provenance.failed(origin, diagnostic.clone());
                    }
                    if !self.acc.errors.contains(&diagnostic) {
                        self.acc.errors.push(diagnostic);
                    }
                    continue;
                }
            };
            let advised = advisories
                .as_ref()
                .and_then(|project| project.classify(self.ctx.reader, dep, releases));
            let advisory_ctx = advised.as_ref().map(ClassifiedAdvisories::context);
            let effective = upgrade_view(dep);
            self.record_held_back_ceiling(&effective, releases, advisory_ctx.as_ref(), &rctx);
            // Surface an adoptable cross-major update the user could take with `--major` (it would
            // otherwise vanish from a default run even though `outdated` lists it).
            self.record_held_back_major(
                &effective,
                releases,
                advisory_ctx.as_ref(),
                &rctx,
                verdict.adoptable_target.as_ref(),
            );
            // A held dep (exact pin or commit pin) carries an `adoptable_target` for the report — the
            // version a human could manually pin to — but `upgrade` must never move it on its own.
            if verdict.status == cooldown_core::Status::Held {
                self.record_held_pin(&effective, releases, verdict);
                continue;
            }
            let Some(chosen) = verdict.candidates.iter().find(|candidate| {
                Some(&candidate.version) == verdict.adoptable_target.as_ref()
                    && candidate.version != dep.current
            }) else {
                continue;
            };
            let change = self.upgrade_change(chosen, dep, releases);
            self.remember_upgrade_fallbacks(&change, dep, releases, verdict);
            self.trace_tried(&change, dep, copy);
            planned.push(change);
        }
        sort_planned_changes(&mut planned);
        planned
    }

    /// Judge the current-line targets against the same lock as the primary requests.
    /// Only a primary rejection earns a row.
    async fn partition_upgrades(
        &mut self,
        plan: &[Change],
    ) -> cooldown_core::Result<(Vec<Change>, Vec<RejectedUpgrade>)> {
        let mut candidates = plan.to_vec();
        let mut alternatives = HashMap::new();
        candidates.extend(plan.iter().filter_map(|change| {
            let key = ChangeKey::of(change);
            let target = self.fallback_changes.get(&key)?.current_line.as_ref()?;
            alternatives.insert(ChangeKey::of(target), key);
            Some(target.clone())
        }));
        let mut rejected = self.static_holds(&mut candidates).await?;
        if !alternatives.is_empty() {
            candidates.retain(|change| !alternatives.contains_key(&ChangeKey::of(change)));
            rejected.retain(|item| {
                let key = ChangeKey::of(&item.change);
                let Some(targets) = alternatives
                    .get(&key)
                    .and_then(|k| self.fallback_changes.get_mut(k))
                else {
                    return true;
                };
                targets.current_line = None;
                false
            });
        }
        Ok((candidates, rejected))
    }

    async fn static_holds(
        &self,
        planned: &mut Vec<Change>,
    ) -> cooldown_core::Result<Vec<RejectedUpgrade>> {
        let skipped = self
            .ctx
            .writer
            .static_holds(&self.ctx.pctx.project, planned, &self.excluded_members)
            .await?;
        Ok(skipped
            .into_iter()
            .map(|skip| {
                let (change, info) = Self::skip_info(skip);
                TrialBlock::Held(info).reject(change)
            })
            .collect())
    }

    /// The starting graph supplies the companion verdicts and `outdated`'s copies.
    fn record_first_plan(&mut self, judged: Vec<FetchedRelease<Judged>>) {
        // A hidden transitive can connect two declared packages.
        for (key, security) in &self.security_by_change {
            if security.applied
                && let Some(plan) = self.planned_moves.get_mut(key)
            {
                plan.cooling_companion = report::cooling_companion(
                    self.ctx.reader,
                    &plan.change,
                    &self.last_gate_graph,
                    &judged,
                    self.ws.now(),
                );
            }
        }
        if self.acc.facts.is_none() {
            self.warn_of_unknown_ages(&judged);
            return;
        }
        // A row speaks about the starting copy, whichever pass moves it. So the window, the age
        // and the advisories of a copy that can cross are judged from there, on every line that
        // its requirers admit.
        let judge = self.upgrade_judge(true);
        let copies = judged
            .into_iter()
            .map(|mut fact| {
                let dep = &fact.dependency;
                if !dep.direct && !dep.hold_edges.is_empty() {
                    fact.result = fact.result.map(|judged| judge.judge(dep, judged.releases));
                }
                PlannedCopy {
                    fact,
                    outcome: None,
                }
            })
            .collect();
        if let Some(facts) = &mut self.acc.facts {
            facts.copies = Some(copies);
        }
    }

    /// Names the declared packages that the plan leaves out because no registry lists the locked
    /// version for cooldown, such as those of a private one.
    ///
    /// `outdated` has a row for each of them.
    fn warn_of_unknown_ages(&mut self, judged: &[FetchedRelease<Judged>]) {
        let copies: BTreeSet<_> = judged
            .iter()
            .filter(|fact| {
                // An undated newer release is a candidate, and says nothing about the locked one.
                let unknown = |judged: &Judged| {
                    judged.verdict.status == Status::UnknownAge
                        && judged.verdict.candidates.is_empty()
                };
                fact.dependency.direct && fact.result.as_ref().is_ok_and(unknown)
            })
            .map(|fact| {
                let dep = &fact.dependency;
                format!("{} {}", dep.package.name, dep.current)
            })
            .collect();
        if copies.is_empty() {
            return;
        }
        let copies = copies.into_iter().collect::<Vec<_>>().join(", ");
        let warning = Diagnostic::new(
            DiagnosticKind::UnknownAge,
            format!("no upgrade is planned for packages of unknown age: {copies}"),
        )
        .with_tool(self.ctx.tool_name())
        .with_project(self.project_label());
        if !self.acc.warnings.contains(&warning) {
            self.acc.warnings.push(warning);
        }
    }

    /// The first-plan copy that `dep`, at index `copy` in the plan reading it, is, when
    /// `outdated`'s dry run collects what the pass settled.
    ///
    /// A replan can find the original copy or the one its first upgrade landed.
    fn origin_of(&self, dep: &Dependency, copy: usize) -> Option<usize> {
        match &self.acc.facts.as_ref()?.copies {
            None => Some(copy),
            Some(first) => first
                .iter()
                .position(|planned| {
                    let first = &planned.fact.dependency;
                    first.package == dep.package
                        && first.current == dep.current
                        && first.direct == dep.direct
                        && (!dep.direct || first.members == dep.members)
                })
                .or_else(|| self.provenance.landed_origin(dep, &self.acc.items)),
        }
    }

    /// Remembers what planning knows of `change`, which moves `dep`, from the package's `releases`.
    ///
    /// The raise of a build-backend requirement is left out: it has no lock entry, so nothing in
    /// the graph can answer a hold of it.
    fn remember_move(&mut self, change: &Change, dep: &Dependency, releases: &[Release]) {
        if !change.downgrade && self.manifest_only.contains(&dep.package) {
            return;
        }
        let find = |version: &Version| releases.iter().find(|release| release.version == *version);
        let reaches = match (find(&change.from), find(&change.to)) {
            (Some(from), Some(target)) if !change.downgrade => releases
                .iter()
                .filter(|release| {
                    release.order >= target.order || !change.direct && release.major != from.major
                })
                .map(|release| release.version.clone())
                .collect(),
            _ => Vec::new(),
        };
        let planned = PlannedMove {
            change: change.clone(),
            release: LockedRelease::of(dep),
            reaches,
            cooling_companion: None,
        };
        let key = ChangeKey::of(change);
        // A held Go move onto another major reports the module path the graph still requires.
        if change.package != dep.package {
            let reported = key.clone().reported_as(&dep.package);
            self.planned_moves.insert(reported, planned.clone());
        }
        self.planned_moves.insert(key, planned);
    }

    /// Traces `change`, and the fallbacks it may be retried at, to the first-plan copy of `dep`
    /// it moves (see [`origin_of`](Self::origin_of)).
    fn trace_tried(&mut self, change: &Change, dep: &Dependency, copy: usize) {
        let Some(origin) = self.origin_of(dep, copy) else {
            return;
        };
        self.provenance.tried(change, origin, &dep.package);
        for alternative in self
            .fallback_changes
            .get(&ChangeKey::of(change))
            .into_iter()
            .flat_map(|targets| targets.lower.iter().chain(&targets.current_line))
        {
            self.provenance.tried(alternative, origin, &dep.package);
        }
    }

    /// Records the matured target hidden by a package-owned ceiling: a declared manifest upper
    /// bound, a configured `max-major`, the registry's `latest` dist-tag, or the project's Rust
    /// version.
    ///
    /// A default major-off run probes with majors enabled so it reports the ceiling that would
    /// still block `--major`, rather than giving the false advice to re-run with `--major`.
    fn record_held_back_ceiling(
        &mut self,
        dep: &Dependency,
        releases: &[Release],
        advisory: Option<&cooldown_core::AdvisoryContext<'_>>,
        rctx: &ResolveContext<'_>,
    ) {
        let probe_ctx = ResolveContext {
            allow_major: dep.direct,
            ..*rctx
        };
        // Advised like the planner: a security fix matured only under the shortened window must
        // still surface as a ceiling hold while the ceiling hides it.
        let Some(hold) = evaluate_ceiling_hold_advised(
            dep,
            releases,
            advisory,
            &self.ctx.pctx.policy.layers,
            &probe_ctx,
            self.ws.now(),
        ) else {
            return;
        };
        let reason = match hold.reason {
            CeilingReason::DeclaredBound => SkipReason::DeclaredBoundHeld,
            CeilingReason::MaxMajor => SkipReason::MaxMajorHeld,
            CeilingReason::DistTag => SkipReason::DistTagHeld,
            CeilingReason::RustVersion => SkipReason::RustVersionHeld,
        };
        let needs_rust = releases
            .iter()
            .find(|release| release.version == hold.target)
            .and_then(|release| release.needs_rust.as_deref());
        let change = Change {
            package: target_package_for(releases, dep, &hold.target),
            from: dep.current.clone(),
            to: hold.target,
            kind: hold.update_kind,
            downgrade: false,
            direct: dep.direct,
            members: dep.members.clone(),
        };
        // A held security fix must keep its provenance: without this the row reads as a routine
        // skip exactly when the security window is the only reason the target matured.
        if let Some(relevance) = &hold.security {
            self.security_by_change.insert(
                ChangeKey::of(&change),
                crate::app::workspace::security_info(relevance, &change.to),
            );
        }
        let message = match (reason, dep.declared_bound.as_deref(), needs_rust) {
            // `--rewrite` cannot lift a bound the writer never widens, so the row says to loosen
            // the requirement instead.
            (SkipReason::DeclaredBoundHeld, Some(bound), _)
                if !self.ctx.writer.widens_declared_bounds() =>
            {
                format!(
                    "held by the declared requirement `{bound}` in its manifest; loosen the requirement to adopt {}",
                    change.to
                )
            }
            (SkipReason::RustVersionHeld, _, Some(needed)) => format!(
                "needs Rust {needed}, newer than the project's rust-version; raise it to adopt {}",
                change.to
            ),
            _ => reason.message().to_string(),
        };
        self.remember_move(&change, dep, releases);
        self.record_change_skip(
            &change,
            Some(SkippedInfo {
                reason,
                message,
                offending: None,
            }),
        );
    }

    /// Records the matured target an authored exact pin on a direct dependency holds back.
    ///
    /// `upgrade` never rewrites such a pin, so without this row the dependency would vanish from
    /// the report although `outdated` lists it as held.
    /// The row names the pin and the members declaring it, so the reader knows which requirement
    /// to loosen.
    /// A requirer's exact pin, a graph ceiling rather than the dependency's own authored pin, does
    /// not hold a direct dependency here: [`upgrade_view`] plans it, and a pin its trial finds
    /// still in place gets that trial's [`SkipReason::ResolverConflict`] row.
    /// An undeclared dependency a graph ceiling holds gets no row, since it follows its requirers
    /// rather than moving on its own.
    fn record_held_pin(
        &mut self,
        dep: &Dependency,
        releases: &[Release],
        verdict: &cooldown_core::Verdict,
    ) {
        if !dep.direct || !dep.pinned {
            return;
        }
        let Some(target) = verdict
            .adoptable_target
            .as_ref()
            .filter(|target| **target != dep.current)
        else {
            return;
        };
        let candidate = verdict
            .candidates
            .iter()
            .find(|candidate| candidate.version == *target);
        let kind = candidate.map_or(UpdateKind::Minor, |candidate| candidate.kind);
        let security = candidate
            .and_then(|candidate| candidate.security.as_ref())
            .map(|relevance| crate::app::workspace::security_info(relevance, target));
        let change = Change {
            package: target_package_for(releases, dep, target),
            from: dep.current.clone(),
            to: target.clone(),
            kind,
            downgrade: false,
            direct: dep.direct,
            members: dep.members.clone(),
        };
        // Same provenance rule as the ceiling holds: a pinned-back security fix still says why
        // loosening the pin matters.
        if let Some(security) = security {
            self.security_by_change
                .insert(ChangeKey::of(&change), security);
        }
        self.remember_move(&change, dep, releases);
        self.record_change_skip(
            &change,
            Some(SkippedInfo {
                reason: SkipReason::PinHeld,
                message: pin_hold_message(dep, target, self.ctx.reader.pinned_in()),
                offending: None,
            }),
        );
    }

    /// On a default (major-off) run, record an adoptable cross-major update as a `needs --major`
    /// skip — only for a directly-declared, non-pinned dep where re-running with `--major` would
    /// actually adopt it. `scoped_target` is the major-off run's own adoptable target, so a
    /// coincident in-range adoptable is not re-flagged as a major.
    fn record_held_back_major(
        &mut self,
        dep: &Dependency,
        releases: &[Release],
        advisory: Option<&cooldown_core::AdvisoryContext<'_>>,
        rctx: &ResolveContext,
        scoped_target: Option<&Version>,
    ) {
        if self.ctx.opts.allow_major || !dep.direct || dep.pinned {
            return;
        }
        let major_rctx = ResolveContext {
            allow_major: true,
            ..*rctx
        };
        let major = evaluate_advised(
            dep,
            releases,
            advisory,
            &self.ctx.pctx.policy.layers,
            &major_rctx,
            self.ws.now(),
        );
        let Some(major_target) = major.adoptable_target else {
            return;
        };
        if Some(&major_target) == scoped_target {
            return;
        }
        let candidate = major
            .candidates
            .iter()
            .find(|candidate| candidate.version == major_target);
        let kind = candidate.map_or(UpdateKind::Major, |candidate| candidate.kind);
        let security = candidate
            .and_then(|candidate| candidate.security.as_ref())
            .map(|relevance| crate::app::workspace::security_info(relevance, &major_target));
        let change = Change {
            package: dep.package.clone(),
            from: dep.current.clone(),
            to: major_target,
            kind,
            // A held-back cross-major is a forward move the user could take with `--major`.
            downgrade: false,
            direct: dep.direct,
            members: dep.members.clone(),
        };
        // Same provenance rule as the ceiling holds: a cross-major security fix reported as
        // `needs --major` still says why taking it matters.
        if let Some(security) = security {
            self.security_by_change
                .insert(ChangeKey::of(&change), security);
        }
        self.remember_move(&change, dep, releases);
        self.record_change_skip(
            &change,
            Some(SkippedInfo {
                reason: SkipReason::NeedsMajor,
                message: SkipReason::NeedsMajor.message().to_string(),
                offending: None,
            }),
        );
    }

    /// The releases that a `fix` chooses from for each of `deps`, or the locked one alone where no
    /// list has it.
    async fn fetch_fix_releases(
        &self,
        deps: &[Dependency],
        fctx: &FetchContext<'_>,
    ) -> Vec<FetchedRelease<Vec<Release>>> {
        let fetched = self
            .ws
            .fetch_candidate_releases(
                self.ctx.reader,
                deps.to_vec(),
                fctx,
                self.ctx.opts.candidate_scope(),
                self.ctx.progress,
                self.ctx.opts.fanout(),
            )
            .await;
        // No listed release can be told older than a locked version that is missing there. Its own
        // date can still be known, as from the lock, and `check` judges it by that.
        let (listed, unlisted): (Vec<_>, Vec<_>) = fetched.into_iter().partition(|fact| {
            let locked = |release: &Release| release.version == fact.dependency.current;
            let releases = fact.result.as_ref();
            releases.map_or(true, |releases| releases.iter().any(locked))
        });
        let locked = self
            .ws
            .fetch_locked_releases(
                self.ctx.reader,
                unlisted.into_iter().map(|fact| fact.dependency).collect(),
                fctx,
                self.ctx.progress,
                self.ctx.opts.fanout(),
            )
            .await;
        let locked = locked.into_iter().map(|fact| FetchedRelease {
            result: fact.result.map(|locked| vec![locked]),
            dependency: fact.dependency,
        });
        listed.into_iter().chain(locked).collect()
    }

    /// Pass one of [`plan_fix_changes`](Self::plan_fix_changes): fetch releases, evaluate every
    /// candidate against the *current* resolution, and collect the round's violation set. The set
    /// keys the circular-hold discount in pass two: a graph hold contributed by a requirer that
    /// is itself in this set is conditioned on the resolution being fixed, not a real obstacle.
    ///
    /// Only *movable* violations enter the set: one the run may not downgrade (see
    /// [`immovable`](Self::immovable)) holds its dependents exactly like a compliant requirer.
    /// A violation with no matured target stays in the set: whether it can move is for the
    /// resolver to decide (the `icu_locale_fallback` shape — a fresh-era-only crate that simply
    /// drops out once its family moves — depends on discounting it).
    async fn evaluate_fix_candidates<'p>(
        &mut self,
        deps: &[Dependency],
        authority: FixAuthority,
        rctx: &ResolveContext<'_>,
        advisories: Option<&'p ProjectAdvisories>,
        errors: &mut Vec<Diagnostic>,
    ) -> (Vec<EvaluatedDep<'p>>, HashSet<(String, String)>) {
        let fctx = Workspace::fetch_context(self.ctx.pctx, self.ctx.opts);
        let fetched = self.fetch_fix_releases(deps, &fctx).await;
        let mut evaluated = Vec::new();
        let mut violations: HashSet<(String, String)> = HashSet::new();
        for FetchedRelease {
            dependency: mut dep,
            result,
        } in fetched
        {
            let mut releases = match result {
                Ok(releases) => releases,
                Err(error) => {
                    errors.push(self.project_diag(&error, Some(&dep.package.name)));
                    continue;
                }
            };
            let advise = |releases: &[Release]| {
                advisories.and_then(|project| project.classify(self.ctx.reader, &dep, releases))
            };
            let evaluate = |releases: &[Release], advised: Option<&ClassifiedAdvisories>| {
                evaluate_fix_advised(
                    &dep,
                    releases,
                    advised.map(ClassifiedAdvisories::context).as_ref(),
                    &self.ctx.pctx.policy.layers,
                    &dep_resolve_ctx(rctx, &dep),
                    self.ws.now(),
                )
            };
            let mut advised = advise(&releases);
            let mut fix = evaluate(&releases, advised.as_ref());
            if fix.current.status == Status::CurrentInCooldown
                && self.immovable(&dep, authority).is_none()
            {
                if matches!(self.mode, PlanMode::Fix { .. }) {
                    match self.ws.full_history(self.ctx.reader, &dep).await {
                        Ok(Some(history)) => {
                            // The advisories refer to the order of the releases.
                            advised = advise(&history);
                            fix = evaluate(&history, advised.as_ref());
                            releases = history;
                        }
                        Ok(None) => {}
                        Err(error) => {
                            errors.push(self.project_diag(&error, Some(&dep.package.name)));
                            continue;
                        }
                    }
                }
                let layers = &self.ctx.pctx.policy.layers;
                let ctx = dep_resolve_ctx(rctx, &dep);
                let wanted = better_downgrade(&dep, &releases, fix.target.as_ref(), layers, &ctx);
                let advisory_ctx = advised.as_ref().map(ClassifiedAdvisories::context);
                let windows =
                    PinWindows::new(&dep, advisory_ctx.as_ref(), layers, &ctx, self.ws.now());
                let matured = |release: &Release| windows.admits(release);
                match self
                    .ws
                    .date_older(
                        self.ctx.reader,
                        &dep,
                        &mut releases,
                        &wanted,
                        &matured,
                        &fctx,
                    )
                    .await
                {
                    Ok(true) => fix = evaluate(&releases, advised.as_ref()),
                    Ok(false) => {}
                    Err(error) => {
                        errors.push(self.project_diag(&error, Some(&dep.package.name)));
                        continue;
                    }
                }
                violations.insert((dep.package.name.clone(), dep.current.as_str().to_string()));
            }
            // Only concrete bounds can hold a fix or require making room for it.
            dep.hold_edges.retain(|edge| edge.bound.is_some());
            evaluated.push((dep, releases, fix, advised));
        }
        (evaluated, violations)
    }

    /// Plan downgrades for `fix`: every dependency whose locked version is too fresh moves to the
    /// newest matured version older than it. A pin is left in place with a warning unless
    /// `downgrade_pinned`; a violation with no matured older version is reported as a warning too.
    /// Warnings are returned (not emitted) so the fixpoint caller surfaces only the final round's —
    /// a dep held now may become fixable once an umbrella module ahead of it is downgraded.
    async fn plan_fix_changes(&mut self, deps: &[Dependency], authority: FixAuthority) -> FixPlan {
        self.ctx.progress.phase(format!(
            "fetching metadata for {} cooldown fix candidates",
            deps.len()
        ));
        let rctx = Workspace::resolve_ctx(self.ctx.pctx, self.ctx.opts);
        let repins_exact_pins = self.ctx.writer.repins_exact_pins();
        let advisories = self.advisories.clone();
        let mut planned = Vec::new();
        let mut warnings = Vec::new();
        let mut notes = HashMap::new();
        let mut errors = Vec::new();
        let (evaluated, violations) = self
            .evaluate_fix_candidates(deps, authority, &rctx, advisories.as_deref(), &mut errors)
            .await;
        let mut graph_held = Vec::new();
        for (index, (dep, releases, fix, advised)) in evaluated.iter().enumerate() {
            // Only a too-fresh pin needs fixing; a compliant (or exempt / unknown-age) dep is left
            // alone, so `fix` only ever touches what `check` would reject.
            if fix.current.status != Status::CurrentInCooldown {
                continue;
            }
            let advisory_ctx = advised.as_ref().map(ClassifiedAdvisories::context);
            // Pass two: re-judge the violation with circular holds discounted, so a family of
            // too-fresh versions holding each other in place is planned as a whole instead of
            // being reported graph-held member by member. The advisory context rides along, so a
            // discounted re-judge keeps any advisory-shortened window the first pass applied.
            let effective = effective_hold(dep, releases, &violations);
            let fix = if effective.discounted {
                evaluate_fix_advised(
                    &effective.dep,
                    releases,
                    advisory_ctx.as_ref(),
                    &self.ctx.pctx.policy.layers,
                    &dep_resolve_ctx(&rctx, dep),
                    self.ws.now(),
                )
            } else {
                fix.clone()
            };
            let immovable = self.immovable(dep, authority);
            let target = match fix_step(dep, &fix, immovable, repins_exact_pins) {
                FixStep::Leave => continue,
                FixStep::Hold(warning) => {
                    warnings.push(warning);
                    continue;
                }
                FixStep::GraphHeld(excluded) => {
                    graph_held.push(GraphHeldPin {
                        index,
                        excluded,
                        effective,
                    });
                    continue;
                }
                FixStep::Downgrade(target) => target,
            };
            let (change, note) =
                self.fix_target_change(dep, releases, advisory_ctx.as_ref(), target);
            notes.extend(note);
            planned.push(change);
        }
        sort_planned_changes(&mut planned);
        let plan = planned.clone();
        let rejected = self
            .static_holds(&mut planned)
            .await
            .unwrap_or_else(|error| {
                errors.push(self.project_diag(&error, None));
                planned.clear();
                Vec::new()
            });
        let held = if graph_held.is_empty() {
            HeldPins::default()
        } else {
            HeldPins {
                graph: evaluated
                    .into_iter()
                    .map(|(dep, releases, ..)| (dep, releases))
                    .collect(),
                pins: graph_held,
            }
        };
        FixPlan {
            plan,
            changes: planned,
            rejected,
            warnings,
            notes,
            held,
            errors,
        }
    }

    /// What prevents this run from downgrading `dep`.
    fn immovable(&self, dep: &Dependency, authority: FixAuthority) -> Option<room::Immovable> {
        // `fix` plans the selected packages alone, while the reconciliation of an `upgrade` reads
        // the whole graph.
        let locked_before_the_run = self
            .starting_pins
            .get(&declaration_id(dep))
            .is_some_and(|pins| pins.iter().any(|pin| pin.version == dep.current));
        if self.is_acknowledged(dep, self.project_label()) {
            Some(room::Immovable::Acknowledged)
        } else if locked_before_the_run
            && !Workspace::package_in_scope(self.ctx.opts, &dep.package.name)
        {
            Some(room::Immovable::Unselected)
        } else if authority.transitive == TransitiveGate::Allow && !dep.direct {
            Some(room::Immovable::TransitiveAllowed)
        } else if dep.pinned && !authority.downgrade_pinned {
            Some(room::Immovable::Pinned)
        } else {
            None
        }
    }

    /// Whether the baseline acknowledges the locked version of `dep` in `project`.
    fn is_acknowledged(&self, dep: &Dependency, project: &str) -> bool {
        self.ws.baseline.is_acknowledged(
            self.ctx.tool_name(),
            project,
            &dep.package.name,
            dep.current.as_str(),
            dep.package.registry.as_deref(),
            self.ws.now(),
        )
    }

    /// The downgrade of `dep` to `target`, recording the window it is judged against, and the
    /// advisory it re-enters, if any, as the change's note.
    fn fix_target_change(
        &mut self,
        dep: &Dependency,
        releases: &[Release],
        advisory_ctx: Option<&cooldown_core::AdvisoryContext<'_>>,
        target: Version,
    ) -> (Change, Option<(ChangeKey, String)>) {
        let kind = releases
            .iter()
            .find(|release| release.version == target)
            .and_then(|release| release.kind_from_current)
            .unwrap_or(UpdateKind::Minor);
        let change = fix_change(releases, dep, target, kind);
        self.remember_move(&change, dep, releases);
        if let Some(landing) = releases.iter().find(|release| release.version == change.to) {
            let rctx = Workspace::resolve_ctx(self.ctx.pctx, self.ctx.opts);
            let layers = &self.ctx.pctx.policy.layers;
            let windows = PinWindows::new(dep, advisory_ctx, layers, &rctx, self.ws.now());
            self.cutoff_by_change.insert(
                ChangeKey::of(&change),
                admitting_cutoff(&windows.of(landing), self.ws.now()),
            );
        }
        let note = reintroduction_step(
            dep,
            releases,
            &change.to,
            advisory_ctx,
            self.ctx.opts.dry_run,
        )
        .map(|note| (ChangeKey::of(&change), note));
        (change, note)
    }

    /// Plans the rooms for a stalled round's graph-held pins: older requirer versions that admit
    /// an older version of each pin (see [`room`]), or the warning saying why there is none.
    async fn plan_rooms(
        &mut self,
        held: HeldPins,
        authority: FixAuthority,
        limits: RoomLimits<'_>,
    ) -> RoundRooms {
        let mut round = RoundRooms::default();
        if held.pins.is_empty() {
            return round;
        }
        let rctx = Workspace::resolve_ctx(self.ctx.pctx, self.ctx.opts);
        let (graph, positions) = self.room_graph(&held.graph, authority, limits, &rctx);
        let admission = WorkspaceAdmission {
            ws: self.ws,
            reader: self.ctx.reader,
        };
        for pin in &held.pins {
            let Some((dep, releases)) = held.graph.get(pin.index) else {
                continue;
            };
            let warning = |obstacle: Option<&str>| pin.warning(dep, releases, obstacle);
            let violation = BaselineViolation {
                package: dep.package.clone(),
                version: dep.current.clone(),
            };
            if limits
                .rooms_for
                .is_some_and(|rooms_for| !rooms_for.contains(&violation))
            {
                continue;
            }
            let key: room::NodeKey = (dep.package.name.clone(), dep.current.clone());
            let proposals = match room::propose(&key, &graph, &admission, MAX_ROOM_TRIALS).await {
                Ok(room::Proposals::Rooms(proposals)) => proposals,
                Ok(room::Proposals::Blocked(blocked)) => {
                    round
                        .warnings
                        .push(warning(Some(&blocked_obstacle(&blocked))));
                    continue;
                }
                Ok(room::Proposals::Unknown) => {
                    round.warnings.push(warning(None));
                    continue;
                }
                Err(error) => {
                    round
                        .errors
                        .push(self.project_diag(&error, Some(&dep.package.name)));
                    round.warnings.push(warning(None));
                    continue;
                }
            };
            let mut planned = Vec::new();
            let mut blocked = None;
            // Each room has to land whole. Removing only its held changes would
            // try a different proposal from the one the graph admitted.
            for mut proposal in self.room_proposals(proposals, &held.graph, &positions) {
                match self.static_holds(&mut proposal.changes).await {
                    Ok(items) if items.is_empty() => planned.push(proposal),
                    Ok(items) => blocked = items.into_iter().next().map(|item| item.block),
                    Err(error) => round
                        .errors
                        .push(self.project_diag(&error, Some(&dep.package.name))),
                }
            }
            let Some(first) = planned.first() else {
                round.warnings.push(warning(match &blocked {
                    Some(TrialBlock::Held(skip)) => Some(&skip.message),
                    _ => None,
                }));
                continue;
            };
            let moves = first
                .changes
                .iter()
                .filter(|change| change.package.name != dep.package.name)
                .map(|change| format!("{} to {}", change.package.name, change.to))
                .collect::<Vec<_>>()
                .join(", ");
            round.rooms.push(RoomPlan {
                held: dep.package.name.clone(),
                proposals: planned,
                refused: warning(Some(&format!("the resolver refused moving {moves}"))),
                untried: warning(None),
            });
        }
        round
    }

    /// The round's graph as the room search reads it, each package with the versions it may move
    /// to and whether it may move, beside each package's position among `evaluated`.
    fn room_graph<'e>(
        &self,
        evaluated: &'e [HeldDep],
        authority: FixAuthority,
        limits: RoomLimits<'_>,
        rctx: &ResolveContext<'_>,
    ) -> (
        HashMap<room::NodeKey, room::Node<'e>>,
        HashMap<room::NodeKey, usize>,
    ) {
        let mut positions = HashMap::new();
        let mut graph = HashMap::new();
        for (index, (dep, releases)) in evaluated.iter().enumerate() {
            let layers = &self.ctx.pctx.policy.layers;
            let ctx = dep_resolve_ctx(rctx, dep);
            let advisories = self.advisories.as_deref();
            let advised =
                advisories.and_then(|project| project.classify(self.ctx.reader, dep, releases));
            let advisory_ctx = advised.as_ref().map(ClassifiedAdvisories::context);
            let windows = PinWindows::new(dep, advisory_ctx.as_ref(), layers, &ctx, self.ws.now());
            let mut candidates = downgrade_candidates(dep, releases, &windows, layers, &ctx);
            floor_at_trial_start(dep, releases, limits.trial, &mut candidates);
            let key: room::NodeKey = (dep.package.name.clone(), dep.current.clone());
            positions.insert(key.clone(), index);
            graph.insert(
                key,
                room::Node {
                    dep,
                    releases,
                    candidates,
                    immovable: self.immovable(dep, authority),
                },
            );
        }
        (graph, positions)
    }

    /// The batches of `proposals`, each the downgrade of every package its room moves.
    fn room_proposals(
        &mut self,
        proposals: Vec<room::Room>,
        evaluated: &[HeldDep],
        positions: &HashMap<room::NodeKey, usize>,
    ) -> Vec<RoomProposal> {
        let advisories = self.advisories.clone();
        let mut planned = Vec::new();
        for proposal in proposals {
            let mut changes = Vec::new();
            let mut notes = Vec::new();
            for (node, target) in proposal {
                let Some((dep, releases)) =
                    positions.get(&node).and_then(|index| evaluated.get(*index))
                else {
                    continue;
                };
                let advised = advisories
                    .as_deref()
                    .and_then(|project| project.classify(self.ctx.reader, dep, releases));
                let advisory_ctx = advised.as_ref().map(ClassifiedAdvisories::context);
                let (change, note) =
                    self.fix_target_change(dep, releases, advisory_ctx.as_ref(), target);
                notes.extend(note);
                changes.push(change);
            }
            sort_planned_changes(&mut changes);
            planned.push(RoomProposal { changes, notes });
        }
        planned
    }

    /// Apply `fix` downgrades round by round until the graph stops changing: each round re-discovers
    /// the (re-locked) graph and re-plans, because a downgrade can free a dep that was graph-held a
    /// round earlier. The deferred unfixable warnings are surfaced once, from the settling round.
    #[tracing::instrument(skip_all, fields(project = %self.ctx.pctx.rel_path, tool = %self.ctx.pctx.tool))]
    async fn fix_to_fixpoint(
        &mut self,
        mut deps: Vec<Dependency>,
        authority: FixAuthority,
        state: &mut TrialState,
    ) -> MutationFlow {
        let budget = self.ctx.opts.fix_round_budget.unwrap_or(MAX_FIX_ROUNDS);
        let limits = RoomLimits {
            rooms_for: None,
            trial: &[],
        };
        for _ in 0..budget {
            let mut fix = self.plan_fix_changes(&deps, authority).await;
            self.acc.errors.append(&mut fix.errors);
            let mut applied = 0;
            let mut stalled = None;
            if !fix.changes.is_empty() {
                self.ctx
                    .progress
                    .candidates(&fix.changes, "checking cooldown fixes");
                let mut outcome = Box::pin(self.apply_fix_round(&fix, state)).await;
                self.ctx.progress.candidates_decided(&fix.changes);
                applied = outcome.applied_count();
                Self::advance_trial_state(&outcome, state);
                let ended = outcome.has_restore_conflict() || cooldown_core::interrupt::requested();
                if applied > 0 {
                    // The next round plans what this one held again.
                    outcome.take_holds();
                }
                if applied > 0 || ended {
                    self.merge_batch_outcome(outcome)?;
                } else {
                    // So does the round after a room that lands.
                    stalled = Some(outcome);
                }
            }
            if applied == 0 {
                // Rooms are searched only once a round's own changes landed nothing and failed
                // nothing: a later round may free a held pin, and a failed one says the project
                // is in no state for another trial.
                let landed = if stalled.as_ref().is_some_and(|o| o.errored_count() > 0) {
                    fix.warnings.extend(fix.held.unsearched());
                    false
                } else {
                    let round = Box::pin(self.plan_rooms(fix.held, authority, limits)).await;
                    self.acc.errors.extend(round.errors);
                    fix.warnings.extend(round.warnings);
                    let search =
                        Box::pin(self.make_room(round.rooms, &fix.plan, state, None)).await;
                    fix.warnings.extend(search.warnings);
                    for outcome in search.outcomes {
                        self.merge_batch_outcome(outcome)?;
                    }
                    search.landed
                };
                if !landed {
                    self.record_rejections(fix.rejected);
                    self.emit_fix_warnings(fix.warnings);
                    return self.merge_batch_outcomes(stalled);
                }
            }
            let Some(next) = self.scoped_deps(GraphRead::Replan).await else {
                return ControlFlow::Continue(());
            };
            deps = next;
        }
        // The round budget ran out with the final round still applying changes, so the re-plan
        // that normally surfaces residual violations never ran — and a round's apply can itself
        // float fresh collateral (the atomic reconcile resolves new era-mates against the live
        // registry). Without this pass those residuals would exit silently as a clean success
        // while the very next `check` fails. One plan-only pass turns them into warnings (each
        // marking the run incomplete); its still-plannable changes are deliberately not applied —
        // the budget is spent.
        // This pass applies nothing, so none of its advisory notes can be published.
        let mut fix = self.plan_fix_changes(&deps, authority).await;
        self.acc.errors.extend(fix.errors);
        self.record_rejections(fix.rejected);
        // A graph-held pin may still have a room this pass does not search.
        let pins = fix
            .changes
            .iter()
            .filter_map(|change| self.planned_moves.get(&ChangeKey::of(change)))
            .map(|planned| planned.release.clone())
            .chain(fix.held.releases());
        for release in pins {
            let (name, from) = (&release.package.name, &release.version);
            fix.warnings.push(FixWarning {
                message: format!(
                    "{name}@{from} is still younger than its cooldown after {budget} fix rounds; rerun fix"
                ),
                release,
            });
        }
        self.emit_fix_warnings(fix.warnings);
        ControlFlow::Continue(())
    }

    /// Applies one round's downgrades as one batch or, when that would leave another project's lock
    /// unresolvable, as the first smaller batch that does not.
    ///
    /// A refused batch leaves the project as it was, so each attempt starts from the graph the
    /// round was planned on, and the one that lands is the round's result.
    /// What it left out is planned again on the graph it leaves, if that still needs it, so only a
    /// round that lands nothing holds its changes.
    async fn apply_fix_round(&mut self, fix: &FixPlan, state: &TrialState) -> BatchOutcome {
        let ends_round = |outcome: &BatchOutcome| {
            outcome.applied_count() > 0
                || outcome.errored_count() > 0
                || outcome.has_restore_conflict()
        };
        let mut round = self.apply_fix_batch(&fix.changes, fix, state, None).await;
        if ends_round(&round) {
            return round;
        }
        let Some(refusal) = round.other_lock.take() else {
            return round;
        };
        let mut holds = round.take_holds();
        for attempt in smaller_fix_rounds(&fix.changes) {
            let mut outcome = self.apply_fix_batch(&attempt, fix, state, None).await;
            if ends_round(&outcome) {
                return outcome;
            }
            // A refusal names one conflict, so an attempt speaks for its only suspect, or for the
            // other changes when it has none.
            let judged = match suspects(&attempt)[..] {
                [] => attempt.iter().collect(),
                [suspect] => vec![suspect],
                _ => continue,
            };
            let mut own = outcome.take_holds();
            for change in judged {
                let key = ChangeKey::of(change);
                if let Some(reason) = own.remove(&key).or_else(|| outcome.other_lock.clone()) {
                    holds.insert(key, reason);
                }
            }
        }
        for change in &fix.changes {
            let held = holds.remove(&ChangeKey::of(change));
            let held = held.unwrap_or_else(|| refusal.clone());
            round.items.push(self.change_skip_item(change, Some(held)));
        }
        round
    }

    async fn apply_fix_batch(
        &mut self,
        changes: &[Change],
        fix: &FixPlan,
        state: &TrialState,
        rollback: Option<&mut TrialRollback>,
    ) -> BatchOutcome {
        let provenance = BatchProvenance {
            notes: fix.notes.clone(),
            made_room_for: None,
        };
        self.apply_batch_with_rollback(
            changes.to_vec(),
            &fix.plan,
            state,
            rollback,
            provenance,
            TargetSearch::Exhaustive,
        )
        .await
    }

    /// Downgrade any too-fresh transitive a forward `upgrade` move floated up, to a fixpoint — the
    /// `fix` half of a single-pass `upgrade`. Each downgrade batch is applied, re-locked, and
    /// verified like the forward batch that made it necessary.
    ///
    /// `reconcile_needed` gates only **entry**; the rounds then run to a fixpoint on progress, like
    /// [`fix_to_fixpoint`](Self::fix_to_fixpoint). A round's downgrades can make a violation that
    /// was graph-held plannable (maturing `zbus_macros` down lowers the floor its `^` requirement
    /// put under `zbus_names`), and that unblocking raises no *new* violation — so re-arming on new
    /// violations alone would stop after one round and leave the now-plannable violation fresh, for
    /// the final residual gate to then roll the whole batch back.
    ///
    /// Reconciliation can move a copy only partly toward an original or alternative target.
    /// The writer needs both sets of requests to recognize those partial moves.
    #[tracing::instrument(skip_all, fields(project = %self.ctx.pctx.rel_path, tool = %self.ctx.pctx.tool))]
    async fn reconcile_to_fixpoint(
        &mut self,
        state: &mut TrialState,
        rollback: &mut TrialRollback,
        withheld: &[Change],
    ) -> Vec<BatchOutcome> {
        let mut outcomes = Vec::new();
        state.reconcile_needed = false;
        let authority = FixAuthority {
            transitive: TransitiveGate::Enforce,
            downgrade_pinned: false,
        };
        let budget = self.ctx.opts.fix_round_budget.unwrap_or(MAX_FIX_ROUNDS);
        for _ in 0..budget {
            self.ctx
                .progress
                .phase("reconciling transitive cooldown violations");
            let deps = match self.read_reconcile_deps().await {
                Ok(deps) => deps,
                Err(error) => {
                    let mut outcome = BatchOutcome::default();
                    outcome.errors.push(self.project_diag(&error, None));
                    outcomes.push(outcome);
                    return outcomes;
                }
            };
            // The gate over the trial's final graph decides what the upgrade answers for.
            let mut fix = self.plan_fix_changes(&deps, authority).await;
            fix.plan.extend_from_slice(withheld);
            if !fix.errors.is_empty() {
                let mut outcome = BatchOutcome::default();
                outcome.errors = fix.errors;
                outcome.strict_incomplete = true;
                outcomes.push(outcome);
                return outcomes;
            }
            let mut applied = 0;
            if !fix.changes.is_empty() {
                let outcome = self
                    .apply_fix_batch(&fix.changes, &fix, state, Some(rollback))
                    .await;
                applied = outcome.applied_count();
                let failed = outcome.errored_count() > 0 || outcome.has_restore_conflict();
                Self::advance_trial_state(&outcome, state);
                outcomes.push(outcome);
                if failed && applied == 0 {
                    return outcomes;
                }
            }
            if applied == 0 {
                // The upgrade answers only for the violations it introduced.
                let introduced: HashSet<BaselineViolation> = state
                    .baseline_violations
                    .difference(&self.starting_violations)
                    .cloned()
                    .collect();
                let limits = RoomLimits {
                    rooms_for: Some(&introduced),
                    trial: withheld,
                };
                let round = Box::pin(self.plan_rooms(fix.held, authority, limits)).await;
                if !round.errors.is_empty() {
                    let mut outcome = BatchOutcome::default();
                    outcome.errors = round.errors;
                    outcomes.push(outcome);
                    return outcomes;
                }
                let search = self.make_room(round.rooms, &fix.plan, state, Some(&mut *rollback));
                let search = Box::pin(search).await;
                outcomes.extend(search.outcomes);
                if !search.landed {
                    return outcomes;
                }
            }
        }
        outcomes
    }

    /// Tries each room in turn, every proposal as a batch that lands whole, until one lands.
    ///
    /// An attempt that does not land keeps only its errors ([`BatchReport::discard_verdicts`]).
    /// A room none of whose proposals lands warns of its pin.
    /// An attempt that errs or cannot restore ends the search, since a later one would meet the
    /// same state, and every room left warns of its pin.
    async fn make_room(
        &mut self,
        rooms: Vec<RoomPlan>,
        withheld: &[Change],
        state: &mut TrialState,
        mut rollback: Option<&mut TrialRollback>,
    ) -> RoomSearch {
        let mut search = RoomSearch::default();
        let mut rooms = rooms.into_iter();
        while let Some(mut room) = rooms.next() {
            for (index, proposal) in room.proposals.into_iter().enumerate() {
                self.ctx
                    .progress
                    .candidates(&proposal.changes, format!("making room for {}", room.held));
                let decided = proposal.changes.clone();
                let mut outcome = self
                    .apply_batch_with_rollback(
                        proposal.changes,
                        withheld,
                        state,
                        rollback.as_deref_mut(),
                        BatchProvenance {
                            notes: proposal.notes.into_iter().collect(),
                            made_room_for: Some(room.held.clone()),
                        },
                        TargetSearch::Exhaustive,
                    )
                    .await;
                self.ctx.progress.candidates_decided(&decided);
                Self::advance_trial_state(&outcome, state);
                let landed = outcome.applied_count() > 0;
                let failed = outcome.errored_count() > 0 || outcome.has_restore_conflict();
                if !landed {
                    // What the attempt decided about its parts describes a lock the run did not
                    // keep.
                    outcome.discard_verdicts();
                }
                // The warning names the first proposal's moves.
                if index == 0
                    && let Some(refusal) = &outcome.other_lock
                {
                    room.refused.message = format!("{}; {}", room.refused.message, refusal.message);
                }
                search.outcomes.push(outcome);
                if landed {
                    search.landed = true;
                    return search;
                }
                if failed {
                    search.warnings.push(room.untried);
                    search.warnings.extend(rooms.map(|room| room.untried));
                    return search;
                }
            }
            search.warnings.push(room.refused);
        }
        search
    }

    fn emit_fix_warnings(&mut self, warnings: Vec<FixWarning>) {
        for FixWarning { release, message } in warnings {
            let package = release.package.name.clone();
            let hold = self.warning_hold(release, &package, message);
            self.held_warnings.push(hold);
        }
    }

    /// The hold that warns of `release`, whose package the report calls `package`.
    fn warning_hold(&self, release: LockedRelease, package: &str, message: String) -> Hold {
        let warning = Diagnostic::new(DiagnosticKind::Held, message)
            .with_tool(self.ctx.tool_name())
            .with_project(self.project_label.clone())
            .with_package(package);
        Hold {
            release: Some(release),
            report: HoldReport::Warning(warning),
            incomplete: true,
        }
    }

    /// Applies one trial's planned changes as one resolver batch under one rollback journal.
    ///
    /// A whole-graph resolver settles candidate interactions in one consistent lock. The caller may
    /// restore and partition a policy-rejected multi-change trial, but this method's outcome remains
    /// invisible to the report until the caller keeps and merges it.
    async fn apply_batch(&mut self, changes: Vec<Change>, state: &TrialState) -> BatchOutcome {
        self.apply_batch_with_rollback(
            changes,
            &[],
            state,
            None,
            BatchProvenance::default(),
            TargetSearch::Exhaustive,
        )
        .await
    }

    /// `withheld` are planned candidates the batch leaves out, which the writer only observes
    /// ([`PreparedMutation::withheld`](cooldown_core::PreparedMutation::withheld)).
    /// `provenance` carries what the batch's committed rows say beyond the changes; a room batch
    /// lands whole or not at all ([`BatchProvenance::made_room_for`]).
    #[tracing::instrument(skip_all, fields(project = %self.ctx.pctx.rel_path, tool = %self.ctx.pctx.tool))]
    async fn apply_batch_with_rollback(
        &mut self,
        changes: Vec<Change>,
        withheld: &[Change],
        state: &TrialState,
        mut rollback: Option<&mut TrialRollback>,
        provenance: BatchProvenance,
        search: TargetSearch,
    ) -> BatchOutcome {
        let mut outcome = BatchOutcome::default();
        if changes.is_empty() {
            return outcome;
        }
        let plan = self.batch_plan(&changes, state, search);
        self.ctx
            .progress
            .phase(format!("applying {} planned changes", changes.len()));
        self.ctx.progress.policy_pass(&changes);
        let prepared = match self
            .prepare_batch_journal(&plan, withheld, rollback.as_deref_mut())
            .await
        {
            Ok(prepared) => prepared,
            // Nothing ran, so the failure is the project's rather than any one change's, and it
            // settles every copy the pass tried and left undecided.
            Err(error) => {
                outcome.errors.push(self.project_diag(&error, None));
                return outcome;
            }
        };
        // A starting verification that could not put the lock back left a file holding bytes
        // cooldown cannot attribute, so no later native command, a `fix` round's final frozen
        // check included, may run over it.
        if let Err(error) = Box::pin(self.judge_starting_lock(prepared.journal())).await {
            outcome.errors.push(self.restore_conflict_diag(&error));
            outcome.mark_restore_conflict();
            return outcome;
        }

        // The apply and the native settlement below are heap-pinned, so their futures do not
        // deepen the batch's own, which every trial nests on a possibly small thread stack.
        let Some(mutation) =
            Box::pin(self.apply_prepared_batch(&prepared, &mut outcome, &changes)).await
        else {
            return outcome;
        };
        let journal = prepared.journal();
        let mut expected = mutation.expected;
        let report = mutation.report;
        outcome.baseline = rollback.as_ref().map(|_| Arc::clone(prepared.baseline()));
        outcome.attestation = Some(Box::new(HoldAttestation::of(&report, &changes)));
        // Candidates recovery dropped for a non-resolver failure (verification, stale lock — e.g.
        // a peer contract the resolve broke without a culpable candidate) are per-candidate
        // errors: rendering them as skips would hide a real defect behind "the resolver rejected
        // this change" and a `0 errors` summary.
        self.add_recovery_errors(&mut outcome, mutation.rejected);
        let report = match self.verify_apply_report(report, &changes).await {
            Ok(report) => report,
            Err(error) => {
                self.restore_journal_into_outcome(journal, &expected, &mut outcome);
                self.add_change_errors(&mut outcome, &error, &changes);
                return outcome;
            }
        };

        let whole = provenance.made_room_for.is_some();
        let report = self.classify_batch_report(report, &changes, whole, &mut outcome);
        if !report.planned_applied {
            // No requested target landed, or a room did not land whole: roll any resolver movement
            // back to the captured state instead of committing a collateral-only or partial
            // mutation.
            self.restore_journal_into_outcome(journal, &expected, &mut outcome);
            return outcome;
        }

        let verified = self
            .verify_batch_graph(&mut outcome, &changes, &report, state, &expected)
            .await;
        let Some(mut committed) = verified.filter(|_| !self.record_interruption(&mut outcome))
        else {
            self.restore_journal_into_outcome(journal, &expected, &mut outcome);
            return outcome;
        };
        let settlement = BatchSettlement {
            journal,
            changes: &changes,
            report: &report,
        };
        if !Box::pin(self.settle_native_batch(
            &mut outcome,
            &settlement,
            &mut expected,
            committed.native_edit.as_ref(),
            rollback.is_none(),
        ))
        .await
        {
            return outcome;
        }

        self.capture_reintroduction_evidence(&changes, &report)
            .await;
        self.retain_lock(&expected);
        committed.verified = self.verify_batch(&settlement, &expected).map(Box::new);
        self.commit_batch_report(&mut outcome, &changes, report, committed, provenance);
        if let Some(rollback) = rollback
            && let Err(error) = rollback.accept(expected)
        {
            outcome.errors.push(self.project_diag(&error, None));
            outcome.mark_restore_conflict();
        }
        outcome
    }

    /// Applies a prepared batch, reporting a failure on its `changes` in `outcome`.
    ///
    /// The apply is resilient: when the joint resolve is unsatisfiable as a whole because of one
    /// unfetchable or conflicting candidate, it isolates that one and applies the rest rather than
    /// holding every candidate.
    async fn apply_prepared_batch(
        &self,
        prepared: &cooldown_core::PreparedMutation,
        outcome: &mut BatchOutcome,
        changes: &[Change],
    ) -> Option<super::super::resilient_apply::AppliedMutation> {
        match super::super::resilient_apply::apply_resilient_with_observer(
            self.ctx.writer,
            prepared,
            self.ctx.progress,
            self.ctx.source_root,
        )
        .await
        {
            Ok(mutation) => Some(mutation),
            Err(super::super::resilient_apply::ApplyFailure::Failed(error)) => {
                self.add_change_errors(outcome, &error, changes);
                None
            }
            Err(super::super::resilient_apply::ApplyFailure::RestoreConflict(error)) => {
                outcome.mark_restore_conflict();
                self.add_change_errors(outcome, &error, changes);
                None
            }
        }
    }

    /// Settles the native side of a verified batch while its journal can still restore it, and
    /// returns whether the batch may commit; otherwise `outcome` holds the restored batch.
    ///
    /// The assessed `edit` is written exactly as assessed and only into `expected`, the state the
    /// journal expects, so a restore takes it back with the lock.
    /// A trial's verdict includes both once all its batches settle (see
    /// [`settled_trial_block`](Self::settled_trial_block)); a `standalone` batch, such as a `fix`
    /// round, commits on its own, so the native gate and the other projects' locks judge it here.
    async fn settle_native_batch(
        &mut self,
        outcome: &mut BatchOutcome,
        settlement: &BatchSettlement<'_>,
        expected: &mut ProjectMutationState,
        edit: Option<&cooldown_core::NativeEdit>,
        standalone: bool,
    ) -> bool {
        let BatchSettlement {
            journal,
            changes,
            report,
        } = *settlement;
        if let Some(edit) = edit
            && let Err(error) = expected.write_owned(&edit.path, &edit.contents)
        {
            self.restore_failed_batch(outcome, journal, expected, &error, changes, report);
            return false;
        }
        if !standalone {
            return true;
        }
        self.native_batch_backstop(outcome, settlement, expected)
            .await
            && self
                .other_lock_backstop(outcome, settlement, expected)
                .await
    }

    /// Runs the writer's native backstop on a verified batch that commits on its own, and
    /// returns whether the batch may commit.
    ///
    /// The verification starts from `expected`, which takes a successful run's write to a file the
    /// tool may write, and nothing else.
    /// A refusal of a version the starting lock did not already have refused restores the batch
    /// and holds each change it applied by that version; any other failure restores it and
    /// reports the error, never a hold.
    async fn native_batch_backstop(
        &mut self,
        outcome: &mut BatchOutcome,
        settlement: &BatchSettlement<'_>,
        expected: &mut ProjectMutationState,
    ) -> bool {
        let BatchSettlement {
            journal,
            changes,
            report,
        } = *settlement;
        let project = &self.ctx.pctx.project;
        if !self.ctx.writer.accepts_native_admissions(project) {
            return true;
        }
        self.ctx
            .progress
            .phase("verifying the lock against the native release-age policy");
        let verdict = self
            .ctx
            .writer
            .native_gate_refusal(
                NativeGateQuery {
                    project,
                    published: &self.published_times,
                    evaluated_at: self.ws.now(),
                },
                expected,
            )
            .await;
        match verdict.map(|refusal| self.new_native_refusal(refusal)) {
            Ok(None) => true,
            Ok(Some(refusal)) => {
                self.restore_journal_into_outcome(journal, expected, outcome);
                for change in changes
                    .iter()
                    .filter(|change| report.applied.contains(&ChangeKey::of(change)))
                {
                    outcome.items.push(
                        self.change_skip_item(change, Some(native_refusal_skip(change, &refusal))),
                    );
                }
                false
            }
            Err(error) => {
                self.restore_failed_batch(outcome, journal, expected, &error, changes, report);
                false
            }
        }
    }

    /// Checks that a verified batch that commits on its own leaves every other project's lock
    /// resolvable, and returns whether it may commit.
    ///
    /// A refusal restores the batch and sets
    /// [`BatchReport::other_lock`](batch::BatchReport::other_lock); any other failure restores it
    /// and reports the error, never a refusal.
    async fn other_lock_backstop(
        &mut self,
        outcome: &mut BatchOutcome,
        settlement: &BatchSettlement<'_>,
        expected: &ProjectMutationState,
    ) -> bool {
        let BatchSettlement {
            journal,
            changes,
            report,
        } = *settlement;
        match self.other_lock_refusal().await {
            Ok(None) => true,
            Ok(refusal) => {
                self.restore_journal_into_outcome(journal, expected, outcome);
                outcome.other_lock = refusal;
                false
            }
            Err(error) => {
                self.restore_failed_batch(outcome, journal, expected, &error, changes, report);
                false
            }
        }
    }

    /// Restores a verified batch whose commit failed with `error`, reporting the failure on each
    /// change the batch applied.
    fn restore_failed_batch(
        &self,
        outcome: &mut BatchOutcome,
        journal: &ProjectMutationJournal,
        expected: &ProjectMutationState,
        error: &cooldown_core::CoreError,
        changes: &[Change],
        report: &VerifiedBatchReport,
    ) {
        self.restore_journal_into_outcome(journal, expected, outcome);
        self.add_change_errors(
            outcome,
            error,
            changes
                .iter()
                .filter(|change| report.applied.contains(&ChangeKey::of(change))),
        );
    }

    /// Captures the journal of the batch `plan` describes and preserves it into `rollback`.
    async fn prepare_batch_journal(
        &mut self,
        plan: &Plan,
        withheld: &[Change],
        rollback: Option<&mut TrialRollback>,
    ) -> cooldown_core::Result<cooldown_core::PreparedMutation> {
        let prepared = self
            .ctx
            .prepare_mutation(plan, &self.leased_shared_files)
            .await?
            .withholding(withheld);
        self.observe_lock(prepared.journal()).await;
        if let Some(rollback) = rollback {
            rollback.preserve(prepared.journal())?;
        }
        Ok(prepared)
    }

    fn batch_plan(&self, changes: &[Change], state: &TrialState, search: TargetSearch) -> Plan {
        Plan {
            changes: changes.to_vec(),
            evaluated_at: Some(self.ws.now()),
            rewrite: self.ctx.opts.rewrite,
            // Only `fix --downgrade-pinned` authorizes rewriting a pin; the downgrades an upgrade
            // reconciles never do.
            rewrite_pins: matches!(
                self.mode,
                PlanMode::Fix {
                    downgrade_pinned: true,
                    ..
                }
            ),
            edge_policy: self.ctx.pctx.edge_policy,
            baseline_violations: plan_baseline_violations(&state.baseline_violations),
            target_cutoffs: changes
                .iter()
                .filter_map(|change| {
                    let cutoff = self.cutoff_by_change.get(&ChangeKey::of(change))?;
                    Some(cooldown_core::TargetCutoff {
                        package: change.package.clone(),
                        from: change.from.clone(),
                        to: change.to.clone(),
                        cutoff: *cutoff,
                    })
                })
                .collect(),
            pin_policy: Some(std::sync::Arc::clone(&self.pin_policy)),
            excluded_members: self.excluded_members.clone(),
            single_copy: cooldown_core::SingleCopyPolicy {
                names: self.ctx.pctx.single_copy.iter().cloned().collect(),
                every_name: self.ctx.opts.fail_on_new_duplicate,
            },
            allow_direct_splits: matches!(self.mode, PlanMode::Fix { .. }),
            initial_lock_snapshot: self
                .initial_duplicate_snapshot
                .as_ref()
                .map(std::sync::Arc::clone),
            fast: search == TargetSearch::Fast,
        }
    }

    /// `whole` asks every planned change to land, as a room batch does; then a partial landing
    /// counts as none and adds no skip rows.
    fn classify_batch_report(
        &self,
        report: ApplyReport,
        changes: &[Change],
        whole: bool,
        outcome: &mut BatchOutcome,
    ) -> VerifiedBatchReport {
        let applied: HashSet<ChangeKey> = report.applied.iter().map(ChangeKey::of).collect();
        let planned_applied = if whole {
            changes
                .iter()
                .all(|change| applied.contains(&ChangeKey::of(change)))
        } else {
            planned_changes_landed(changes, &applied)
        };
        // Net version changes the resolve forced beyond the plan's own claimed rows (a transitive
        // pushed backward for consistency, matured down by a downgrade, or a held candidate's real
        // float off its baseline). These are part of the committed lock and must be surfaced, never
        // silent — the whole point of the full-lock-diff report. They are recorded as applied rows
        // once the batch commits below.
        let collateral = collateral_rows(&report.applied, changes);
        if planned_applied || !whole {
            outcome.items.extend(report.skipped.into_iter().map(|skip| {
                let (change, info) = Self::skip_info(skip);
                self.change_skip_item(&change, Some(info))
            }));
        }
        VerifiedBatchReport {
            applied,
            collateral,
            edge_rebinds: report.edge_rebinds,
            warnings: report.warnings,
            followed_manifests: report.followed_manifests,
            planned_applied,
        }
    }

    #[tracing::instrument(skip_all, fields(project = %self.ctx.pctx.rel_path, tool = %self.ctx.pctx.tool))]
    async fn verify_batch_graph(
        &mut self,
        outcome: &mut BatchOutcome,
        changes: &[Change],
        report: &VerifiedBatchReport,
        baseline: &TrialState,
        snapshot: &ProjectMutationState,
    ) -> Option<CommittedBatch> {
        let applied = &report.applied;
        self.ctx
            .progress
            .phase("checking resolved graph cooldown after apply");
        let JudgedGraph {
            gate:
                GraphGate {
                    violations: after,
                    waived,
                    ceiling_crossings,
                    major_steps,
                    locked: _,
                    pins: _,
                },
            native:
                NativeAssessment {
                    grants: _,
                    edit: native_edit,
                },
        } = match self.judge_graph(snapshot).await {
            Ok(judged) => judged,
            Err(error) => {
                self.add_change_errors(
                    outcome,
                    &error,
                    changes
                        .iter()
                        .filter(|change| applied.contains(&ChangeKey::of(change))),
                );
                return None;
            }
        };
        let admitted = admitted_crossings(changes, &report.applied, &baseline.allowed_crossings);
        // `fix` has no isolating trial around its batches, so a batch that lifts a package above
        // its configured `max-major` rolls back here; an `upgrade` batch is kept for its trial,
        // whose residual check holds the candidate responsible after reconciliation.
        if matches!(self.mode, PlanMode::Fix { .. }) {
            let allowed: HashSet<BaselineViolation> = baseline
                .allowed_crossings
                .union(&admitted)
                .cloned()
                .collect();
            let crossed = unauthorized_crossings(&ceiling_crossings, &allowed);
            if let Some(offender) = crossed
                .iter()
                .map(|crossing| package_label(&crossing.package))
                .min()
            {
                self.hold_applied_changes(
                    outcome,
                    changes,
                    applied,
                    SkipReason::MaxMajorHeld,
                    &offender,
                );
                return None;
            }
        }
        match self.gate_batch_violations(
            outcome,
            &after,
            &waived,
            changes,
            applied,
            &baseline.baseline_violations,
        ) {
            BatchGateVerdict::RollBack => None,
            BatchGateVerdict::Keep {
                reconcile_needed,
                allowed,
            } => Some(CommittedBatch {
                violations_after: after.into_keys().collect(),
                waived_after: waived,
                crossings_after: ceiling_crossings,
                major_steps_after: major_steps,
                admitted_crossings: admitted,
                reconcile_needed,
                allowed,
                native_edit,
                verified: None,
            }),
        }
    }

    /// The changes the batch `settlement` describes applied that raised a manifest-only floor:
    /// its applied changes of manifest-only packages, when it left the lock as `expected` holds
    /// it just as it found it, so each landed in the manifest alone.
    ///
    /// A manifest-only package can enter the lock later in the run, and a batch that then moves
    /// it changes the lock, whose own report is the only one that may claim that move.
    fn floor_changes<'batch>(
        &self,
        settlement: &BatchSettlement<'batch>,
        expected: &ProjectMutationState,
    ) -> Vec<&'batch Change> {
        let (LockReporting::Paired { lock } | LockReporting::Unpaired { lock }) =
            self.ctx.writer.lock_reporting()
        else {
            return Vec::new();
        };
        let floors: Vec<&Change> = settlement
            .changes
            .iter()
            .filter(|change| {
                settlement.report.applied.contains(&ChangeKey::of(change))
                    && self.manifest_only.contains(&change.package)
            })
            .collect();
        if floors.is_empty() || !kept_lock(lock, settlement.journal.files(), expected.files()) {
            return Vec::new();
        }
        floors
    }

    /// The rows of the planned changes the batch `settlement` describes verified, which it left
    /// as `expected` holds them: those of the manifest-only floors it raised
    /// ([`floor_changes`](Self::floor_changes)), and for a writer that cannot pair its lock, the
    /// others, with the locks the batch found and left (see [`VerifiedBatch`]).
    ///
    /// `None` for a writer that writes no lock, and for one that pairs its lock when the batch
    /// raised no floor.
    fn verify_batch(
        &self,
        settlement: &BatchSettlement<'_>,
        expected: &ProjectMutationState,
    ) -> Option<BatchEvidence> {
        let floors = self.floor_changes(settlement, expected);
        let rows = match self.ctx.writer.lock_reporting() {
            LockReporting::Unpaired { lock } => {
                let floor_keys: HashSet<ChangeKey> =
                    floors.iter().map(|change| ChangeKey::of(change)).collect();
                let rows = settlement
                    .changes
                    .iter()
                    .filter(|change| {
                        let key = ChangeKey::of(change);
                        settlement.report.applied.contains(&key) && !floor_keys.contains(&key)
                    })
                    .map(|change| self.change_applied_item(change))
                    .collect();
                let found = settlement.journal.files();
                Some(VerifiedBatch::new(lock, found, expected.files(), rows))
            }
            LockReporting::Paired { .. } if floors.is_empty() => return None,
            LockReporting::Paired { .. } => None,
            LockReporting::NoLock => return None,
        };
        Some(BatchEvidence {
            rows,
            floors: floors
                .into_iter()
                .map(|change| self.change_applied_item(change))
                .collect(),
            abandoned_fixes: Vec::new(),
            rooms: Vec::new(),
        })
    }

    fn commit_batch_report(
        &mut self,
        outcome: &mut BatchOutcome,
        changes: &[Change],
        report: VerifiedBatchReport,
        mut committed: CommittedBatch,
        provenance: BatchProvenance,
    ) {
        let BatchProvenance {
            mut notes,
            made_room_for,
        } = provenance;
        let mut rooms = Vec::new();
        let VerifiedBatchReport {
            applied,
            collateral,
            edge_rebinds,
            warnings,
            followed_manifests,
            planned_applied: _,
        } = report;
        outcome.lock_refreshed = self.ctx.writer.successful_apply_proves_lock_current();
        let mut abandoned_fixes = Vec::new();
        outcome.warnings.extend(
            warnings
                .into_iter()
                .chain(
                    followed_manifests
                        .iter()
                        .map(|rel| followed_manifest_warning(rel, self.ctx.opts.dry_run)),
                )
                .map(|warning| {
                    warning
                        .with_tool(self.ctx.tool_name())
                        .with_project(self.project_label.clone())
                }),
        );
        for change in changes {
            let key = ChangeKey::of(change);
            if applied.contains(&key) {
                // This is the first point that knows the change verifiably landed, so it is
                // where a parked advisory-rollback note becomes a fix the change abandoned. A
                // planned move can abandon a fix with no parked note to say so — an upgrade
                // landing where an OSV range reintroduces the vulnerability — so the gate's pin
                // evidence is consulted for exactly the changes the notes do not already cover.
                let step = notes.remove(&key).or_else(|| self.fix_loss_step(change));
                abandoned_fixes.extend(step.map(|step| abandoned_fix(change, step)));
                let mut item = self.change_applied_item(change);
                if let Some(held) = &made_room_for {
                    // A room lands whole, so each requirer it moved made room for the held
                    // package, and each of its moves is one the lock report may pair.
                    item.made_room_for =
                        Some(held.clone()).filter(|held| *held != change.package.name);
                    rooms.push(item.clone());
                }
                outcome.items.push(item);
            }
        }
        for change in &collateral {
            tracing::debug!(
                package = %change.package.name,
                from = %change.from,
                to = %change.to,
                "collateral applied row committed"
            );
            // A collateral row has no planned provenance, so the gate's pin evidence supplies
            // it: a collateral exact fix admitted by the security window must not read as a
            // routine move, and a collateral move off a fix must not commit in silence.
            let mut item = self.change_applied_item(change);
            if let Some(relevance) = self
                .pin_security
                .get(&pin_security_key(&change.package, &change.to))
            {
                item.security = Some(crate::app::workspace::security_info(relevance, &change.to));
            }
            abandoned_fixes.extend(
                self.fix_loss_step(change)
                    .map(|step| abandoned_fix(change, step)),
            );
            outcome.items.push(item);
        }
        outcome.edge_rebinds.extend(edge_rebinds);
        if !rooms.is_empty() {
            committed
                .verified
                .get_or_insert_default()
                .rooms
                .extend(rooms);
        }
        if !abandoned_fixes.is_empty() {
            committed
                .verified
                .get_or_insert_default()
                .abandoned_fixes
                .extend(abandoned_fixes);
        }
        outcome.mark_committed(committed);
    }

    /// The step of a committed version change that abandons an advisory's exact fix: the
    /// departed version was a listed fix, the landed one is not — and the change would
    /// otherwise read as routine, because the landing version passes the residual gate on
    /// ordinary age. Runs for planned and collateral rows alike; a landing version that is
    /// itself a listed fix for the same advisory (a patched older series) never warns.
    ///
    /// Whether the fix is still locked is not the step's to say: the batch records it as an
    /// [`AbandonedFix`], and the run's end asks the lock it leaves.
    ///
    /// Decidable from the gate's pin evidence alone, with direction setting the burden of
    /// proof. A *downgrade* off a fix boundary warns on exact fix membership by itself —
    /// whether the landing version is affected would need the full release list, so the
    /// message claims exactly what is provable: the listed fix was left. A *forward* move past
    /// a fix boundary ordinarily lands on a still-fixed version, so it warns only on positive
    /// evidence that the landing version is affected *again* — OSV ranges may reintroduce a
    /// vulnerability (fixed at 1.0.2, affected anew from 3.0.0), and the gate's
    /// [`pin_affected`](Self::pin_affected) capture proves exactly that.
    fn fix_loss_step(&self, change: &Change) -> Option<String> {
        // A writer without a lock leaves no last image to ask, so the graph the batch left
        // decides: the fix stays while another requirement still binds it.
        if self.lock.is_none()
            && self
                .last_gate_graph
                .iter()
                .any(|dep| dep.package == change.package && dep.current == change.from)
        {
            return None;
        }
        let from = self
            .pin_security
            .get(&pin_security_key(&change.package, &change.from))?;
        let landed_fixes = self
            .pin_security
            .get(&pin_security_key(&change.package, &change.to))
            .map(|relevance| relevance.fixes.as_slice())
            .unwrap_or_default();
        let abandoned: Vec<&cooldown_core::AdvisoryId> = from
            .fixes
            .iter()
            .filter(|id| !landed_fixes.contains(id))
            .collect();
        if abandoned.is_empty() {
            return None;
        }
        let dry_run = self.ctx.opts.dry_run;
        let step = if change.downgrade {
            format!(
                "the resolve {} {} back from {} — the fix for {} — to {}",
                if dry_run { "would roll" } else { "rolled" },
                change.package.name,
                change.from,
                advisory_id_list(&abandoned),
                change.to
            )
        } else {
            let landed_affected = self
                .pin_affected
                .get(&pin_security_key(&change.package, &change.to))
                .map(Vec::as_slice)
                .unwrap_or_default();
            let reentered: Vec<&cooldown_core::AdvisoryId> = abandoned
                .into_iter()
                .filter(|id| landed_affected.contains(id))
                .collect();
            if reentered.is_empty() {
                return None; // moving past a fix normally lands on a still-fixed version
            }
            format!(
                "the resolve {} {} from {} — the fix for {} — to {}, a version listed as affected again",
                if dry_run { "would move" } else { "moved" },
                change.package.name,
                change.from,
                advisory_id_list(&reentered),
                change.to
            )
        };
        Some(step)
    }

    /// Completes the forward half of the fix-loss evidence for this batch's committed moves.
    ///
    /// [`pin_affected`](Self::pin_affected) so far holds what the gate's single-release
    /// classification could see — enumerated affected versions — while OSV advisories routinely
    /// express a reintroduction as ranges alone (`fixed 1.0.2`, `introduced 3.0.0`), whose
    /// boundaries that one-element release list cannot order. For exactly the committed changes
    /// that abandon an exact fix going *forward*, re-classify the landing package's advisories
    /// against its full candidate release list — cache-served when the planner already probed
    /// the package — so an orderable reintroduction range convicts the landing version too.
    /// A fetch or classification failure leaves the evidence absent and the move unwarned:
    /// [`fix_loss_step`](Self::fix_loss_step) claims only what is provable.
    async fn capture_reintroduction_evidence(
        &mut self,
        changes: &[Change],
        report: &VerifiedBatchReport,
    ) {
        let Some(advisories) = self.advisories.clone() else {
            return;
        };
        let targets: Vec<Dependency> = changes
            .iter()
            .filter(|change| report.applied.contains(&ChangeKey::of(change)))
            .chain(report.collateral.iter())
            .filter(|change| !change.downgrade && self.abandons_a_fix(change))
            .filter_map(|change| {
                self.last_gate_graph
                    .iter()
                    .find(|dep| dep.package == change.package && dep.current == change.to)
                    .cloned()
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        let fctx = Workspace::fetch_context(self.ctx.pctx, self.ctx.opts);
        let fetched = self
            .ws
            .fetch_candidate_releases(
                self.ctx.reader,
                targets,
                &fctx,
                self.ctx.opts.candidate_scope(),
                self.ctx.progress,
                self.ctx.opts.fanout(),
            )
            .await;
        for FetchedRelease {
            dependency: dep,
            result,
        } in fetched
        {
            let Ok(releases) = result else { continue };
            let Some(classified) = advisories.classify(self.ctx.reader, &dep, &releases) else {
                continue;
            };
            let ctx = classified.context();
            let order = releases
                .iter()
                .find(|release| release.version == dep.current)
                .map(|release| release.order.clone());
            let affected: Vec<cooldown_core::AdvisoryId> = ctx
                .advisories
                .iter()
                .filter(|advisory| {
                    !advisory.withdrawn && advisory.affects(&dep.current, order.as_ref())
                })
                .map(|advisory| advisory.id.clone())
                .collect();
            if affected.is_empty() {
                continue;
            }
            // Merged, not replaced: the gate's enumeration evidence for the same pin stays.
            let slot = self
                .pin_affected
                .entry(pin_security_key(&dep.package, &dep.current))
                .or_default();
            for id in affected {
                if !slot.contains(&id) {
                    slot.push(id);
                }
            }
        }
    }

    /// Whether a committed change departs an exact fix version its landing version is not a
    /// fix for — the precondition of every fix-loss warning, and the trigger for fetching
    /// destination-affectedness evidence.
    fn abandons_a_fix(&self, change: &Change) -> bool {
        let Some(from) = self
            .pin_security
            .get(&pin_security_key(&change.package, &change.from))
        else {
            return false;
        };
        let landed_fixes = self
            .pin_security
            .get(&pin_security_key(&change.package, &change.to))
            .map(|relevance| relevance.fixes.as_slice())
            .unwrap_or_default();
        from.fixes.iter().any(|id| !landed_fixes.contains(id))
    }

    #[tracing::instrument(skip_all, fields(project = %self.ctx.pctx.rel_path, tool = %self.ctx.pctx.tool))]
    async fn verify_apply_report(
        &self,
        report: ApplyReport,
        planned: &[Change],
    ) -> cooldown_core::Result<ApplyReport> {
        validate_edge_rebinds(&report.edge_rebinds)?;
        if report.applied.is_empty() {
            return Ok(report);
        }
        let mut deps = self
            .ctx
            .reader
            .dependencies(&self.ctx.pctx.project, DepScope::Graph)
            .await?;
        // A build-backend requirement ([build-system].requires) is adopted by raising its floor in the
        // manifest, never by a lock move, so the lock-driven graph never shows the new version. Re-read
        // it from the now-rewritten manifest — its `current` is the raised floor — so a build-backend
        // bump verifies as reached instead of being mistaken for a resolver conflict. Only `upgrade`
        // plans build changes, and the read is best-effort: an unreadable build-system table must not
        // roll back an otherwise-valid batch (`dependencies` tolerates the same parse failure), so the
        // call is gated to upgrade mode and its error swallowed.
        if matches!(self.mode, PlanMode::Upgrade { .. })
            && let Ok(constraints) = self
                .ctx
                .reader
                .manifest_constraints(&self.ctx.pctx.project)
                .await
        {
            deps.extend(constraints);
        }
        let mut report = verify_applied_targets(report, planned, &deps);
        // Adapter collateral rows (a transitive the joint resolve floated, or a declared crate it
        // moved) carry no member attribution — the adapter diffs lockfiles, not the graph. The
        // post-apply graph read above knows which members reach every landed slot, so fill the
        // gap here; without it a collateral applied row renders an empty "Used by" while its
        // reconcile siblings say "via …".
        let members_by_slot: HashMap<(&str, &str), &Vec<cooldown_core::MemberRef>> = deps
            .iter()
            .filter(|dep| !dep.members.is_empty())
            .map(|dep| {
                (
                    (dep.package.name.as_str(), dep.current.as_str()),
                    &dep.members,
                )
            })
            .collect();
        // A planned direct row keeps the attribution it was planned with.
        for change in &mut report.applied {
            if change.members.is_empty()
                && (!change.direct || !planned.contains(change))
                && let Some(members) =
                    members_by_slot.get(&(change.package.name.as_str(), change.to.as_str()))
            {
                change.members = (*members).clone();
            }
        }
        Ok(report)
    }

    /// Use the same explanation for a project constraint and a hold from a resolver trial.
    fn skip_info(skipped: Skipped) -> (Change, SkippedInfo) {
        // Self-blame (a ceiling whose capping package the adapter could not name, or a
        // rejection with nothing to blame) must be dropped on the package identity, before
        // labeling: a registry suffix on the label ("… from proxy.golang.org") would defeat
        // [`conflict_skip_message`]'s name-based self check and render "held: conflicts with
        // <itself>".
        let offending = skipped
            .offending
            .filter(|package| *package != skipped.change.package)
            .map(|package| package_label(&package));
        let change = skipped.change;
        // An adapter-supplied detail (e.g. the dependent's verbatim peer range) beats the
        // generic per-reason message — it carries facts only the adapter knows.
        let message = skipped.detail.unwrap_or_else(|| {
            conflict_skip_message(skipped.reason, offending.as_deref(), &change.package.name)
        });
        (
            change,
            SkippedInfo {
                reason: skipped.reason,
                message,
                offending,
            },
        )
    }

    /// The cooldown gate over a committed batch, whose joint resolve may drag a fresh version into
    /// the graph.
    ///
    /// The violations the transitive mode waives stay, and `Allow` warns of them.
    /// Any other makes `fix` reject the batch, unless a later round can downgrade it.
    /// `upgrade` keeps the batch for now: its trial rejects what is still too young at the end, in the
    /// default mode after an attempt to downgrade it.
    /// `outcome` receives only skip rows; the warnings of a batch it keeps and the state consequences
    /// travel in the returned [`BatchGateVerdict`].
    fn gate_batch_violations(
        &self,
        outcome: &mut BatchOutcome,
        after: &HashMap<BaselineViolation, bool>,
        waived: &HashSet<BaselineViolation>,
        changes: &[Change],
        applied: &HashSet<ChangeKey>,
        baseline_violations: &HashSet<BaselineViolation>,
    ) -> BatchGateVerdict {
        let mut reconcile_needed = false;
        let mut allowed = Vec::new();
        for (violation, reducible) in after {
            if baseline_violations.contains(violation) {
                continue;
            }
            if waived.contains(violation) {
                if self.transitive_mode() == TransitiveGate::Allow {
                    allowed.push(FixWarning {
                        release: LockedRelease {
                            package: violation.package.clone(),
                            version: violation.version.clone(),
                        },
                        message: format!(
                            "{} is younger than its cooldown; left in place by --transitive allow",
                            violation_identity(violation)
                        ),
                    });
                }
            } else if !reducible && matches!(self.mode, PlanMode::Fix { .. }) {
                self.hold_applied_changes(
                    outcome,
                    changes,
                    applied,
                    SkipReason::TransitiveInCooldown,
                    &package_label(&violation.package),
                );
                return BatchGateVerdict::RollBack;
            } else {
                reconcile_needed = true;
            }
        }
        BatchGateVerdict::Keep {
            reconcile_needed,
            allowed,
        }
    }

    /// Reports every applied change of a batch the gate rolls back as held by `offender`.
    fn hold_applied_changes(
        &self,
        outcome: &mut BatchOutcome,
        changes: &[Change],
        applied: &HashSet<ChangeKey>,
        reason: SkipReason,
        offender: &str,
    ) {
        for change in changes {
            if applied.contains(&ChangeKey::of(change)) {
                outcome.items.push(self.change_skip_item(
                    change,
                    Some(SkippedInfo {
                        reason,
                        message: conflict_skip_message(
                            reason,
                            Some(offender),
                            &change.package.name,
                        ),
                        offending: Some(offender.to_string()),
                    }),
                ));
            }
        }
    }

    fn transitive_mode(&self) -> TransitiveGate {
        self.mode.transitive_mode()
    }

    #[tracing::instrument(skip_all, fields(project = %self.ctx.pctx.rel_path, tool = %self.ctx.pctx.tool))]
    async fn read_reconcile_deps(&self) -> cooldown_core::Result<Vec<Dependency>> {
        // A scoped upgrade can float transitives that do not match `--package`; reconcile is the
        // safety pass over the post-apply graph, so it must see the raw graph like `graph_violations`.
        // Excluded members still leave the rows: a reconcile change built from them would hand the
        // adapter an excluded importer as a pin target, which it must never move.
        let mut deps = self
            .ctx
            .reader
            .dependencies(&self.ctx.pctx.project, DepScope::Graph)
            .await?;
        crate::app::workspace::prune_excluded_members(&mut deps, &self.excluded_members);
        if !self.excluded_members.is_empty() {
            self.ctx
                .reader
                .rescope_members(&self.ctx.pctx.project, &mut deps, &self.excluded_members)
                .await?;
        }
        deps.sort_by(|a, b| {
            a.package
                .name
                .cmp(&b.package.name)
                .then_with(|| a.current.to_string().cmp(&b.current.to_string()))
        });
        Ok(deps)
    }

    /// Records a pending interruption as the batch's error, so the trial rolls back instead of
    /// being accepted; `true` when one was pending.
    ///
    /// Steps that do not spawn a process (a manifest-only rewrite, the registry checks of the graph
    /// gate) never see the interruption, so it is honoured here, while the trial can still roll
    /// back.
    fn record_interruption(&self, outcome: &mut BatchOutcome) -> bool {
        match cooldown_core::interrupt::ensure_not_requested("accepting the batch") {
            Ok(()) => false,
            Err(error) => {
                outcome.errors.push(self.project_diag(&error, None));
                true
            }
        }
    }

    fn restore_journal_into_outcome(
        &self,
        journal: &cooldown_core::ProjectMutationJournal,
        expected: &cooldown_core::ProjectMutationState,
        outcome: &mut BatchOutcome,
    ) {
        match journal.restore_if_unchanged(expected) {
            Ok(()) => outcome.mark_restored(),
            Err(error) => {
                outcome.errors.push(self.project_diag(&error, None));
                outcome.mark_restore_conflict();
            }
        }
    }

    #[tracing::instrument(skip_all, fields(project = %self.ctx.pctx.rel_path, tool = %self.ctx.pctx.tool))]
    async fn finalize(&mut self) -> MutationFlow {
        let mut terminal = false;
        self.ctx.progress.phase("verifying final lock state");
        match self
            .ctx
            .reader
            .verify_lock_current(&self.ctx.pctx.project)
            .await
        {
            Ok(report) => match report.status {
                LockStatus::Current => {
                    self.record_lock_status(LockStatus::Current);
                }
                LockStatus::Stale => {
                    self.record_lock_status(LockStatus::Stale);
                    // Lock-verify and build details below are tool output (stderr can quote
                    // credentialed registry URLs), so each is redacted before it becomes a
                    // diagnostic, matching `diag_from_error`.
                    let diag = Diagnostic::new(
                        DiagnosticKind::StaleLock,
                        cooldown_core::redact::url_secrets(&report.detail),
                    )
                    .with_tool(self.ctx.tool_name())
                    .with_project(self.project_label())
                    .with_path(self.ctx.pctx.manifest_report_path());
                    if self.ctx.opts.allow_stale_lock {
                        self.acc.warnings.push(diag);
                    } else {
                        self.acc.errors.push(diag);
                        terminal = true;
                    }
                }
                LockStatus::Unknown => {
                    if self.lock_refreshed_by_apply {
                        self.record_lock_status(LockStatus::Current);
                    } else {
                        self.record_lock_status(LockStatus::Unknown);
                        self.acc.warnings.push(
                            Diagnostic::new(
                                DiagnosticKind::LockUnknown,
                                cooldown_core::redact::url_secrets(&report.detail),
                            )
                            .with_tool(self.ctx.tool_name())
                            .with_project(self.project_label())
                            .with_path(self.ctx.pctx.manifest_report_path()),
                        );
                    }
                }
            },
            Err(error) => {
                // An adapter may report a stale or absent lock as an error (cargo does), but any
                // other failure leaves the lock's currency unproven rather than known stale.
                let status = if matches!(
                    error.diagnostic_kind(),
                    DiagnosticKind::StaleLock | DiagnosticKind::NotFound
                ) {
                    LockStatus::Stale
                } else {
                    LockStatus::Unknown
                };
                self.record_lock_status(status);
                self.record_project_error(&error, None);
                terminal = true;
            }
        }

        if terminal {
            return ControlFlow::Break(MutationTerminated);
        }

        if self.ctx.opts.build && !self.ctx.defer_build {
            self.acc.build_requested = true;
            self.observe_lock_before_build();
            self.ctx.progress.phase("building updated project");
            match self
                .ws
                .build_project(
                    self.ctx.writer,
                    &self.ctx.pctx.project,
                    self.ctx.source_root,
                )
                .await
            {
                Ok(report) => {
                    self.acc.build_ok = Some(self.acc.build_ok.unwrap_or(true) && report.ok);
                    if !report.ok {
                        self.acc.errors.push(
                            Diagnostic::new(
                                DiagnosticKind::ToolFailed,
                                cooldown_core::redact::url_secrets(&report.detail),
                            )
                            .with_tool(self.ctx.tool_name())
                            .with_project(self.project_label()),
                        );
                    }
                }
                Err(error) => {
                    self.acc.build_ok = Some(false);
                    self.record_project_error(&error, None);
                }
            }
        }
        ControlFlow::Continue(())
    }

    fn record_lock_status(&mut self, status: LockStatus) {
        self.acc
            .lock_statuses
            .insert(lock_key(self.ctx.pctx), status);
    }

    /// The residual gate's pass over the locked graph, with the writer's native assessment of the
    /// same graph, read from `snapshot`, the state the batch's journal expects.
    async fn judge_graph(
        &mut self,
        snapshot: &ProjectMutationState,
    ) -> cooldown_core::Result<JudgedGraph> {
        let gate = self.graph_violations().await?;
        let native = self.assess_native_admissions(&gate.pins, snapshot).await?;
        Ok(JudgedGraph { gate, native })
    }

    /// What the writer's native exemption list needs for the graph whose `pins` the gate just
    /// judged, or nothing for a writer without one.
    async fn assess_native_admissions(
        &self,
        pins: &[JudgedPin],
        snapshot: &ProjectMutationState,
    ) -> cooldown_core::Result<NativeAssessment> {
        let project = &self.ctx.pctx.project;
        if !self.ctx.writer.accepts_native_admissions(project) {
            return Ok(NativeAssessment::default());
        }
        let unknown = HashSet::new();
        self.ctx
            .writer
            .assess_native_admissions(NativeAdmissionQuery {
                project,
                pins,
                refused_at_start: self.starting_verdict.refused().unwrap_or(&unknown),
                evaluated_at: self.ws.now(),
                snapshot,
            })
            .await
    }

    /// The graph's too-fresh, non-baselined violations, each mapped to whether a conservative `fix`
    /// gate can prove it is reducible: the graph floor sits below the locked version, so a downgrade
    /// can try to roll it back without violating known lower bounds, and `--package` covers it, so a
    /// later round plans that downgrade. `upgrade` uses this same set for the final residual check, but
    /// it no longer relies on the boolean prediction before attempting reconciliation.
    ///
    /// The same pass collects every locked version outside its configured `max-major`.
    async fn graph_violations(&mut self) -> cooldown_core::Result<GraphGate> {
        // Intentionally the raw, unscoped graph (not `dependencies_in_scope`): a graph-level cooldown
        // violation counts no matter which member pulls the offending version, so `exclude`/`-p`
        // must not narrow it. Only pin ages are read here — never `members` — so nothing leaks.
        let mut deps = self
            .ctx
            .reader
            .dependencies(&self.ctx.pctx.project, DepScope::Graph)
            .await?;
        // A re-locked graph's fresh identities need adapter confirmation like the initial
        // fetch's, before the top-up queries or counts them (the adapter memoizes per project,
        // so repeated gate passes ask the manager binary once). No snapshot means no feed this
        // run — nothing downstream consumes identities.
        if self.advisories.is_some() {
            self.ctx
                .reader
                .confirm_advisory_identities(&self.ctx.pctx.project, &mut deps)
                .await;
        }
        // The gate is the first pass to see a re-locked graph, and the reconcile planner that
        // follows reads the same snapshot, so covering the new pins here covers both.
        self.top_up_advisories(&deps).await;
        let graph_releases = deps
            .iter()
            .map(|dep| LockedRelease {
                package: declaration_id(dep),
                version: dep.current.clone(),
            })
            .collect();
        let rctx = Workspace::resolve_ctx(self.ctx.pctx, self.ctx.opts);
        let fctx = Workspace::fetch_context(self.ctx.pctx, self.ctx.opts);
        let fetched = self
            .ws
            .fetch_locked_releases(
                self.ctx.reader,
                deps,
                &fctx,
                self.ctx.progress,
                self.ctx.opts.fanout(),
            )
            .await;

        let mut gate = GraphGate::default();
        let mut graph = Vec::new();
        let collect_pins = self
            .ctx
            .writer
            .accepts_native_admissions(&self.ctx.pctx.project);
        for FetchedRelease {
            dependency: dep,
            result,
        } in fetched
        {
            let locked = result?;
            let judged = self.judge_locked(&dep, &locked, &graph_releases, &rctx, &mut gate);
            if collect_pins {
                if let Some(published_at) = judged.published_at {
                    self.published_times.insert(
                        LockedVersion {
                            name: dep.package.name.clone(),
                            version: dep.current.clone(),
                        },
                        published_at,
                    );
                }
                gate.pins.push(judged);
            }
            gate.locked
                .entry(declaration_id(&dep))
                .or_default()
                .push(LockedPin {
                    version: locked.version,
                    major: locked.major,
                    direct: dep.direct,
                });
            graph.push(dep);
        }
        self.last_gate_graph = Arc::new(graph);
        Ok(gate)
    }

    /// Judges the `locked` release of `dep` by itself and by the step that brought it there, and
    /// adds what the policy holds against it to `gate`.
    ///
    /// `graph` holds every version locked now.
    fn judge_locked(
        &mut self,
        dep: &Dependency,
        locked: &Release,
        graph: &HashSet<LockedRelease>,
        rctx: &ResolveContext<'_>,
        gate: &mut GraphGate,
    ) -> JudgedPin {
        // Advised with the same feed data the planner used: under the shorten mode a freshly
        // adopted security fix is itself a young pin, and an unadvised gate here would count it as
        // a new violation and roll back the very change the planner just made.
        // A handle of its own, so recording a pin's evidence can borrow the executor mutably.
        let advisories = self.advisories.clone();
        let advised = advisories.as_ref().and_then(|project| {
            project.classify(self.ctx.reader, dep, std::slice::from_ref(locked))
        });
        let advisory_ctx = advised.as_ref().map(ClassifiedAdvisories::context);
        let layers = &self.ctx.pctx.policy.layers;
        let pin = check_pin_advised(
            dep,
            locked,
            advisory_ctx.as_ref(),
            layers,
            rctx,
            self.ws.now(),
        );
        let release = || BaselineViolation {
            package: dep.package.clone(),
            version: dep.current.clone(),
        };
        // The ceiling is policy, not age: no exemption, baseline entry, or transitive mode
        // relaxes it.
        if exceeds_max_major(dep, locked, layers, rctx) {
            gate.ceiling_crossings.insert(release());
        }
        let step = self.judge_step(dep, locked, graph, advisory_ctx.as_ref(), rctx);
        if step.crosses_major {
            gate.major_steps.insert(release());
        }
        let too_young = step
            .young
            .as_ref()
            .or((pin.status == Status::CurrentInCooldown).then_some(&pin));
        let acknowledged = too_young.is_some() && self.is_acknowledged(dep, self.project_label());
        self.record_advisory_evidence(dep, locked, &pin, advisory_ctx.as_ref());
        if let Some(verdict) = too_young
            && !acknowledged
        {
            let in_scope = Workspace::package_in_scope(self.ctx.opts, &dep.package.name);
            insert_graph_violation(&mut gate.violations, dep, in_scope);
            if !dep.direct && self.transitive_mode() != TransitiveGate::Enforce {
                gate.waived.insert(release());
            }
            self.record_violation_age(dep, verdict);
        }
        JudgedPin {
            name: dep.package.name.clone(),
            version: dep.current.clone(),
            published_at: pin.published_at,
            admitted: admits_exactly(&pin, locked, acknowledged),
        }
    }

    /// Judges the step the upgrade made `dep` take to the `locked` release, whoever chose that
    /// version, as the planner judges a candidate.
    ///
    /// A declared package needs `--major` to leave the majors it was declared on when the upgrade
    /// began, in either direction.
    /// An undeclared one follows the packages that require it, as a plan expects of it too.
    ///
    /// The kind of the step picks its window.
    /// It starts at the highest version up to `locked` that the upgrade began with.
    /// While `graph` still holds that version, `locked` is another copy beside it rather than a
    /// step, and the window of the bare pin is all that judges it, as for a package that is new or
    /// moved down.
    fn judge_step(
        &self,
        dep: &Dependency,
        locked: &Release,
        graph: &HashSet<LockedRelease>,
        advisory: Option<&cooldown_core::AdvisoryContext<'_>>,
        rctx: &ResolveContext<'_>,
    ) -> StepVerdict {
        let declaration = declaration_id(dep);
        let Some(starting) = self.starting_pins.get(&declaration) else {
            return StepVerdict::default();
        };
        let reader = self.ctx.reader;
        let kind_from = |from: &LockedPin| {
            reader.classify_update_kind(
                &dep.package,
                from.version.as_str(),
                locked.version.as_str(),
            )
        };
        let compare = |left: &Version, right: &Version| {
            reader.compare_versions(&dep.package, left.as_str(), right.as_str())
        };
        let stays_on_major = starting.iter().any(|from| {
            from.direct && from.major == locked.major && kind_from(from) != Some(UpdateKind::Major)
        });
        let young = starting
            .iter()
            .filter(|from| compare(&from.version, &locked.version).is_some_and(Ordering::is_le))
            .max_by(|a, b| compare(&a.version, &b.version).unwrap_or(Ordering::Equal))
            .filter(|from| {
                !graph.contains(&LockedRelease {
                    package: declaration,
                    version: from.version.clone(),
                })
            })
            .and_then(kind_from)
            .map(|kind| {
                let layers = &self.ctx.pctx.policy.layers;
                check_step_advised(dep, locked, kind, advisory, layers, rctx, self.ws.now())
            })
            .filter(|verdict| verdict.status == Status::CurrentInCooldown);
        StepVerdict {
            crosses_major: dep.direct && !rctx.allow_major && !stays_on_major,
            young,
        }
    }

    /// Remembers what the advisory feed says about one locked pin, the evidence a committed
    /// change without planned provenance reports from.
    fn record_advisory_evidence(
        &mut self,
        dep: &Dependency,
        locked: &Release,
        pin: &cooldown_core::PinVerdict,
        advisory_ctx: Option<&cooldown_core::AdvisoryContext<'_>>,
    ) {
        // Remember what the feed says about this pin: a later committed change for exactly
        // this (package, version) may have no planned provenance and reports from this
        // evidence.
        if let Some(security) = &pin.security {
            self.pin_security.insert(
                pin_security_key(&dep.package, &dep.current),
                security.clone(),
            );
        }
        // The other half of the fix-loss evidence: advisories that positively affect this
        // locked version. With only the locked release fetched here, range boundaries are
        // rarely orderable, so this pass contributes the enumerated-affected matches;
        // range-only reintroductions are completed at commit time against a full release
        // list (see capture_reintroduction_evidence).
        if let Some(ctx) = advisory_ctx {
            let affected: Vec<cooldown_core::AdvisoryId> = ctx
                .advisories
                .iter()
                .filter(|advisory| {
                    !advisory.withdrawn && advisory.affects(&locked.version, Some(&locked.order))
                })
                .map(|advisory| advisory.id.clone())
                .collect();
            if !affected.is_empty() {
                self.pin_affected
                    .insert(pin_security_key(&dep.package, &dep.current), affected);
            }
        }
    }

    /// Remembers how young the violating pin `dep` is against its window (see
    /// [`violation_ages`](Self::violation_ages)).
    fn record_violation_age(&mut self, dep: &Dependency, pin: &cooldown_core::PinVerdict) {
        let Some(published_at) = pin.published_at else {
            return;
        };
        let now = self.ws.now();
        self.violation_ages.insert(
            BaselineViolation {
                package: dep.package.clone(),
                version: dep.current.clone(),
            },
            format!(
                "{}/{}",
                compact_duration(cooldown_core::duration::since(now, published_at)),
                compact_duration(cooldown_core::duration::since(now, pin.window.cutoff(now)))
            ),
        );
    }

    fn project_label(&self) -> &str {
        &self.project_label
    }

    fn project_diag(&self, error: &cooldown_core::CoreError, package: Option<&str>) -> Diagnostic {
        if self.ctx.access.is_isolated()
            && let cooldown_core::CoreError::PendingRecovery(detail) = error
        {
            let reason = detail
                .split_once("; recovery evidence at ")
                .map_or(detail.as_str(), |(reason, _)| reason);
            // The reason can carry adapter/tool text; redact like `diag_from_error`, which the
            // fallthrough below already applies to every other error.
            let reason = cooldown_core::redact::url_secrets(reason);
            let mut diagnostic = Diagnostic::new(
                DiagnosticKind::Filesystem,
                format!(
                    "isolated resolver trial was discarded without changing the source project: {reason}"
                ),
            )
            .with_tool(self.ctx.pctx.tool.as_str())
            .with_project(self.project_label());
            if let Some(package) = package {
                diagnostic = diagnostic.with_package(package);
            }
            return diagnostic;
        }
        diag_from_error(error, self.ctx.pctx.tool, self.project_label(), package)
    }

    fn restore_conflict_diag(&self, error: &cooldown_core::CoreError) -> Diagnostic {
        let mut diagnostic = self.project_diag(error, None);
        diagnostic.message = format!(
            "rollback could not restore a known project state; the final mutation state is indeterminate: {}",
            diagnostic.message
        );
        diagnostic
    }

    fn record_project_error(&mut self, error: &cooldown_core::CoreError, package: Option<&str>) {
        self.acc.errors.push(self.project_diag(error, package));
    }

    fn add_change_errors<'c>(
        &self,
        outcome: &mut BatchOutcome,
        error: &cooldown_core::CoreError,
        changes: impl IntoIterator<Item = &'c Change>,
    ) {
        // An interruption is the run's, not any change's, so it is reported once.
        if matches!(error, cooldown_core::CoreError::Interrupted(_)) {
            outcome.errors.push(self.project_diag(error, None));
            return;
        }
        for change in changes {
            let diag = self.project_diag(error, Some(&change.package.name));
            outcome.items.push(self.change_error_item(change, diag));
        }
    }

    /// One report row for `change`, carrying the security provenance the planner recorded for
    /// that exact target.
    fn change_item(
        &self,
        change: &Change,
        applied: bool,
        skipped: Option<SkippedInfo>,
    ) -> UpgradeItem {
        let mut item = plan_item(
            change,
            &self.project_label,
            self.ctx.tool_name(),
            applied,
            skipped,
        );
        item.security = self.security_by_change.get(&ChangeKey::of(change)).cloned();
        item
    }

    fn change_applied_item(&self, change: &Change) -> UpgradeItem {
        self.change_item(change, true, None)
    }

    fn add_recovery_errors(
        &self,
        outcome: &mut BatchOutcome,
        rejected: Vec<super::super::resilient_apply::RejectedChange>,
    ) {
        for rejection in rejected {
            let diag = self.project_diag(&rejection.error, Some(&rejection.change.package.name));
            outcome
                .items
                .push(self.change_error_item(&rejection.change, diag));
        }
    }

    fn change_error_item(&self, change: &Change, diag: Diagnostic) -> UpgradeItem {
        let mut item = self.change_item(change, false, None);
        item.error = Some(diag);
        item
    }

    fn change_skip_item(&self, change: &Change, skipped: Option<SkippedInfo>) -> UpgradeItem {
        self.change_item(change, false, skipped)
    }

    fn record_change_skip(&mut self, change: &Change, skipped: Option<SkippedInfo>) {
        let item = self.change_skip_item(change, skipped);
        self.acc.items.push(item);
    }
}

/// Whether a hold for `reason` is conservative-correct under `mode` rather than a failed move,
/// so it never makes a `--strict` run incomplete.
///
/// An `upgrade` that a policy or the project's own declaration holds leaves the matured older
/// version in place, and failing for it would leave a project with such a declaration unable to
/// ever pass.
/// A hold of a `fix` leaves the violation in the graph, whatever its reason.
fn conservative_hold(reason: SkipReason, mode: PlanMode) -> bool {
    matches!(mode, PlanMode::Upgrade { .. })
        && matches!(
            reason,
            SkipReason::NeedsMajor
                | SkipReason::DeclaredBoundHeld
                | SkipReason::DistTagHeld
                | SkipReason::RustVersionHeld
                | SkipReason::MultiVersionHeld
                | SkipReason::NotEligible
                | SkipReason::PinHeld
                | SkipReason::MaxMajorHeld
        )
}

/// The skip message for a direct dependency an authored exact pin holds below `target`: the pin,
/// the members declaring it, or else `place`, and what adopting the target takes.
fn pin_hold_message(dep: &Dependency, target: &Version, place: &str) -> String {
    let members: Vec<_> = dep.members.iter().map(|it| it.name.as_str()).collect();
    let declared_in = if members.is_empty() {
        place.to_string()
    } else {
        members.join(", ")
    };
    format!(
        "pinned to exactly {current} in {declared_in}; raise the pin to adopt {target}",
        current = dep.current,
    )
}

/// Whether `changes` holds `change` itself: the same target from the same version.
fn contains_upgrade(changes: &[Change], change: &Change) -> bool {
    let key = ChangeKey::of(change);
    changes.iter().any(|item| ChangeKey::of(item) == key)
}

fn same_upgrade_candidate(change: &Change, original: &Change) -> bool {
    change.package == original.package
        && change.from == original.from
        && change.direct == original.direct
        && (!change.direct || change.members == original.members)
}

fn landed_upgrade_changes(
    changes: &[Change],
    outcomes: &[BatchOutcome],
    graph: &[Dependency],
) -> Vec<Change> {
    if !outcomes.iter().any(BatchOutcome::is_committed) {
        return Vec::new();
    }
    changes
        .iter()
        .filter(|change| {
            let key = ChangeKey::of(change);
            target_reached(graph, change)
                && outcomes
                    .iter()
                    .filter(|outcome| outcome.is_committed())
                    .any(|outcome| {
                        outcome.items.iter().any(|item| {
                            item.applied && item.edge.is_none() && ChangeKey::of_item(item) == key
                        })
                    })
        })
        .cloned()
        .collect()
}

/// Whether a committed batch of `outcomes` attests that another move superseded `change`
/// ([`ApplyReport::superseded`](cooldown_core::ApplyReport::superseded)).
///
/// Such a change neither landed nor is held: selection drops it from what it keeps and scores, and
/// no fallback, retry or held row pursues it in this run, wherever a later batch leaves its crate.
fn superseded_upgrade(change: &Change, outcomes: &[BatchOutcome]) -> bool {
    let key = ChangeKey::of(change);
    outcomes
        .iter()
        .filter(|outcome| outcome.is_committed())
        .any(|outcome| {
            outcome
                .attestation
                .as_ref()
                .is_some_and(|attestation| attestation.superseded.contains(&key))
        })
}

/// The changes of a `fix` round that can leave another project's lock unresolvable: only a declared
/// requirement is rewritten, except where a generated manifest follows another change.
fn suspects(changes: &[Change]) -> Vec<&Change> {
    changes.iter().filter(|change| change.direct).collect()
}

/// The smaller batches to try, in order, for a `fix` round of `changes` that would leave another
/// project's lock unresolvable: every other change with fewer and fewer of the suspects.
///
/// The halves of the suspects, their halves and so on find a large batch without a culprit soon.
/// All suspects but one then keep downgrades together that only resolve together.
fn smaller_fix_rounds(changes: &[Change]) -> impl Iterator<Item = Vec<Change>> {
    let suspects = suspects(changes);
    let mut queue = VecDeque::from([suspects.clone()]);
    let halves = std::iter::from_fn(move || {
        let group = queue.pop_front()?;
        if group.len() > 1 {
            let (left, right) = group.split_at(group.len() / 2);
            queue.extend([left.to_vec(), right.to_vec()]);
        }
        Some(group)
    });
    let all_but_one = (0..suspects.len()).map(move |left_out| {
        let mut others = suspects.clone();
        others.remove(left_out);
        others
    });
    let mut tried = Vec::new();
    halves
        .chain(all_but_one)
        .chain([Vec::new()])
        .filter(move |group| {
            let new = !tried.contains(group);
            tried.push(group.clone());
            new
        })
        // The first group is the whole round.
        .skip(1)
        .map(|group| {
            let round = changes
                .iter()
                .filter(|change| !change.direct || group.contains(change));
            round.cloned().collect::<Vec<_>>()
        })
        .filter(|round| !round.is_empty())
}

/// The note that a generated manifest's projected requirements followed the batch's moves, so it
/// no longer matches its generator's output and the user's flow ends with a regeneration.
///
/// Like the advisory rollback note, it speaks in the run's mood: a dry run (`outdated`'s
/// included) *would* rewrite the projection, a real run *has*.
fn followed_manifest_warning(rel: &camino::Utf8Path, dry_run: bool) -> Diagnostic {
    let message = if dry_run {
        format!(
            "applying would rewrite generated manifest {rel} so its projected requirements follow the moves; regenerate it afterwards (cargo-hakari: `cargo hakari generate`) and re-lock before committing"
        )
    } else {
        format!(
            "generated manifest {rel} was rewritten so its projected requirements follow the moves this run landed; it no longer matches its generator's output, so regenerate it (cargo-hakari: `cargo hakari generate`) and re-lock before committing"
        )
    };
    Diagnostic::new(DiagnosticKind::StaleLock, message).with_path(rel.as_str())
}

fn validate_edge_rebinds(rebinds: &[cooldown_core::EdgeRebind]) -> cooldown_core::Result<()> {
    for rebind in rebinds {
        rebind.validate()?;
    }
    Ok(())
}

/// Folds a batch journal into the trial-wide rollback journal, keeping the first snapshot per
/// path.
fn preserve_rollback_entries(
    rollback: &mut ProjectMutationJournal,
    journal: &ProjectMutationJournal,
) -> cooldown_core::Result<()> {
    // By the mutation-journal contract, an earlier plan could not have changed a path it did not
    // capture.
    // Its first appearance therefore still contains the pre-trial bytes even when a reconciliation
    // plan expands the write set.
    rollback.extend_missing(journal)
}

fn verify_applied_targets(
    report: ApplyReport,
    planned: &[Change],
    deps: &[Dependency],
) -> ApplyReport {
    let planned: HashSet<ChangeKey> = planned.iter().map(ChangeKey::of).collect();
    let mut skipped_keys: HashSet<ChangeKey> = report
        .skipped
        .iter()
        .map(|skip| ChangeKey::of(&skip.change))
        .collect();
    let mut verified = ApplyReport {
        applied: Vec::new(),
        skipped: report.skipped,
        superseded: report.superseded,
        edge_rebinds: report.edge_rebinds,
        warnings: report.warnings,
        followed_manifests: report.followed_manifests,
        independent_holds: report.independent_holds,
    };

    for change in report.applied {
        let key = ChangeKey::of(&change);
        if !planned.contains(&key) {
            verified.applied.push(change);
            continue;
        }

        if target_reached(deps, &change) {
            verified.applied.push(change);
            continue;
        }

        if skipped_keys.insert(key) {
            verified.skipped.push(unreached_target_hold(&change, deps));
        }
    }
    verified
}

/// Whether the `graph` a pass left answers an upgrade, so that no part of it is still open.
///
/// The release has to be gone, and no copy that arrived in its place may be short of the target:
/// the package is there, went past it, or left the graph.
/// Each member that declares the package answers for the copies it declares, and the whole graph
/// answers for a package no member declares.
/// A copy that was in the `starting` graph already did not arrive, and has an upgrade of its own to
/// report.
/// That does not hold for a Go move onto another major, since a build has one version of the new
/// module path, which the move then uses too.
fn upgrade_answered(planned: &PlannedMove, starting: &[Dependency], graph: &[Dependency]) -> bool {
    let PlannedMove {
        change,
        release: LockedRelease { package, version },
        reaches,
        ..
    } = planned;
    let answered_for = |member: Option<&MemberRef>| {
        let is_its_copy = |dep: &&Dependency| {
            [package, &change.package].contains(&&dep.package)
                && member.is_none_or(|member| dep.direct && dep.members.contains(member))
        };
        let had = |copy: &Version| {
            let mut copies = starting.iter().filter(is_its_copy);
            copies.any(|dep| dep.current == *copy)
        };
        graph.iter().filter(is_its_copy).all(|dep| {
            let copy = &dep.current;
            let is_another = dep.package == *package && copy != version && had(copy);
            reaches.contains(copy) || is_another
        })
    };
    if change.direct && !change.members.is_empty() {
        change
            .members
            .iter()
            .all(|member| answered_for(Some(member)))
    } else {
        answered_for(None)
    }
}

fn target_reached(deps: &[Dependency], change: &Change) -> bool {
    let declared = change.direct && !change.members.is_empty();
    line_reached(
        deps,
        (&change.package, &change.from),
        (&change.package, &change.to),
        declared.then_some(change.members.as_slice()),
    )
}

/// Whether `deps` holds the `destination` line of a move from the `source` line: in each of the
/// `members` declaring a direct move, with that member's own source line gone, and anywhere for
/// any other move.
fn line_reached(
    deps: &[Dependency],
    (package, from): (&PackageId, &Version),
    (destination, to): (&PackageId, &Version),
    members: Option<&[MemberRef]>,
) -> bool {
    if let Some(members) = members {
        return members.iter().all(|member| {
            let reached = deps.iter().any(|dep| {
                dep.package == *destination
                    && dep.current == *to
                    && dep.members.iter().any(|dep_member| dep_member == member)
            });
            // The planned line must actually have moved. A member that declares the crate twice
            // (`[dependencies] toml = "1"` beside `[build-dependencies] toml = "0.5"`) reaches the
            // target through the sibling entry while the planned old-major line sits untouched;
            // counting that as applied reports an upgrade the lock never took, forever. A direct
            // node still at the from version attributed to this member is that untouched line (a
            // from node the member only *reaches* transitively is fine — its own edges moved).
            let from_line_remains = deps.iter().any(|dep| {
                dep.direct
                    && dep.package == *package
                    && dep.current == *from
                    && dep.members.iter().any(|dep_member| dep_member == member)
            });
            reached && !from_line_remains
        });
    }

    deps.iter()
        .any(|dep| dep.package == *destination && dep.current == *to)
}

/// The hold for a candidate the adapter reported applied whose target the post-apply graph does
/// not hold.
///
/// The miss alone proves only that the target did not land: the resolve may have capped it,
/// overshot it, or ignored it, and no requirer is known here. So it is a resolver conflict whose
/// detail says what the graph holds where the target was expected, never a graph ceiling.
fn unreached_target_hold(change: &Change, deps: &[Dependency]) -> Skipped {
    Skipped {
        change: change.clone(),
        reason: SkipReason::ResolverConflict,
        offending: None,
        detail: Some(unreached_target_detail(change, deps)),
    }
}

fn unreached_target_detail(change: &Change, deps: &[Dependency]) -> String {
    let name = &change.package.name;
    let to = &change.to;
    let declaring = (change.direct && !change.members.is_empty()).then_some(&change.members);
    let mut held: Vec<&str> = Vec::new();
    for dep in deps {
        let in_scope = declaring
            .is_none_or(|members| dep.members.iter().any(|member| members.contains(member)));
        if dep.package == change.package && in_scope && !held.contains(&dep.current.as_str()) {
            held.push(dep.current.as_str());
        }
    }
    // Sorted, since some adapters read the graph in no stable order.
    held.sort_unstable();
    let held = held.join(", ");
    let from = &change.from;
    match (declaring.is_some(), held.is_empty()) {
        (false, false) => format!("requested {to}, resolved {held}"),
        (false, true) => format!("requested {to}, but the resolved graph shows no {name}"),
        (true, false) => format!(
            "{name} {from} did not move to {to} in every member that declares it; there the \
             resolved graph shows {held}"
        ),
        (true, true) => format!(
            "{name} {from} did not move to {to} in every member that declares it; the resolved \
             graph shows no {name} there"
        ),
    }
}

fn planned_changes_landed(changes: &[Change], applied: &HashSet<ChangeKey>) -> bool {
    changes
        .iter()
        .any(|change| applied.contains(&ChangeKey::of(change)))
}

/// One locked pin's identity in [`pin_security`](ProjectUpgradeExecutor::pin_security):
/// `(name, version, registry)`. The registry is part of the key so same-named packages from
/// different registries — which the collateral differ deliberately keeps apart — cannot borrow
/// each other's relevance.
type PinSecurityKey = (String, String, Option<String>);

/// A verified batch about to settle: the journal that can still restore it, its planned changes,
/// and the report of the ones it applied.
#[derive(Clone, Copy)]
struct BatchSettlement<'a> {
    journal: &'a ProjectMutationJournal,
    changes: &'a [Change],
    report: &'a VerifiedBatchReport,
}

/// The hold of `change` by the native gate's `refusal` of the lock it landed, naming the refused
/// version and quoting the tool's redacted explanation.
fn native_refusal_skip(change: &Change, refusal: &NativeGateRefusal) -> SkippedInfo {
    let reason = SkipReason::TransitiveInCooldown;
    let offender = refusal
        .versions
        .iter()
        .map(|version| version.name.clone())
        .min();
    let detail = cooldown_core::redact::url_secrets(refusal.detail.trim());
    let held = conflict_skip_message(reason, offender.as_deref(), &change.package.name);
    SkippedInfo {
        reason,
        message: format!("{held}; the native gate refused the lock: {detail}"),
        offending: offender,
    }
}

/// `duration` in its largest whole unit, from days down to seconds, so an age or window under a
/// day still reads as more than zero: `10d`, `5h`, `12m`, `30s`.
fn compact_duration(duration: jiff::SignedDuration) -> String {
    const UNITS: [(&str, i64); 4] = [("d", 24 * 60 * 60), ("h", 60 * 60), ("m", 60), ("s", 1)];
    let seconds = duration.as_secs().max(0);
    UNITS
        .iter()
        .find(|(_, per_unit)| seconds >= *per_unit)
        .map_or_else(
            || "0s".to_string(),
            |(unit, per_unit)| format!("{}{unit}", seconds / per_unit),
        )
}

fn pin_security_key(package: &cooldown_core::PackageId, version: &Version) -> PinSecurityKey {
    (
        package.name.clone(),
        version.as_str().to_string(),
        package.registry.clone(),
    )
}

/// The fix `change` moved away from, as `step` tells it.
fn abandoned_fix(change: &Change, step: String) -> AbandonedFix {
    AbandonedFix {
        package: change.package.clone(),
        fixed: change.from.clone(),
        step,
    }
}

/// Advisory ids joined for a diagnostic message.
fn advisory_id_list(ids: &[&cooldown_core::AdvisoryId]) -> String {
    ids.iter()
        .map(|id| id.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The applied rows the plan did not itself claim — the collateral movement recorded as its own
/// applied rows when the batch commits.
///
/// Filtered by exact change identity ([`ChangeKey`]), not by package: a held candidate's
/// package is planned, but the row reporting its real off-target float is not, and a package-level
/// filter would silently drop that movement behind the held skip.
/// The source version is part of that identity, so another copy of a planned transitive moving to
/// the same target is a move of its own, which the planned row does not report.
fn collateral_rows(applied: &[Change], planned: &[Change]) -> Vec<Change> {
    let planned: HashSet<ChangeKey> = planned.iter().map(ChangeKey::of).collect();
    applied
        .iter()
        .filter(|change| !planned.contains(&ChangeKey::of(change)))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests;
