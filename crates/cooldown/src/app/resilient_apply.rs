//! Resilient application of a whole-graph plan.
//!
//! A tool that re-resolves the whole graph in one native command (pnpm, cargo, go, deno, uv) applies
//! its candidates **atomically**: if a single candidate is unsatisfiable — an unpublished/yanked
//! version the manager cannot fetch, one side of a mutually-exclusive conflict, or a candidate set
//! that produces a stale lock — the whole command fails and the adapter's `apply` returns an error.
//! Reporting that as "every candidate is held" is wrong: one bad candidate would block every other.
//!
//! [`apply_resilient_with_observer`] wraps `apply` so that, on such a failure, it isolates the
//! offending candidates by **delta-debugging partitioning** (the ddmin idea) and applies a
//! deterministic satisfiable subset, reporting the candidates this bounded search rejects as held.
//! The oracle is the tool's own `apply` (async, and it mutates the project), so each trial restores
//! the caller-provided journal first; a generic binary-search/delta-debugging crate cannot drive that
//! side-effecting async oracle, so the small partitioning loop lives here.
//! The happy path — the whole set resolves — is a single `apply` with no extra cost, and the
//! per-package managers (npm/yarn/bun), which never fail atomically, always take it.

use camino::Utf8Path;
use std::collections::HashSet;

use cooldown_core::{
    ApplyObserver, ApplyReport, Change, PreparedMutation, ProjectMutationState, Result, SkipReason,
    Skipped, ToolWrite,
};

use super::change_key::ChangeKey;
use super::lock::EnvironmentWriteGuard;
use super::partition::PartitionSearch;

#[derive(Debug)]
pub(crate) enum ApplyFailure {
    /// The native apply failed after its observed state was restored successfully, or never
    /// ran because the environment turn was refused, so the project is as it was.
    Failed(cooldown_core::CoreError),
    /// The native apply may have mutated the project, but its state could not be observed or
    /// restored safely.
    /// No later mutation may run.
    RestoreConflict(cooldown_core::CoreError),
}

impl ApplyFailure {
    #[cfg(test)]
    fn into_core_error(self) -> cooldown_core::CoreError {
        match self {
            ApplyFailure::Failed(error) | ApplyFailure::RestoreConflict(error) => error,
        }
    }
}

type ApplyResult<T> = Result<T, ApplyFailure>;

#[cfg(test)]
async fn apply_resilient(
    writer: &dyn ToolWrite,
    project: &cooldown_core::Project,
    plan: &cooldown_core::Plan,
) -> Result<ApplyReport> {
    apply_resilient_full(writer, project, plan)
        .await
        .map(|mutation| mutation.report)
}

#[cfg(test)]
async fn apply_resilient_full(
    writer: &dyn ToolWrite,
    project: &cooldown_core::Project,
    plan: &cooldown_core::Plan,
) -> Result<AppliedMutation> {
    let mutation = PreparedMutation::prepare(writer, project, plan).await?;
    apply_resilient_with_observer(writer, &mutation, &(), &project.root)
        .await
        .map_err(ApplyFailure::into_core_error)
}

/// A successful apply and the project state observed immediately afterwards for later drift checks.
#[derive(Debug)]
pub(crate) struct AppliedMutation {
    pub(crate) report: ApplyReport,
    pub(crate) expected: ProjectMutationState,
    /// Candidates the recovery dropped for a failure that is *not* a resolver rejection (a
    /// verification or stale-lock error, e.g. a peer contract the resolve broke without a
    /// culpable candidate). These are per-candidate errors the caller must report as such —
    /// reclassifying them as policy skips would hide a real defect behind "the resolver rejected
    /// this change" and a `0 errors` summary.
    pub(crate) rejected: Vec<RejectedChange>,
}

/// One candidate dropped by recovery together with the error its singleton trial produced.
#[derive(Debug)]
pub(crate) struct RejectedChange {
    pub(crate) change: Change,
    pub(crate) error: cooldown_core::CoreError,
}

#[tracing::instrument(name = "resolver_trial", skip_all, fields(project = %environment))]
async fn apply_checked(
    writer: &dyn ToolWrite,
    mutation: &PreparedMutation,
    observer: &dyn ApplyObserver,
    environment: &Utf8Path,
) -> ApplyResult<cooldown_core::ApplyAttemptOutcome> {
    // An apply that installs writes the environment a build writes, so it takes the same turn;
    // a lease that cannot be taken is a local failure, since no apply ran.
    let _environment = if writer.mutation_installs() {
        Some(
            EnvironmentWriteGuard::acquire_async(environment)
                .await
                .map_err(ApplyFailure::Failed)?,
        )
    } else {
        None
    };
    cooldown_core::trace::Event::Mutation {
        project: environment.as_str(),
        transition: cooldown_core::trace::Mutation::TrialStarted {
            changes: &mutation.plan().changes,
        },
    }
    .emit();
    let attempt = writer
        .apply_with_observer(mutation, observer)
        .await
        .map_err(ApplyFailure::RestoreConflict)?;
    let outcome = attempt
        .into_outcome_for(mutation)
        .map_err(ApplyFailure::RestoreConflict)?;
    let transition = match &outcome {
        cooldown_core::ApplyAttemptOutcome::Finished {
            report: Ok(report), ..
        } => cooldown_core::trace::Mutation::Accepted {
            changes: &report.applied,
        },
        cooldown_core::ApplyAttemptOutcome::Finished {
            report: Err(err), ..
        } => {
            let reason = err.to_string();
            // Recovery re-runs the whole native apply on subsets of the plan, so the reason it was
            // needed belongs in the diagnostic log too, not only in the run trace.
            tracing::debug!(
                candidates = mutation.plan().changes.len(),
                %reason,
                "resolver trial rejected"
            );
            cooldown_core::trace::Event::Mutation {
                project: environment.as_str(),
                transition: cooldown_core::trace::Mutation::Rejected { reason: &reason },
            }
            .emit();
            return Ok(outcome);
        }
        cooldown_core::ApplyAttemptOutcome::PendingRecovery { detail } => {
            cooldown_core::trace::Mutation::Rejected { reason: detail }
        }
    };
    cooldown_core::trace::Event::Mutation {
        project: environment.as_str(),
        transition,
    }
    .emit();
    Ok(outcome)
}

/// Apply `plan` via `writer`, recovering from an atomic joint-resolve failure by holding only the
/// candidates that actually make the set unsatisfiable.
///
/// Returns the committed [`ApplyReport`]: the applied changes (plus any the resolve genuinely held)
/// and, appended, every candidate the recovery dropped — so one unfetchable or conflicting
/// candidate never blocks the rest.
/// A local environment failure such as a missing binary, read-only tree, or full disk is not a
/// candidate conflict and propagates unchanged.
/// The prepared operation's journal is restored before each recovery trial and before the final
/// commit unless the last trial applied exactly the committed subset, so no partial widen or lock
/// leaks.
/// Its project identity and writable topology are revalidated before every adapter attempt.
/// Native candidate work is forwarded to `observer` across the first attempt and recovery trials.
/// `environment` is the source project's root, whose environment an installing apply writes
/// even when the mutation runs on a copy of the project.
/// The environment turn is taken per attempt, so a sibling lane's install may land between two
/// recovery trials; holding it across the whole search would block every other lane's build
/// and install for the search's duration.
pub(crate) async fn apply_resilient_with_observer(
    writer: &dyn ToolWrite,
    mutation: &PreparedMutation,
    observer: &dyn ApplyObserver,
    environment: &Utf8Path,
) -> ApplyResult<AppliedMutation> {
    let plan = mutation.plan();
    let journal = mutation.journal();
    let first = apply_checked(writer, mutation, observer, environment).await?;
    let (first_report, first_state) = match first {
        cooldown_core::ApplyAttemptOutcome::Finished { report, postimage } => (report, *postimage),
        cooldown_core::ApplyAttemptOutcome::PendingRecovery { detail } => {
            return Err(ApplyFailure::RestoreConflict(
                cooldown_core::CoreError::PendingRecovery(detail),
            ));
        }
    };
    let first_error = match first_report {
        Ok(report) => {
            return Ok(AppliedMutation {
                report,
                expected: first_state,
                rejected: Vec::new(),
            });
        }
        Err(error) if is_mutation_state_conflict(&error) => {
            return Err(ApplyFailure::RestoreConflict(error));
        }
        // A broken local environment (missing binary, full disk, read-only tree, corrupt store, an
        // unreadable lock) is not a per-candidate conflict — propagate it rather than bisecting the
        // plan and misreporting every candidate as held.
        Err(error) if error.is_local_environment_failure() => {
            journal
                .restore_if_unchanged(&first_state)
                .map_err(ApplyFailure::RestoreConflict)?;
            return Err(ApplyFailure::Failed(error));
        }
        // The set is unsatisfiable as a whole. Fall through to isolate the culprits and apply the rest.
        Err(error) => error,
    };

    let Recovery {
        accepted,
        dropped,
        state: trial_state,
        applied,
    } = match without_named_culprit(
        writer,
        mutation,
        first_error,
        first_state,
        observer,
        environment,
    )
    .await?
    {
        Ok(recovery) => recovery,
        Err(state) => {
            verified_satisfiable_subset(writer, mutation, state, observer, environment).await?
        }
    };
    // Sibling changes can share `(name, registry, target)`: two direct members bumping one crate,
    // or two copies of one package converging on one version.
    // Keying each by its full identity (`ChangeKey`, which includes the source version and a
    // direct change's members) keeps recovery from hiding an excluded sibling behind an accepted
    // one.
    let accepted_keys: HashSet<ChangeKey> = accepted.iter().map(ChangeKey::of).collect();

    let (mut report, expected) = commit_recovery(
        writer,
        mutation,
        accepted,
        trial_state,
        applied,
        observer,
        environment,
    )
    .await?;

    let rejected = account_for_excluded(&plan.changes, &accepted_keys, dropped, &mut report);
    Ok(AppliedMutation {
        report,
        expected,
        rejected,
    })
}

/// The report and owned state of a recovery's commit of `accepted`.
///
/// The last trial's report (`applied`) is the commit when that trial applied exactly `accepted`,
/// since `state` is the checked state it left. Otherwise the journal is restored from `state`,
/// so a failed trial leaves nothing, and `accepted` is applied.
async fn commit_recovery(
    writer: &dyn ToolWrite,
    mutation: &PreparedMutation,
    accepted: Vec<Change>,
    state: ProjectMutationState,
    applied: Option<ApplyReport>,
    observer: &dyn ApplyObserver,
    environment: &Utf8Path,
) -> ApplyResult<(ApplyReport, ProjectMutationState)> {
    if let Some(report) = applied {
        return Ok((report, state));
    }
    let journal = mutation.journal();
    journal
        .restore_if_unchanged(&state)
        .map_err(ApplyFailure::RestoreConflict)?;
    if accepted.is_empty() {
        // The checked restore left the preimage, so that is the state cooldown owns; a capture
        // here would adopt an edit made since as cooldown's own and let a later restore
        // overwrite it.
        let preimage = journal
            .state_for(journal)
            .map_err(ApplyFailure::RestoreConflict)?;
        return Ok((ApplyReport::default(), preimage));
    }
    let committed = mutation
        .subset(accepted)
        .map_err(ApplyFailure::RestoreConflict)?;
    let (report, expected) = match apply_checked(writer, &committed, observer, environment).await? {
        cooldown_core::ApplyAttemptOutcome::Finished { report, postimage } => (report, *postimage),
        cooldown_core::ApplyAttemptOutcome::PendingRecovery { detail } => {
            return Err(ApplyFailure::RestoreConflict(
                cooldown_core::CoreError::PendingRecovery(detail),
            ));
        }
    };
    match report {
        Ok(report) => Ok((report, expected)),
        Err(error) if is_mutation_state_conflict(&error) => {
            Err(ApplyFailure::RestoreConflict(error))
        }
        Err(error) => {
            journal
                .restore_if_unchanged(&expected)
                .map_err(ApplyFailure::RestoreConflict)?;
            Err(ApplyFailure::Failed(error))
        }
    }
}

/// Accounts for every planned change the committed subset (`accepted_keys`) excluded: a held row in
/// `report`, or a per-candidate error in the returned list.
///
/// Each verdict follows *why* the change's singleton trial failed (`dropped`): a tool rejection
/// (the resolver could not place it) stays a held skip carrying the tool's own explanation, and so
/// does a resolve cooldown itself refused to commit (its detail names the split or the excluded
/// member it moved), while any other failure — verification, stale lock — is a per-candidate error
/// the caller reports as such, never a policy skip.
/// An excluded change the committed subset moved onto its target anyway is the exception: the
/// replay's applied row with its exact identity reports it, and a hold or error beside that row
/// would contradict it.
/// The writer reports such a row only for a move that replaced the excluded change's copy
/// ([`PreparedMutation::withheld`]), never for one that advanced it for only some dependents.
fn account_for_excluded(
    planned: &[Change],
    accepted_keys: &HashSet<ChangeKey>,
    dropped: Vec<(Change, cooldown_core::CoreError)>,
    report: &mut ApplyReport,
) -> Vec<RejectedChange> {
    let landed: HashSet<ChangeKey> = report.applied.iter().map(ChangeKey::of).collect();
    let mut rejection_errors: std::collections::HashMap<ChangeKey, cooldown_core::CoreError> =
        dropped
            .into_iter()
            .map(|(change, error)| (ChangeKey::of(&change), error))
            .collect();
    let mut rejected = Vec::new();
    for change in planned {
        let key = ChangeKey::of(change);
        if accepted_keys.contains(&key) || landed.contains(&key) {
            continue;
        }
        match rejection_errors.remove(&key) {
            Some(error) if is_resolver_rejection(&error) => {
                report.skipped.push(held(change, Some(&error)));
            }
            Some(error) => rejected.push(RejectedChange {
                change: change.clone(),
                error,
            }),
            // Defensive: partitioning descends every excluded change to a singleton, so an
            // unrecorded exclusion should not happen; keep the generic held row rather than lose it.
            None => report.skipped.push(held(change, None)),
        }
    }
    rejected
}

/// What a recovery found: the changes it commits, the changes it drops with the error that
/// rejected each, and the project state its last trial left.
struct Recovery {
    accepted: Vec<Change>,
    dropped: Vec<(Change, cooldown_core::CoreError)>,
    state: ProjectMutationState,
    /// The report of the last trial when that trial applied exactly `accepted` and left `state`,
    /// so committing needs no second apply.
    applied: Option<ApplyReport>,
}

/// Tries the batch without the one planned change its first failure names, when the tool's error
/// names exactly one.
///
/// A batch that resolves without it holds that change alone, with the error the whole batch failed
/// with.
/// Otherwise the original batch goes to the partition search from the returned state, since a
/// change can be named for a patch another upgrade orphaned, and two named changes may only
/// orphan it together.
async fn without_named_culprit(
    writer: &dyn ToolWrite,
    mutation: &PreparedMutation,
    error: cooldown_core::CoreError,
    state: ProjectMutationState,
    observer: &dyn ApplyObserver,
    environment: &Utf8Path,
) -> ApplyResult<Result<Recovery, ProjectMutationState>> {
    let plan = mutation.plan();
    let Some(position) = writer.named_culprit(&error, &plan.changes) else {
        return Ok(Err(state));
    };
    if plan.changes.len() < 2 {
        return Ok(Err(state));
    }
    let mut rest = plan.changes.clone();
    let culprit = rest.remove(position);
    let journal = mutation.journal();
    journal
        .restore_if_unchanged(&state)
        .map_err(ApplyFailure::RestoreConflict)?;
    let trial = mutation
        .subset(rest.clone())
        .map_err(ApplyFailure::RestoreConflict)?;
    match apply_checked(writer, &trial, observer, environment).await? {
        cooldown_core::ApplyAttemptOutcome::Finished {
            report: Ok(report),
            postimage,
        } => Ok(Ok(Recovery {
            accepted: rest,
            dropped: vec![(culprit, error)],
            state: *postimage,
            applied: Some(report),
        })),
        cooldown_core::ApplyAttemptOutcome::Finished {
            report: Err(error), ..
        } if is_mutation_state_conflict(&error) => Err(ApplyFailure::RestoreConflict(error)),
        cooldown_core::ApplyAttemptOutcome::Finished {
            report: Err(error),
            postimage,
        } if error.is_local_environment_failure() => {
            journal
                .restore_if_unchanged(&postimage)
                .map_err(ApplyFailure::RestoreConflict)?;
            Err(ApplyFailure::Failed(error))
        }
        cooldown_core::ApplyAttemptOutcome::Finished { postimage, .. } => Ok(Err(*postimage)),
        cooldown_core::ApplyAttemptOutcome::PendingRecovery { detail } => Err(
            ApplyFailure::RestoreConflict(cooldown_core::CoreError::PendingRecovery(detail)),
        ),
    }
}

/// A deterministic subset of `changes` that `apply` can resolve together, found by
/// delta-debugging partitioning.
///
/// `accepted` is grown from the empty set and always stays satisfiable. For each group of a
/// [`PartitionSearch`], `accepted + group` is trialled: if it resolves, the group folds into
/// `accepted`; a singleton group that still fails is an irreducible culprit and is dropped; a
/// larger failing group is split in half and re-queued.
/// The partition search is bounded by its tree of groups, but it does not establish that no larger
/// non-contiguous subset would pass.
async fn verified_satisfiable_subset(
    writer: &dyn ToolWrite,
    mutation: &PreparedMutation,
    mut current_state: ProjectMutationState,
    observer: &dyn ApplyObserver,
    environment: &Utf8Path,
) -> ApplyResult<Recovery> {
    let plan = mutation.plan();
    let journal = mutation.journal();
    let mut accepted: Vec<Change> = Vec::new();
    let mut dropped: Vec<(Change, cooldown_core::CoreError)> = Vec::new();
    let mut applied = None;
    let mut search = PartitionSearch::new(plan.changes.clone());

    while let Some(mut trial) = search.next_trial(&accepted) {
        journal
            .restore_if_unchanged(&current_state)
            .map_err(ApplyFailure::RestoreConflict)?;
        let subset = mutation
            .subset(trial.changes.clone())
            .map_err(ApplyFailure::RestoreConflict)?;
        let result = apply_checked(writer, &subset, observer, environment).await?;
        let report = match result {
            cooldown_core::ApplyAttemptOutcome::Finished { report, postimage } => {
                current_state = *postimage;
                report
            }
            cooldown_core::ApplyAttemptOutcome::PendingRecovery { detail } => {
                return Err(ApplyFailure::RestoreConflict(
                    cooldown_core::CoreError::PendingRecovery(detail),
                ));
            }
        };
        // Only the last trial's report describes the project as it now stands.
        applied = None;
        match report {
            Ok(report) => {
                accepted = trial.changes;
                applied = Some(report);
            }
            Err(error) if is_mutation_state_conflict(&error) => {
                return Err(ApplyFailure::RestoreConflict(error));
            }
            // A broken local environment surfacing mid-recovery must propagate, not be charged to
            // whichever candidates happen to be in this trial group.
            Err(error) if error.is_local_environment_failure() => {
                journal
                    .restore_if_unchanged(&current_state)
                    .map_err(ApplyFailure::RestoreConflict)?;
                return Err(ApplyFailure::Failed(error));
            }
            // The group cannot join `accepted`: split it, or drop it if it is a single culprit —
            // keeping the culprit's own error so the caller can report *why* it was dropped.
            Err(_) if trial.group.len() > 1 => search.split(trial),
            Err(error) => dropped.extend(trial.group.pop().map(|change| (change, error))),
        }
    }
    Ok(Recovery {
        accepted,
        dropped,
        state: current_state,
        applied,
    })
}

fn is_mutation_state_conflict(error: &cooldown_core::CoreError) -> bool {
    matches!(
        error,
        cooldown_core::CoreError::LockConflict(_)
            | cooldown_core::CoreError::LockUnreadable(_)
            | cooldown_core::CoreError::PendingRecovery(_)
    )
}

/// A held skip for a candidate the resolve could not place. It blames itself (the generic "resolver
/// rejected this change" form), matching what each adapter emitted when it marked the whole batch
/// held — elaborated with the tool's own explanation when the singleton trial's rejection is
/// available, since that text carries the facts the generic message lacks (which requirement
/// conflicts, and who declares it).
/// A failure that means the resolver could not (or cooldown would not) place the candidate, as
/// opposed to a broken environment or a verification failure: the tool's own non-zero exit, or a
/// resolve cooldown refused to commit.
fn is_resolver_rejection(error: &cooldown_core::CoreError) -> bool {
    matches!(
        error,
        cooldown_core::CoreError::Tool { .. } | cooldown_core::CoreError::UnacceptableResolve(_)
    )
}

fn held(change: &Change, rejection: Option<&cooldown_core::CoreError>) -> Skipped {
    Skipped {
        change: change.clone(),
        reason: SkipReason::ResolverConflict,
        offending: Some(change.package.clone()),
        detail: rejection.and_then(rejection_detail),
    }
}

/// The longest rejection explanation a skip row carries, in characters.
/// uv's derivation for a real conflict runs several sentences, and the JSON report has no width
/// to respect; the cap only bounds tool-controlled stderr that could be arbitrarily long.
const REJECTION_DETAIL_CHARS: usize = 1500;

/// The tool's own explanation of a rejection, from its failure sentence to the end of its
/// stderr, folded onto one line and bounded for the report.
/// `None` for non-tool errors and empty stderr, falling back to the generic reason message.
/// The text reaches the TTY and JSON reports verbatim, so embedded URLs are stripped of
/// credentials here, at construction.
/// A resolve cooldown itself refused carries a detail it wrote, so that one passes through whole.
fn rejection_detail(error: &cooldown_core::CoreError) -> Option<String> {
    if let cooldown_core::CoreError::UnacceptableResolve(detail) = error {
        return Some(detail.clone());
    }
    let explanation = rejection_explanation(error)?;
    Some(format!("the resolver rejected this change: {explanation}"))
}

/// The tool's own words in a rejection, as [`rejection_detail`] quotes them.
pub(crate) fn rejection_explanation(error: &cooldown_core::CoreError) -> Option<String> {
    let cooldown_core::CoreError::Tool { stderr, .. } = error else {
        return None;
    };
    // Start at the tool's own failure sentence — cargo and uv prefix it `error`, pnpm its error
    // code (`[ERR_PNPM_…]`, or `ERR_PNPM_…` before pnpm 11), uv's resolver conflicts `×` ("× No
    // solution found when resolving dependencies") — rather than at the progress noise around it
    // ("Updating crates.io index", "Using CPython 3.12.13", pnpm's `Progress: resolved …`),
    // which says nothing about the rejection.
    // The fallback still skips the known chatter prefixes so a stderr with no marked sentence
    // starts at its first substantive line, not the banner.
    let noise = |line: &&str| {
        [
            "Using CPython",
            "Creating virtual environment",
            "Resolved ",
            "Audited ",
            "Updating ",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
    };
    let lines: Vec<&str> = stderr.lines().map(str::trim).collect();
    let start = lines
        .iter()
        .position(|line| {
            line.starts_with("error")
                || line.starts_with('×')
                || line.trim_start_matches('[').starts_with("ERR_PNPM_")
        })
        .or_else(|| {
            lines
                .iter()
                .position(|line| !line.is_empty() && !noise(line))
        })
        .or_else(|| lines.iter().position(|line| !line.is_empty()))?;
    // The explanation follows the sentence: uv's `╰─▶ Because …` derivation, which names the
    // requirement that conflicts and who declares it, or cargo's `required by` attribution and
    // version list.
    // The sentence alone ("No solution found when resolving dependencies:") says nothing a
    // reader can act on, so the whole block is kept, folded onto one line with the tree glyphs
    // dropped.
    let explanation = lines
        .iter()
        .skip(start)
        .map(|line| without_tree_glyphs(line))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    // Resolver errors quote registry URLs, which can embed credentials on private registries;
    // redact before the cap bounds the (possibly lengthened) text.
    let mut explanation = cooldown_core::redact::url_secrets(&explanation);
    // Char-boundary-safe cap: stderr is tool-controlled and can be arbitrarily long.
    if let Some((cut, _)) = explanation.char_indices().nth(REJECTION_DETAIL_CHARS) {
        explanation.truncate(cut);
        explanation.push('…');
    }
    Some(explanation)
}

/// A stderr line without the box-drawing prefix uv's error tree gives it (`×`, `│`, `╰─▶`), which
/// only draws a structure the folded text no longer has.
fn without_tree_glyphs(line: &str) -> &str {
    line.trim_start_matches(['×', '│', '╰', '├', '─', '▶', ' '])
}

#[cfg(test)]
mod tests {
    use indoc::{formatdoc, indoc};

    /// uv's verdict sentence is followed by the derivation that names the conflicting
    /// requirement and who declares it; the row must carry that derivation, folded onto one
    /// line, rather than stop at the colon the sentence ends with.
    #[test]
    fn rejection_detail_keeps_the_resolvers_derivation() {
        // A `uv lock` rejection as uv prints it, wrapped at its own width with the tree glyphs.
        let stderr = indoc! {"
            Using CPython 3.12.13
              × No solution found when resolving dependencies for split (markers:
              │ python_full_version == '3.12.*' and sys_platform == 'darwin'):
              ╰─▶ Because litellm==1.91.5 depends on openai>=2.20.0,<3.0.0 and your
                  project depends on litellm==1.91.5, we can conclude that your project
                  depends on openai>=2.20.0,<3.0.0.
                  And because your project depends on openai>=3.1.0, we can conclude that
                  your project's requirements are unsatisfiable.
        "};
        let conflict = CoreError::Tool {
            tool: "uv".into(),
            termination: ToolTermination::ExitCode(1),
            stderr: stderr.into(),
        };
        let detail = super::rejection_detail(&conflict).expect("tool stderr yields a detail");
        assert_eq!(
            detail,
            "the resolver rejected this change: No solution found when resolving dependencies \
             for split (markers: python_full_version == '3.12.*' and sys_platform == 'darwin'): \
             Because litellm==1.91.5 depends on openai>=2.20.0,<3.0.0 and your project depends \
             on litellm==1.91.5, we can conclude that your project depends on \
             openai>=2.20.0,<3.0.0. And because your project depends on openai>=3.1.0, we can \
             conclude that your project's requirements are unsatisfiable."
        );

        // Tool-controlled stderr is still bounded: a runaway explanation is cut at the cap.
        let runaway = CoreError::Tool {
            tool: "uv".into(),
            termination: ToolTermination::ExitCode(1),
            stderr: formatdoc! {"
                error: too long
                {}", "x ".repeat(2000)},
        };
        let detail = super::rejection_detail(&runaway).expect("stderr yields a detail");
        assert!(detail.ends_with('…'), "{detail}");
        assert!(detail.chars().count() <= super::REJECTION_DETAIL_CHARS + 60);
    }

    /// pnpm opens its failure with the error code, after its progress lines.
    #[test]
    fn rejection_detail_starts_at_pnpms_error_code() {
        let unused = CoreError::Tool {
            tool: "pnpm".into(),
            termination: ToolTermination::ExitCode(1),
            stderr: indoc! {r#"
                Progress: resolved 4, reused 0, downloaded 0, added 0
                [ERR_PNPM_UNUSED_PATCH] The following patches were not used: is-odd@2.0.0

                Either remove them from "patchedDependencies" or update them to match packages in your dependencies.
            "#}
            .into(),
        };
        let detail = super::rejection_detail(&unused).expect("tool stderr yields a detail");
        assert!(
            detail.starts_with(
                "the resolver rejected this change: [ERR_PNPM_UNUSED_PATCH] The following patches"
            ),
            "{detail}"
        );
    }

    #[test]
    fn rejection_detail_prefers_the_failure_sentence_over_progress_chatter() {
        // uv prints environment banners before its verdict, and its no-solution sentence carries
        // a `×` marker with no `error:` prefix — the row detail must surface the verdict, never
        // "Using CPython 3.12.13".
        let conflict = CoreError::Tool {
            tool: "uv".into(),
            termination: ToolTermination::ExitCode(1),
            stderr: indoc! {"
                Using CPython 3.12.13
                  × No solution found when resolving dependencies:
            "}
            .into(),
        };
        let detail = super::rejection_detail(&conflict).expect("tool stderr yields a detail");
        assert!(
            detail.ends_with(": No solution found when resolving dependencies:"),
            "the resolver verdict is the detail, without its tree glyph: {detail}"
        );
        assert!(!detail.contains("Using CPython"));

        // With neither an `error:` nor a `×` sentence, the first substantive line wins over the
        // banner; a banner-only stderr still yields the banner rather than nothing.
        let odd = CoreError::Tool {
            tool: "uv".into(),
            termination: ToolTermination::ExitCode(2),
            stderr: indoc! {"
                Using CPython 3.12.13
                failed to fetch metadata
            "}
            .into(),
        };
        let detail = super::rejection_detail(&odd).expect("substantive line yields a detail");
        assert!(detail.contains("failed to fetch metadata"), "{detail}");
        let banner_only = CoreError::Tool {
            tool: "uv".into(),
            termination: ToolTermination::ExitCode(2),
            stderr: "Using CPython 3.12.13\n".into(),
        };
        let detail = super::rejection_detail(&banner_only).expect("banner-only still reports");
        assert!(detail.contains("Using CPython 3.12.13"));
    }

    use super::{
        ApplyFailure, Skipped, apply_resilient, apply_resilient_full, apply_resilient_with_observer,
    };
    use async_trait::async_trait;
    use camino::Utf8Path;
    use color_eyre::eyre;
    use cooldown_core::{
        ApplyObserver, ApplyReport, Change, CoreError, PackageId, Plan, PreparedMutation, Project,
        ProjectMutationJournal, Result, RewriteMode, ToolId, ToolTermination, ToolWrite,
        UpdateKind, VerifyReport, Version,
    };
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const TOOL: ToolId = ToolId("mock");

    /// Decides whether a trial plan (by package names) resolves — the mock's satisfiability oracle.
    type ResolveOracle = Box<dyn Fn(&[String]) -> bool + Send + Sync>;

    fn change(name: &str) -> Change {
        change_from(name, "1.0.0", "2.0.0")
    }

    fn change_from(name: &str, from: &str, to: &str) -> Change {
        Change {
            package: PackageId::new(TOOL, name.to_string(), None),
            from: Version::new(from),
            to: Version::new(to),
            kind: UpdateKind::Minor,
            downgrade: false,
            direct: true,
            members: Vec::new(),
        }
    }

    fn member(name: &str, path: &str) -> cooldown_core::MemberRef {
        cooldown_core::MemberRef {
            name: name.to_string(),
            path: path.to_string(),
        }
    }

    fn plan(names: &[&str]) -> Plan {
        Plan {
            changes: names.iter().map(|name| change(name)).collect(),
            rewrite: RewriteMode::Auto,
            ..Plan::default()
        }
    }

    /// A [`Project`] rooted in its own temporary directory.
    struct TempProject {
        /// Owns the temporary directory; dropping it deletes the project tree.
        directory: tempfile::TempDir,
        project: Project,
    }

    fn temp_project() -> TempProject {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        let manifest = root.join("manifest");
        let project = Project {
            root,
            kind: TOOL,
            manifest,
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        TempProject {
            directory: dir,
            project,
        }
    }

    /// A local fault the mock injects before consulting the resolve oracle, so a test can assert it
    /// propagates as-is rather than being bisected into a held report.
    enum Fault {
        Spawn,
        Environment,
        Filesystem,
    }

    #[derive(Clone, Copy)]
    enum RejectError {
        Tool,
        StaleLock,
        Refused,
    }

    /// A `ToolWrite` whose joint resolve (`apply`) is unsatisfiable iff the plan contains any package
    /// in `unsatisfiable_with` AND the `requires` rule (a conflict): the closure decides per plan.
    /// `apply` reports every change applied on success; the journal is empty so restore is a no-op.
    /// `apply_calls` counts invocations so a test can assert the happy path adds no overhead.
    struct MockWriter {
        tool: ToolId,
        resolves: ResolveOracle,
        fault: Option<Fault>,
        reject_error: RejectError,
        apply_calls: AtomicUsize,
        installs: bool,
        /// Whether a successful apply also moves every withheld change onto its target, reported as
        /// a transitive collateral row the way a lock diff reports it.
        lands_withheld: bool,
        /// The package a failed apply's error names as its cause, rightly or not.
        named: Option<&'static str>,
        /// The package names of every apply, in order.
        trials: parking_lot::Mutex<Vec<Vec<String>>>,
    }

    impl MockWriter {
        fn new(resolves: impl Fn(&[String]) -> bool + Send + Sync + 'static) -> Self {
            MockWriter {
                tool: TOOL,
                resolves: Box::new(resolves),
                fault: None,
                reject_error: RejectError::Tool,
                apply_calls: AtomicUsize::new(0),
                installs: false,
                lands_withheld: false,
                named: None,
                trials: parking_lot::Mutex::default(),
            }
        }

        /// A failed apply's error names `package` as its cause.
        fn naming(mut self, package: &'static str) -> Self {
            self.named = Some(package);
            self
        }

        fn trials(&self) -> Vec<Vec<String>> {
            self.trials.lock().clone()
        }

        fn stale_lock(resolves: impl Fn(&[String]) -> bool + Send + Sync + 'static) -> Self {
            MockWriter {
                reject_error: RejectError::StaleLock,
                ..MockWriter::new(resolves)
            }
        }

        fn refusing(resolves: impl Fn(&[String]) -> bool + Send + Sync + 'static) -> Self {
            MockWriter {
                reject_error: RejectError::Refused,
                ..MockWriter::new(resolves)
            }
        }

        fn with_tool(mut self, tool: ToolId) -> Self {
            self.tool = tool;
            self
        }

        fn landing_withheld(mut self) -> Self {
            self.lands_withheld = true;
            self
        }

        /// The writer installs as it applies, so every apply takes the environment turn.
        fn installing(mut self) -> Self {
            self.installs = true;
            self
        }

        fn apply_calls(&self) -> usize {
            self.apply_calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl ToolWrite for MockWriter {
        fn mutation_tool(&self) -> ToolId {
            self.tool
        }

        fn mutation_installs(&self) -> bool {
            self.installs
        }

        fn named_culprit(&self, _error: &CoreError, changes: &[Change]) -> Option<usize> {
            changes
                .iter()
                .position(|change| Some(change.package.name.as_str()) == self.named)
        }

        async fn mutation_journal(
            &self,
            project: &Project,
            _plan: &Plan,
        ) -> Result<ProjectMutationJournal> {
            ProjectMutationJournal::capture(&project.root, [Utf8Path::new("requirements.txt")])
        }

        async fn apply(&self, mutation: &PreparedMutation) -> Result<ApplyReport> {
            let (_, plan, _) = mutation.parts_for(self)?;
            self.apply_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(fault) = &self.fault {
                return Err(match fault {
                    Fault::Spawn => CoreError::ToolSpawn {
                        tool: "mock".into(),
                        detail: "binary missing".into(),
                    },
                    Fault::Environment => CoreError::Tool {
                        tool: "pnpm".into(),
                        termination: ToolTermination::ExitCode(1),
                        stderr: "pnpm: unable to open database file".into(),
                    },
                    Fault::Filesystem => {
                        CoreError::Filesystem("manifest is read-only (os error 30)".into())
                    }
                });
            }
            let names: Vec<String> = plan
                .changes
                .iter()
                .map(|change| change.package.name.clone())
                .collect();
            self.trials.lock().push(names.clone());
            if (self.resolves)(&names) {
                let collateral = mutation
                    .withheld()
                    .iter()
                    .filter(|_| self.lands_withheld)
                    .map(|change| Change {
                        direct: false,
                        members: Vec::new(),
                        ..change.clone()
                    });
                Ok(ApplyReport {
                    applied: plan.changes.iter().cloned().chain(collateral).collect(),
                    ..ApplyReport::default()
                })
            } else {
                Err(match self.reject_error {
                    RejectError::Tool => CoreError::Tool {
                        tool: "mock".into(),
                        termination: ToolTermination::ExitCode(1),
                        stderr: "unsatisfiable".into(),
                    },
                    RejectError::StaleLock => CoreError::StaleLock(
                        "pnpm-lock.yaml importer apps/admin dependency vite: version 7.3.5 does not satisfy range ^6".into(),
                    ),
                    RejectError::Refused => CoreError::UnacceptableResolve(
                        "the resolve split a workspace dependency: vite resolved at 6.4.3 across the workspace before the run and at several versions after it".into(),
                    ),
                })
            }
        }

        async fn apply_with_observer(
            &self,
            mutation: &PreparedMutation,
            observer: &dyn ApplyObserver,
        ) -> Result<cooldown_core::ApplyAttempt> {
            let (_, plan, journal) = mutation.parts_for(self)?;
            for change in &plan.changes {
                observer.candidate_started(change);
            }
            let report = self.apply(mutation).await;
            let postimage = journal.capture_state()?;
            mutation.finished_attempt(report, &postimage)
        }

        async fn build(&self, _project: &Project) -> Result<VerifyReport> {
            Ok(VerifyReport {
                ok: true,
                detail: String::new(),
            })
        }
    }

    /// A change the failure names alone is held after one trial without it, and the rest commits
    /// as that trial applied it, without a partition search or a second apply.
    #[tokio::test]
    async fn a_culprit_the_failure_names_is_held_without_a_search() -> eyre::Result<()> {
        let temp = temp_project();
        let writer =
            MockWriter::new(|names| !names.iter().any(|name| name == "kobalte")).naming("kobalte");
        let report = apply_resilient(
            &writer,
            &temp.project,
            &plan(&["a", "b", "kobalte", "c", "d"]),
        )
        .await?;

        let rest = ["a", "b", "c", "d"].map(str::to_owned).to_vec();
        let full = ["a", "b", "kobalte", "c", "d"].map(str::to_owned).to_vec();
        assert_eq!(writer.trials(), [full, rest]);
        assert_eq!(
            names(&report.applied),
            BTreeSet::from(["a", "b", "c", "d"].map(str::to_owned))
        );
        let held: Vec<_> = report
            .skipped
            .iter()
            .map(|skip| skip.change.package.name.as_str())
            .collect();
        assert_eq!(held, ["kobalte"]);
        Ok(())
    }

    /// A partition search whose last trial applied exactly the subset it accepts commits that
    /// trial instead of applying the subset again.
    #[tokio::test]
    async fn the_search_commits_its_last_verified_trial() -> eyre::Result<()> {
        let temp = temp_project();
        let writer = MockWriter::new(|names| !names.iter().any(|name| name == "a"));
        let report = apply_resilient(&writer, &temp.project, &plan(&["a", "b", "c", "d"])).await?;

        let logged = writer.trials();
        let trials: Vec<Vec<&str>> = logged
            .iter()
            .map(|trial| trial.iter().map(String::as_str).collect())
            .collect();
        assert_eq!(
            trials,
            [
                vec!["a", "b", "c", "d"],
                vec!["a", "b"],
                vec!["a"],
                vec!["b"],
                vec!["b", "c", "d"],
            ]
        );
        assert_eq!(
            names(&report.applied),
            BTreeSet::from(["b", "c", "d"].map(str::to_owned))
        );
        assert_eq!(skipped_names(&report), BTreeSet::from(["a".to_owned()]));
        Ok(())
    }

    /// With the culprit last, every group on the way to it makes up the failed batch again. The
    /// batch is tried a second time, then only once more for the culprit itself.
    #[tokio::test]
    async fn the_search_tries_the_failed_batch_no_more_than_it_needs() -> eyre::Result<()> {
        let temp = temp_project();
        let batch: Vec<String> = (0..16).map(|index| format!("c{index:02}")).collect();
        let batch: Vec<&str> = batch.iter().map(String::as_str).collect();
        let writer = MockWriter::new(|names| !names.iter().any(|name| name == "c15"));
        let report = apply_resilient(&writer, &temp.project, &plan(&batch)).await?;

        let whole = writer.trials();
        let whole = whole.iter().filter(|trial| trial.len() == batch.len());
        assert_eq!(whole.count(), 3);
        assert_eq!(report.applied.len(), 15);
        assert_eq!(skipped_names(&report), BTreeSet::from(["c15".to_owned()]));
        Ok(())
    }

    /// A batch that failed once in passing, for example on a registry error, holds nothing, not
    /// even the changes that only work together.
    #[tokio::test]
    async fn a_batch_that_failed_in_passing_lands_whole() -> eyre::Result<()> {
        let temp = temp_project();
        let failures = AtomicUsize::new(1);
        let writer = MockWriter::new(move |names| {
            let has = |name: &str| names.iter().any(|other| other == name);
            let passed = failures
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_err();
            passed && has("package") == has("its-peer")
        });
        let batch = plan(&["a", "b", "package", "its-peer"]);
        let report = apply_resilient(&writer, &temp.project, &batch).await?;

        assert_eq!(names(&report.applied), names(&batch.changes));
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        Ok(())
    }

    /// A change named for a failure another change causes is not held: the batch without it still
    /// fails, so the search runs over the original batch and holds only the real culprit.
    #[tokio::test]
    async fn a_wrongly_named_change_costs_one_trial_and_no_hold() -> eyre::Result<()> {
        let temp = temp_project();
        let writer =
            MockWriter::new(|names| !names.iter().any(|name| name == "parent")).naming("patched");
        let report = apply_resilient(
            &writer,
            &temp.project,
            &plan(&["patched", "parent", "other"]),
        )
        .await?;

        let logged = writer.trials();
        let trials: Vec<Vec<&str>> = logged
            .iter()
            .map(|trial| trial.iter().map(String::as_str).collect())
            .collect();
        assert_eq!(
            trials,
            [
                vec!["patched", "parent", "other"],
                vec!["parent", "other"],
                vec!["patched"],
                vec!["patched", "parent", "other"],
                vec!["patched", "parent"],
                vec!["patched", "other"],
            ],
            "one probe, then the search over the original batch, which commits its last verified \
             trial"
        );
        assert_eq!(
            names(&report.applied),
            BTreeSet::from(["patched", "other"].map(str::to_owned))
        );
        let held: Vec<_> = report
            .skipped
            .iter()
            .map(|skip| skip.change.package.name.as_str())
            .collect();
        assert_eq!(held, ["parent"]);
        Ok(())
    }

    fn names(changes: &[Change]) -> BTreeSet<String> {
        changes
            .iter()
            .map(|change| change.package.name.clone())
            .collect()
    }

    fn skipped_names(report: &ApplyReport) -> BTreeSet<String> {
        report
            .skipped
            .iter()
            .map(|skipped| skipped.change.package.name.clone())
            .collect()
    }

    fn skipped_from_versions(report: &ApplyReport) -> BTreeSet<String> {
        report
            .skipped
            .iter()
            .map(|skipped| skipped.change.from.to_string())
            .collect()
    }

    #[tokio::test]
    async fn happy_path_is_a_single_apply_with_no_bisection() {
        // Everything resolves: exactly one `apply`, every change applied, nothing held.
        let writer = MockWriter::new(|_| true);
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        let plan = plan(&["a", "b", "c"]);
        let report = apply_resilient(&writer, &project, &plan).await.unwrap();

        assert_eq!(names(&report.applied), names(&plan.changes));
        assert!(report.skipped.is_empty());
        assert_eq!(writer.apply_calls(), 1);
    }

    /// A refused environment turn is a local failure: the apply never ran, so the project is as
    /// it was and later mutations may still run.
    #[tokio::test]
    async fn a_refused_environment_turn_fails_before_any_apply() -> eyre::Result<()> {
        let writer = MockWriter::new(|_| true).installing();
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        std::fs::write(project.root.join("requirements.txt"), "original")?;
        let plan = plan(&["a"]);
        let mutation = PreparedMutation::prepare(&writer, &project, &plan).await?;
        // The holder is in this process, so the conflict is immediate instead of a wait.
        let _held = cooldown_core::fs::ProjectWriteLease::acquire_environment(
            cooldown_core::fs::ProjectCoordination::resolve(&project.root)?,
        )?;

        let result = apply_resilient_with_observer(&writer, &mutation, &(), &project.root).await;

        std::assert_matches!(
            result,
            Err(ApplyFailure::Failed(CoreError::LockConflict(_)))
        );
        assert_eq!(writer.apply_calls(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn prepared_operation_rejects_another_adapter() -> eyre::Result<()> {
        let writer = MockWriter::new(|_| true);
        let other = MockWriter::new(|_| true).with_tool(ToolId("other"));
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        std::fs::write(project.root.join("requirements.txt"), "original")?;
        let plan = plan(&["a"]);
        let mutation = PreparedMutation::prepare(&writer, &project, &plan).await?;

        let result = other.apply(&mutation).await;

        std::assert_matches!(result, Err(CoreError::LockConflict(_)));
        assert_eq!(other.apply_calls(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn prepared_operation_rejects_an_unauthorized_retry_subset() -> eyre::Result<()> {
        let writer = MockWriter::new(|_| true);
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        std::fs::write(project.root.join("requirements.txt"), "original")?;
        let mutation = PreparedMutation::prepare(&writer, &project, &plan(&["a"])).await?;

        let result = mutation.subset(vec![change("b")]);

        std::assert_matches!(result, Err(CoreError::LockConflict(_)));
        Ok(())
    }

    #[tokio::test]
    async fn prepared_operation_rejects_another_projects_postimage() -> eyre::Result<()> {
        let writer = MockWriter::new(|_| true);
        let TempProject {
            directory: _first_directory,
            project: first,
        } = temp_project();
        let TempProject {
            directory: _second_directory,
            project: second,
        } = temp_project();
        std::fs::write(first.root.join("requirements.txt"), "first")?;
        std::fs::write(second.root.join("requirements.txt"), "second")?;
        let plan = plan(&["a"]);
        let first_mutation = PreparedMutation::prepare(&writer, &first, &plan).await?;
        let second_mutation = PreparedMutation::prepare(&writer, &second, &plan).await?;
        let postimage = first_mutation.journal().capture_state()?;
        let attempt = first_mutation.finished_attempt(Ok(ApplyReport::default()), &postimage)?;

        let result = attempt.into_outcome_for(&second_mutation);

        std::assert_matches!(result, Err(CoreError::LockConflict(_)));
        Ok(())
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn retargeted_file_symlink_stops_an_in_place_adapter_before_dispatch() -> eyre::Result<()>
    {
        use std::os::unix::fs::symlink;

        let writer = MockWriter::new(|_| true);
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        let external = tempfile::tempdir()?;
        let external = camino::Utf8PathBuf::from_path_buf(external.path().to_owned())
            .map_err(|path| eyre::eyre!("path is not UTF-8: {}", path.display()))?;
        let relative = Utf8Path::new("requirements.txt");
        std::fs::write(project.root.join(relative), "original")?;
        std::fs::write(external.join(relative), "external")?;
        let plan = plan(&["a"]);
        let mutation = PreparedMutation::prepare(&writer, &project, &plan).await?;
        std::fs::remove_file(project.root.join(relative))?;
        symlink(external.join(relative), project.root.join(relative))?;

        let result = apply_resilient_with_observer(&writer, &mutation, &(), &project.root).await;

        std::assert_matches!(
            result,
            Err(ApplyFailure::RestoreConflict(CoreError::LockConflict(_)))
        );
        assert_eq!(writer.apply_calls(), 0);
        assert_eq!(
            std::fs::read_to_string(external.join(relative))?,
            "external"
        );
        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn new_hard_link_stops_an_in_place_adapter_before_dispatch() -> eyre::Result<()> {
        let writer = MockWriter::new(|_| true);
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        let external = tempfile::tempdir()?;
        let external = camino::Utf8PathBuf::from_path_buf(external.path().to_owned())
            .map_err(|path| eyre::eyre!("path is not UTF-8: {}", path.display()))?;
        let relative = Utf8Path::new("requirements.txt");
        std::fs::write(project.root.join(relative), "original")?;
        let plan = plan(&["a"]);
        let mutation = PreparedMutation::prepare(&writer, &project, &plan).await?;
        std::fs::hard_link(project.root.join(relative), external.join(relative))?;

        let result = apply_resilient_with_observer(&writer, &mutation, &(), &project.root).await;

        std::assert_matches!(
            result,
            Err(ApplyFailure::RestoreConflict(CoreError::LockConflict(_)))
        );
        assert_eq!(writer.apply_calls(), 0);
        assert_eq!(
            std::fs::read_to_string(external.join(relative))?,
            "original"
        );
        Ok(())
    }

    #[tokio::test]
    async fn observed_apply_forwards_every_native_candidate() -> eyre::Result<()> {
        struct Counter(AtomicUsize);

        impl ApplyObserver for Counter {
            fn candidate_started(&self, _change: &Change) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let writer = MockWriter::new(|_| true);
        let observer = Counter(AtomicUsize::new(0));
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        let plan = plan(&["a", "b", "c"]);
        let mutation = PreparedMutation::prepare(&writer, &project, &plan).await?;

        apply_resilient_with_observer(&writer, &mutation, &observer, &project.root)
            .await
            .map_err(ApplyFailure::into_core_error)?;

        assert_eq!(observer.0.load(Ordering::SeqCst), 3);
        Ok(())
    }

    #[tokio::test]
    async fn one_unfetchable_candidate_is_isolated_and_the_rest_apply() {
        // `colors` is unfetchable (the resolve fails whenever it is present); every other candidate
        // must still be applied — the exact "one bad version blocks everything" bug this guards.
        let writer = MockWriter::new(|names| !names.iter().any(|n| n == "colors"));
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        let plan = plan(&["a", "b", "colors", "c", "d"]);
        let report = apply_resilient(&writer, &project, &plan).await.unwrap();

        assert_eq!(
            names(&report.applied),
            ["a", "b", "c", "d"]
                .iter()
                .map(ToString::to_string)
                .collect()
        );
        assert_eq!(
            skipped_names(&report),
            std::iter::once("colors".to_string()).collect()
        );
    }

    #[tokio::test]
    async fn stale_lock_candidate_is_isolated_and_reported_as_an_error_not_a_skip() {
        // A stale lock from a trial resolve is a property of that candidate set, not the local machine.
        // The recovery oracle must bisect it just like an unsatisfiable resolve, so one pnpm importer
        // mismatch does not turn the whole workspace into held candidates — but the dropped
        // candidate itself is a verification failure, not a resolver rejection: it must surface as
        // a per-candidate error carrying the original message, never as a "resolver rejected this
        // change" skip in a report claiming 0 errors.
        let writer = MockWriter::stale_lock(|names| !names.iter().any(|name| name == "vite"));
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        let plan = plan(&["a", "vite", "b"]);
        let mutation = apply_resilient_full(&writer, &project, &plan)
            .await
            .unwrap();

        assert_eq!(
            names(&mutation.report.applied),
            ["a", "b"].iter().map(ToString::to_string).collect()
        );
        assert!(
            skipped_names(&mutation.report).is_empty(),
            "a verification failure must not be reclassified as a policy skip"
        );
        let rejected: Vec<&str> = mutation
            .rejected
            .iter()
            .map(|rejection| rejection.change.package.name.as_str())
            .collect();
        assert_eq!(rejected, ["vite"]);
        assert!(
            matches!(
                mutation.rejected.first().map(|rejection| &rejection.error),
                Some(cooldown_core::CoreError::StaleLock(detail))
                    if detail.contains("does not satisfy range")
            ),
            "the trial's own error (and its message) must be preserved"
        );
        assert!(
            writer.apply_calls() > 1,
            "stale lock must be bisected, not propagated as a local fault"
        );
    }

    /// A resolve cooldown itself refused to commit (a split it introduced, an excluded importer it
    /// moved) is a property of the candidate set, like a resolver rejection: it is bisected to the
    /// responsible candidate, which is held with cooldown's own detail — never an error that would
    /// abort the run, since the lock was restored and nothing is broken.
    #[tokio::test]
    async fn refused_resolve_candidate_is_isolated_and_held_with_its_detail() {
        let writer = MockWriter::refusing(|names| !names.iter().any(|name| name == "vite"));
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        let plan = plan(&["a", "vite", "b"]);
        let mutation = apply_resilient_full(&writer, &project, &plan)
            .await
            .unwrap();

        assert_eq!(
            names(&mutation.report.applied),
            ["a", "b"].iter().map(ToString::to_string).collect()
        );
        assert!(
            mutation.rejected.is_empty(),
            "a refusal is a hold, not an error"
        );
        let [held] = mutation.report.skipped.as_slice() else {
            panic!("{:?}", mutation.report.skipped);
        };
        assert_eq!(held.change.package.name, "vite");
        assert_eq!(held.reason, cooldown_core::SkipReason::ResolverConflict);
        assert!(
            held.detail
                .as_deref()
                .is_some_and(|detail| detail.contains("split a workspace dependency")),
            "cooldown's own detail passes through whole: {:?}",
            held.detail
        );
        assert!(
            writer.apply_calls() > 1,
            "a refusal is bisected, not propagated"
        );
    }

    #[tokio::test]
    async fn tool_rejected_candidate_keeps_its_stderr_in_the_held_skip_detail() {
        // A genuine resolver rejection stays a held skip — but no longer a bare one: the tool's
        // own first stderr line (which requirement, held by whom) rides along as the detail.
        let writer = MockWriter::new(|names| !names.iter().any(|name| name == "colors"));
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        let plan = plan(&["a", "colors", "b"]);
        let report = apply_resilient(&writer, &project, &plan).await.unwrap();

        let held: Vec<&Skipped> = report
            .skipped
            .iter()
            .filter(|skipped| skipped.change.package.name == "colors")
            .collect();
        assert_eq!(held.len(), 1);
        assert_eq!(
            held.first().and_then(|skipped| skipped.detail.as_deref()),
            Some("the resolver rejected this change: unsatisfiable"),
        );
    }

    #[tokio::test]
    async fn multiple_unfetchable_candidates_are_all_isolated() {
        let writer =
            MockWriter::new(|names| !names.iter().any(|n| n == "colors" || n == "left-pad"));
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        let plan = plan(&["a", "colors", "b", "left-pad", "c"]);
        let report = apply_resilient(&writer, &project, &plan).await.unwrap();

        assert_eq!(
            names(&report.applied),
            ["a", "b", "c"].iter().map(ToString::to_string).collect()
        );
        assert_eq!(
            skipped_names(&report),
            ["colors", "left-pad"]
                .iter()
                .map(ToString::to_string)
                .collect()
        );
    }

    #[tokio::test]
    async fn target_collision_reports_excluded_direct_sibling_as_held() {
        // Two workspace members can bump the same package to the same target from different current
        // lines. If recovery accepts one member and excludes the other, the excluded sibling must not
        // disappear behind a `(name, to)` key collision.
        let writer = MockWriter::new(|names| {
            !names
                .iter()
                .any(|name| name == "nix" && names.iter().filter(|n| *n == "nix").count() > 1)
        });
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        let mut app_a = change_from("nix", "0.28.0", "0.31.3");
        app_a.members = vec![member("app-a", "crates/app-a")];
        let mut app_b = change_from("nix", "0.30.0", "0.31.3");
        app_b.members = vec![member("app-b", "crates/app-b")];
        let plan = Plan {
            changes: vec![app_a, app_b],
            rewrite: RewriteMode::Auto,
            ..Plan::default()
        };
        let report = apply_resilient(&writer, &project, &plan).await.unwrap();

        assert_eq!(report.applied.len(), 1);
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(
            skipped_from_versions(&report),
            std::iter::once("0.30.0".to_string()).collect()
        );
    }

    /// A copy of the transitive `shared` moving from `from` onto `1.2.0`.
    fn shared_copy(from: &str) -> Change {
        Change {
            direct: false,
            ..change_from("shared", from, "1.2.0")
        }
    }

    /// Two copies of `shared` that cannot move in one resolve.
    fn exclusive_copies() -> (Plan, impl Fn(&[String]) -> bool + Send + Sync + 'static) {
        let plan = Plan {
            changes: vec![shared_copy("1.0.0"), shared_copy("1.1.0")],
            rewrite: RewriteMode::Auto,
            ..Plan::default()
        };
        let resolves = |names: &[String]| names.iter().filter(|name| *name == "shared").count() < 2;
        (plan, resolves)
    }

    /// Two copies converging on one target share it but not their identity: recovery that accepts
    /// one copy still reports the excluded one as held instead of hiding it behind the accepted
    /// copy's target.
    #[tokio::test]
    async fn an_excluded_copy_resurfaces_held_beside_its_accepted_sibling() -> eyre::Result<()> {
        let (plan, resolves) = exclusive_copies();
        let writer = MockWriter::new(resolves);
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();

        let report = apply_resilient(&writer, &project, &plan).await?;

        assert_eq!(report.applied, vec![shared_copy("1.0.0")]);
        assert_eq!(
            skipped_from_versions(&report),
            BTreeSet::from(["1.1.0".to_string()])
        );
        Ok(())
    }

    /// An excluded copy the accepted subset's replay moved onto its own target anyway is reported
    /// once, by the replay's applied row, with no hold contradicting that row.
    #[tokio::test]
    async fn an_excluded_copy_the_replay_landed_is_reported_once() -> eyre::Result<()> {
        let (plan, resolves) = exclusive_copies();
        let writer = MockWriter::new(resolves).landing_withheld();
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();

        let mutation = apply_resilient_full(&writer, &project, &plan).await?;

        assert_eq!(
            mutation.report.applied,
            vec![shared_copy("1.0.0"), shared_copy("1.1.0")]
        );
        assert!(
            mutation.report.skipped.is_empty(),
            "{:?}",
            mutation.report.skipped
        );
        assert!(mutation.rejected.is_empty());
        Ok(())
    }

    /// A retry subset withholds the prepared changes it leaves out, and a subset of that subset
    /// withholds them too, beside its own exclusions.
    #[tokio::test]
    async fn subsets_withhold_every_prepared_change_they_leave_out() -> eyre::Result<()> {
        let writer = MockWriter::new(|_| true);
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        std::fs::write(project.root.join("requirements.txt"), "original")?;
        let prepared =
            PreparedMutation::prepare(&writer, &project, &plan(&["a", "b", "c"])).await?;
        assert_eq!(prepared.withheld(), []);

        let subset = prepared.subset(vec![change("a"), change("b")])?;
        assert_eq!(subset.withheld(), [change("c")]);

        let nested = subset.subset(vec![change("a")])?;
        assert_eq!(nested.withheld(), [change("c"), change("b")]);
        Ok(())
    }

    /// A caller withholds changes it planned beside an operation, but never one the operation
    /// applies itself.
    #[tokio::test]
    async fn withholding_skips_a_change_the_operation_applies() -> eyre::Result<()> {
        let writer = MockWriter::new(|_| true);
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        std::fs::write(project.root.join("requirements.txt"), "original")?;
        let prepared = PreparedMutation::prepare(&writer, &project, &plan(&["a"])).await?;

        let observing = prepared.withholding(&[change("a"), change("b")]);

        assert_eq!(observing.withheld(), [change("b")]);
        assert_eq!(observing.plan().changes, [change("a")]);
        Ok(())
    }

    #[tokio::test]
    async fn earlier_resolving_half_is_not_displaced_by_a_later_conflicting_candidate() {
        // The left half (`a`, `b`) resolves together. The right half contains one candidate (`r`) that
        // is valid alone but conflicts with the accepted left half, plus one irreducible failure
        // (`bad`). A recovery scheduler that isolates `bad` before accepting the known-good left half
        // can wrongly keep `r` and hold both `a` and `b`; a real-workspace run surfaced exactly that
        // as many false `blocked` rows. The left half must keep priority so the larger satisfiable
        // subset lands.
        let writer = MockWriter::new(|names| {
            let contains_bad = names.iter().any(|name| name == "bad");
            let contains_r = names.iter().any(|name| name == "r");
            let contains_left = names.iter().any(|name| name == "a" || name == "b");
            !(contains_bad || contains_r && contains_left)
        });
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        let plan = plan(&["a", "b", "r", "bad"]);
        let report = apply_resilient(&writer, &project, &plan).await.unwrap();

        assert_eq!(
            names(&report.applied),
            ["a", "b"].into_iter().map(String::from).collect()
        );
        assert_eq!(
            skipped_names(&report),
            ["bad", "r"].into_iter().map(String::from).collect()
        );
    }

    #[tokio::test]
    async fn a_mutually_exclusive_pair_keeps_one_side() {
        // `x` and `y` cannot coexist (the resolve fails iff BOTH are present), but each is fine alone.
        // Recovery must keep one and hold the other — never block both.
        let writer = MockWriter::new(|names| {
            !(names.iter().any(|n| n == "x") && names.iter().any(|n| n == "y"))
        });
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        let plan = plan(&["a", "x", "b", "y", "c"]);
        let report = apply_resilient(&writer, &project, &plan).await.unwrap();

        // a, b, c always apply; exactly one of x/y is held.
        let applied = names(&report.applied);
        assert!(["a", "b", "c"].iter().all(|n| applied.contains(*n)));
        let held = skipped_names(&report);
        assert_eq!(
            held.len(),
            1,
            "exactly one of the conflicting pair is held: {held:?}"
        );
        assert!(held.contains("x") || held.contains("y"));
        // The committed set is satisfiable: it does not contain both x and y.
        assert!(!(applied.contains("x") && applied.contains("y")));
    }

    #[tokio::test]
    async fn everything_unsatisfiable_holds_all_and_applies_none() {
        let writer = MockWriter::new(|_| false);
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        let plan = plan(&["a", "b", "c"]);
        let report = apply_resilient(&writer, &project, &plan).await.unwrap();

        assert_eq!(report.applied, []);
        assert_eq!(skipped_names(&report), names(&plan.changes));
    }

    /// The restore that ends a recovery accepting nothing leaves the journal's preimage, which is
    /// the state the apply returns: an edit made right after that restore is someone else's, so a
    /// later restore refuses it as a conflict instead of writing over it.
    #[tokio::test]
    async fn an_edit_after_a_recovery_that_accepts_nothing_survives_a_later_restore()
    -> eyre::Result<()> {
        use tracing::instrument::WithSubscriber as _;
        use tracing_subscriber::prelude::*;

        /// Edits `path` as the second checked restore completes: the recovery restores before its
        /// one trial and again once that trial fails, which ends it with nothing accepted.
        struct EditAfterSecondRestore {
            path: camino::Utf8PathBuf,
            restores: AtomicUsize,
        }

        /// Whether an event is the trace record of a completed restore.
        struct RolledBack {
            seen: bool,
        }

        impl tracing::field::Visit for RolledBack {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                self.seen |=
                    field.name() == "trace_event" && value.contains(r#""kind":"rolled_back""#);
            }

            fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
        }

        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for EditAfterSecondRestore {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                let mut rolled_back = RolledBack { seen: false };
                event.record(&mut rolled_back);
                if rolled_back.seen && self.restores.fetch_add(1, Ordering::SeqCst) == 1 {
                    std::fs::write(&self.path, "edited").expect("write the concurrent edit");
                }
            }
        }

        let writer = MockWriter::new(|_| false);
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        let path = project.root.join("requirements.txt");
        std::fs::write(&path, "original")?;
        let plan = plan(&["a"]);
        let mutation = PreparedMutation::prepare(&writer, &project, &plan).await?;
        let edit = EditAfterSecondRestore {
            path: path.clone(),
            restores: AtomicUsize::new(0),
        };
        let applied = apply_resilient_with_observer(&writer, &mutation, &(), &project.root)
            .with_subscriber(tracing_subscriber::registry().with(edit))
            .await
            .map_err(ApplyFailure::into_core_error)?;
        assert_eq!(applied.report.applied, []);

        // The edit is not cooldown's, so the restore stops at it and leaves it byte for byte.
        let restored = mutation.journal().restore_if_unchanged(&applied.expected);
        std::assert_matches!(
            &restored,
            Err(CoreError::LockConflict(detail)) if detail.contains("changed independently")
        );
        assert_eq!(std::fs::read_to_string(&path)?, "edited");
        Ok(())
    }

    /// Drive `writer` (pre-configured with one injected fault) through `apply_resilient` and assert
    /// the error propagates verbatim in exactly one apply — no bisection.
    ///
    /// `apply` returns the injected fault before it consults the resolve oracle, so
    /// `apply_calls() == 1` proves recovery never ran.
    async fn assert_propagates_without_bisecting(
        writer: MockWriter,
        expected: impl Fn(&CoreError) -> bool,
    ) {
        let TempProject {
            directory: _directory,
            project,
        } = temp_project();
        let plan = plan(&["a", "b"]);
        let result = apply_resilient(&writer, &project, &plan).await;

        std::assert_matches!(&result, Err(err) if expected(err));
        assert_eq!(writer.apply_calls(), 1);
    }

    #[tokio::test]
    async fn a_spawn_failure_propagates_without_bisecting() {
        let mut writer = MockWriter::new(|_| true);
        writer.fault = Some(Fault::Spawn);
        assert_propagates_without_bisecting(writer, |err| {
            matches!(err, CoreError::ToolSpawn { .. })
        })
        .await;
    }

    #[tokio::test]
    async fn a_tool_environment_failure_propagates_without_bisecting() {
        let mut writer = MockWriter::new(|_| {
            panic!("environment failure should not consult the resolve oracle")
        });
        writer.fault = Some(Fault::Environment);
        assert_propagates_without_bisecting(writer, |err| {
            matches!(err, CoreError::Tool { stderr, .. } if stderr.contains("unable to open database file"))
        })
        .await;
    }

    #[tokio::test]
    async fn a_structured_local_failure_propagates_without_bisecting() {
        // A typed local fault (a read-only manifest surfacing as `CoreError::Filesystem`) is not a
        // resolver-graph decision, so it must propagate rather than be bisected into an all-held report.
        let mut writer =
            MockWriter::new(|_| panic!("a filesystem fault should not consult the resolve oracle"));
        writer.fault = Some(Fault::Filesystem);
        assert_propagates_without_bisecting(
            writer,
            |err| matches!(err, CoreError::Filesystem(detail) if detail.contains("read-only")),
        )
        .await;
    }
}
