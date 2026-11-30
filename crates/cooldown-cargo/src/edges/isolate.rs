//! Verifies correction batches and isolates a deterministic safe subset within a fixed Cargo
//! budget.
//! Partition and singleton probes improve coverage without claiming optimality.

use super::transaction::SpeculativeLockTransaction;
use super::{
    EdgeRewrite, GuardedRewrites, LockEdgeView, RejectedRewrite, guard_rewrites, rewrite_lock_text,
};
use crate::cargocmd::ResolvedGraph;
use crate::locked_reads::LockedReader;
use crate::lockfile::CargoLock;
use camino::Utf8Path;
use cooldown_core::{ApplyObserver, Project, ProjectMutationState, Result};
use std::collections::{BTreeSet, VecDeque};

/// Bounds every Cargo validation spawned after the initial all-rewrites candidate fails.
const MAX_ISOLATION_PROBES: usize = 64;
const ISOLATION_BUDGET_REASON: &str =
    "the correction isolation budget was exhausted before cargo could validate this edge";

pub(super) enum CommittedRewrites {
    Unchanged,
    Changed {
        corrected: Vec<EdgeRewrite>,
        lock_text: String,
        graph: Box<ResolvedGraph>,
    },
}

pub(super) struct RewriteApplication {
    pub(super) committed: CommittedRewrites,
}

#[derive(Clone, Copy)]
enum CandidateFailure {
    TextMismatch,
    Verification,
}

pub(super) async fn apply_rewrites(
    reader: LockedReader<'_>,
    project: &Project,
    owned: &mut ProjectMutationState,
    lock_path: &Utf8Path,
    resolver_text: &str,
    guarded: &mut GuardedRewrites,
    observer: Option<&dyn ApplyObserver>,
) -> Result<RewriteApplication> {
    if guarded.accepted.is_empty() {
        return Ok(RewriteApplication {
            committed: CommittedRewrites::Unchanged,
        });
    }
    let Some(rewritten) = rewrite_lock_text(resolver_text, &guarded.accepted) else {
        reject_all(
            guarded,
            "the lock text did not match the parsed entry; correction skipped",
        );
        return Ok(RewriteApplication {
            committed: CommittedRewrites::Unchanged,
        });
    };
    let mut transaction =
        SpeculativeLockTransaction::begin(owned, lock_path, resolver_text, &rewritten)?;
    let result = apply_transaction(
        reader,
        project,
        resolver_text,
        guarded,
        rewritten,
        &mut transaction,
        observer,
    )
    .await;
    match result {
        Ok(application) => Ok(application),
        Err(error) => rollback_after_error(&mut transaction, error),
    }
}

async fn apply_transaction(
    reader: LockedReader<'_>,
    project: &Project,
    resolver_text: &str,
    guarded: &mut GuardedRewrites,
    rewritten: String,
    transaction: &mut SpeculativeLockTransaction<'_>,
    observer: Option<&dyn ApplyObserver>,
) -> Result<RewriteApplication> {
    if let Some(observer) = observer {
        observer.resolver_started(None);
    }
    match reader.graph(project).await {
        Ok(graph) => {
            transaction.accept()?;
            transaction.commit()?;
            Ok(RewriteApplication {
                committed: CommittedRewrites::Changed {
                    corrected: std::mem::take(&mut guarded.accepted),
                    lock_text: rewritten,
                    graph: Box::new(graph),
                },
            })
        }
        // A lock cargo will not accept is this candidate's verdict, not a run failure: fall back
        // to isolating the rewrites one at a time.
        Err(cooldown_core::CoreError::StaleLock(_)) => {
            transaction.reject()?;
            let committed = isolate_rewrites(
                reader,
                project,
                resolver_text,
                guarded,
                transaction,
                observer,
            )
            .await?;
            transaction.commit()?;
            Ok(RewriteApplication { committed })
        }
        Err(error) => Err(error),
    }
}

fn rollback_after_error<T>(
    transaction: &mut SpeculativeLockTransaction<'_>,
    error: cooldown_core::CoreError,
) -> Result<T> {
    match transaction.rollback() {
        Ok(()) => Err(released_failure(error)),
        Err(rollback) => Err(cooldown_core::CoreError::Filesystem(format!(
            "edge correction failed: {error}; restoring the disposable trial also failed: {rollback}; the source project was not modified"
        ))),
    }
}

fn released_failure(error: cooldown_core::CoreError) -> cooldown_core::CoreError {
    match error {
        cooldown_core::CoreError::LockConflict(_)
        | cooldown_core::CoreError::LockUnreadable(_)
        | cooldown_core::CoreError::PendingRecovery(_) => cooldown_core::CoreError::Filesystem(
            format!("edge correction failed after its transaction rolled back cleanly: {error}"),
        ),
        error => error,
    }
}

async fn isolate_rewrites(
    reader: LockedReader<'_>,
    project: &Project,
    resolver_text: &str,
    guarded: &mut GuardedRewrites,
    transaction: &mut SpeculativeLockTransaction<'_>,
    observer: Option<&dyn ApplyObserver>,
) -> Result<CommittedRewrites> {
    let mut corrected = Vec::new();
    let mut current_text = resolver_text.to_string();
    let mut verified_graph: Option<Box<ResolvedGraph>> = None;
    let mut isolation_probes = MAX_ISOLATION_PROBES;

    let mut components: VecDeque<_> =
        super::rewrite::rewrite_components(std::mem::take(&mut guarded.accepted)).into();
    while let Some(component) = components.pop_front() {
        match try_isolation_candidate(
            reader,
            project,
            transaction,
            &current_text,
            &component,
            &mut isolation_probes,
            observer,
        )
        .await?
        {
            IsolationCandidate::Verified(candidate_text, graph) => {
                corrected.extend(component);
                current_text = candidate_text;
                verified_graph = Some(graph);
            }
            IsolationCandidate::Rejected(failure) if component.len() > 1 => {
                match verified_subset(
                    reader,
                    project,
                    transaction,
                    &current_text,
                    &component,
                    &mut isolation_probes,
                    observer,
                )
                .await?
                {
                    SubsetSearch::Verified(subset) => {
                        let VerifiedSubset {
                            accepted,
                            remainder,
                            lock_text,
                            graph,
                        } = *subset;
                        corrected.extend(accepted);
                        current_text = lock_text;
                        verified_graph = Some(graph);
                        let mut remainder = super::rewrite::rewrite_components(remainder);
                        remainder.reverse();
                        for component in remainder {
                            components.push_front(component);
                        }
                    }
                    SubsetSearch::Exhausted => {
                        for rewrite in component {
                            reject(guarded, rewrite, ISOLATION_BUDGET_REASON);
                        }
                    }
                    SubsetSearch::Rejected => {
                        for rewrite in component {
                            reject(guarded, rewrite, failure_reason(failure));
                        }
                    }
                }
            }
            IsolationCandidate::Rejected(failure) => {
                for rewrite in component {
                    reject(guarded, rewrite, failure_reason(failure));
                }
            }
            IsolationCandidate::Exhausted => {
                for rewrite in component {
                    reject(guarded, rewrite, ISOLATION_BUDGET_REASON);
                }
            }
        }
    }
    match verified_graph {
        Some(graph) => Ok(CommittedRewrites::Changed {
            corrected,
            lock_text: current_text,
            graph,
        }),
        None => Ok(CommittedRewrites::Unchanged),
    }
}

struct VerifiedSubset {
    accepted: Vec<EdgeRewrite>,
    remainder: Vec<EdgeRewrite>,
    lock_text: String,
    graph: Box<ResolvedGraph>,
}

enum SubsetSearch {
    Verified(Box<VerifiedSubset>),
    Exhausted,
    Rejected,
}

enum IsolationCandidate {
    Verified(String, Box<ResolvedGraph>),
    Rejected(CandidateFailure),
    Exhausted,
}

async fn verified_subset(
    reader: LockedReader<'_>,
    project: &Project,
    transaction: &mut SpeculativeLockTransaction<'_>,
    current_text: &str,
    component: &[EdgeRewrite],
    probes_remaining: &mut usize,
    observer: Option<&dyn ApplyObserver>,
) -> Result<SubsetSearch> {
    let view = LockEdgeView::from_lock(&CargoLock::parse(current_text)?);
    let units = balanced_retry_units(&view, component);
    for unit_indices in partition_subsets(units.len()) {
        let accepted: Vec<_> = unit_indices
            .iter()
            .filter_map(|index| units.get(*index))
            .flatten()
            .cloned()
            .collect();
        if !guard_rewrites(&view, accepted.clone()).rejected.is_empty() {
            continue;
        }
        match try_isolation_candidate(
            reader,
            project,
            transaction,
            current_text,
            &accepted,
            probes_remaining,
            observer,
        )
        .await?
        {
            IsolationCandidate::Verified(lock_text, graph) => {
                let selected: BTreeSet<_> = accepted
                    .iter()
                    .map(|rewrite| (rewrite.dependent.clone(), rewrite.dependency.clone()))
                    .collect();
                let remainder = component
                    .iter()
                    .filter(|rewrite| {
                        !selected.contains(&(rewrite.dependent.clone(), rewrite.dependency.clone()))
                    })
                    .cloned()
                    .collect();
                return Ok(SubsetSearch::Verified(Box::new(VerifiedSubset {
                    accepted,
                    remainder,
                    lock_text,
                    graph,
                })));
            }
            IsolationCandidate::Rejected(_) => {}
            IsolationCandidate::Exhausted => return Ok(SubsetSearch::Exhausted),
        }
    }
    Ok(SubsetSearch::Rejected)
}

fn balanced_retry_units(view: &LockEdgeView, component: &[EdgeRewrite]) -> Vec<Vec<EdgeRewrite>> {
    let mut remaining = component.to_vec();
    let mut units = Vec::new();
    while !remaining.is_empty() {
        let mut unit = vec![remaining.remove(0)];
        loop {
            let rejected = guard_rewrites(view, unit.clone()).rejected;
            if rejected.is_empty() {
                break;
            }
            let mut added = false;
            for rejected in rejected {
                if let Some(position) = remaining.iter().position(|candidate| {
                    candidate.dependency == rejected.rewrite.dependency
                        && candidate.to == rejected.rewrite.from
                }) {
                    unit.push(remaining.remove(position));
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        units.push(unit);
    }
    units
}

fn partition_subsets(size: usize) -> Vec<Vec<usize>> {
    let mut pending = VecDeque::from([(0..size).collect::<Vec<_>>()]);
    let mut subsets = Vec::new();
    while let Some(parent) = pending.pop_front() {
        if parent.len() <= 1 {
            continue;
        }
        let (left, right) = parent.split_at(parent.len() / 2);
        let left = left.to_vec();
        let right = right.to_vec();
        subsets.push(left.clone());
        subsets.push(right.clone());
        if left.len() > 1 {
            pending.push_back(left);
        }
        if right.len() > 1 {
            pending.push_back(right);
        }
    }
    subsets
}

async fn try_isolation_candidate(
    reader: LockedReader<'_>,
    project: &Project,
    transaction: &mut SpeculativeLockTransaction<'_>,
    current_text: &str,
    rewrites: &[EdgeRewrite],
    probes_remaining: &mut usize,
    observer: Option<&dyn ApplyObserver>,
) -> Result<IsolationCandidate> {
    if *probes_remaining == 0 {
        return Ok(IsolationCandidate::Exhausted);
    }
    *probes_remaining -= 1;
    Ok(
        match try_candidate(
            reader,
            project,
            transaction,
            current_text,
            rewrites,
            observer,
        )
        .await?
        {
            Ok((lock_text, graph)) => IsolationCandidate::Verified(lock_text, Box::new(graph)),
            Err(failure) => IsolationCandidate::Rejected(failure),
        },
    )
}

async fn try_candidate(
    reader: LockedReader<'_>,
    project: &Project,
    transaction: &mut SpeculativeLockTransaction<'_>,
    current_text: &str,
    rewrites: &[EdgeRewrite],
    observer: Option<&dyn ApplyObserver>,
) -> Result<Result<(String, ResolvedGraph), CandidateFailure>> {
    let Some(candidate_text) = rewrite_lock_text(current_text, rewrites) else {
        return Ok(Err(CandidateFailure::TextMismatch));
    };
    transaction.stage(&candidate_text)?;
    if let Some(observer) = observer {
        observer.resolver_started(None);
    }
    match reader.graph(project).await {
        Ok(graph) => {
            transaction.accept()?;
            Ok(Ok((candidate_text, graph)))
        }
        // The staged lock is one cargo refuses: the candidate failed verification, which the
        // caller reports as such rather than failing the run.
        Err(cooldown_core::CoreError::StaleLock(_)) => {
            transaction.reject()?;
            Ok(Err(CandidateFailure::Verification))
        }
        Err(error) => {
            transaction.reject()?;
            Err(error)
        }
    }
}

fn failure_reason(failure: CandidateFailure) -> &'static str {
    match failure {
        CandidateFailure::TextMismatch => {
            "the lock text did not match the parsed entry; correction skipped"
        }
        CandidateFailure::Verification => {
            "the corrected lock failed cargo's --locked verification; kept the resolver's binding"
        }
    }
}

fn reject(guarded: &mut GuardedRewrites, rewrite: EdgeRewrite, reason: &str) {
    guarded.rejected.push(RejectedRewrite {
        rewrite,
        reason: reason.to_string(),
    });
}

fn reject_all(guarded: &mut GuardedRewrites, reason: &str) {
    for rewrite in guarded.accepted.drain(..) {
        guarded.rejected.push(RejectedRewrite {
            rewrite,
            reason: reason.to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{path_key, view};
    use super::*;
    use crate::lockfile::LockPackageId;
    use camino::Utf8PathBuf;
    use color_eyre::eyre;
    use cooldown_core::{CoreError, ToolId};
    use indoc::indoc;

    const MANIFEST: &str = "[package]\nname = \"app\"\n";
    const EDITED_MANIFEST: &str = "[package]\nname = \"app\"\n# edited\n";

    fn transaction_fixture() -> eyre::Result<(
        tempfile::TempDir,
        Project,
        Utf8PathBuf,
        ProjectMutationState,
    )> {
        let directory = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf())
            .map_err(|path| eyre::eyre!("non-UTF-8 temporary path: {path:?}"))?;
        let lock_path = root.join("Cargo.lock");
        std::fs::write(&lock_path, b"resolver")?;
        std::fs::write(root.join("Cargo.toml"), MANIFEST)?;
        let project = Project {
            root: root.clone(),
            kind: ToolId("cargo"),
            manifest: root.join("Cargo.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let journal = cooldown_core::ProjectMutationJournal::capture(
            &root,
            [
                camino::Utf8Path::new("Cargo.lock"),
                camino::Utf8Path::new("Cargo.toml"),
            ],
        )?;
        let owned = journal.state_for(&journal)?;
        Ok((directory, project, lock_path, owned))
    }

    /// A manifest someone saves while Cargo verifies a candidate stays theirs, and the rejected
    /// candidate, still cooldown's own, is taken back off the lock all the same.
    #[test]
    fn a_rejected_candidate_is_taken_back_past_a_manifest_edit() -> eyre::Result<()> {
        let (_directory, project, lock_path, mut owned) = transaction_fixture()?;
        let mut transaction =
            SpeculativeLockTransaction::begin(&mut owned, &lock_path, "resolver", "candidate")?;
        std::fs::write(project.root.join("Cargo.toml"), EDITED_MANIFEST)?;

        transaction.reject()?;
        transaction.commit()?;

        // The lock is back at the resolver's, while the manifest keeps the edit, which the state
        // still does not expect, so a later rollback leaves it alone.
        assert_eq!(std::fs::read_to_string(&lock_path)?, "resolver");
        assert_eq!(
            std::fs::read_to_string(project.root.join("Cargo.toml"))?,
            EDITED_MANIFEST
        );
        assert_eq!(
            owned
                .file(camino::Utf8Path::new("Cargo.toml"))
                .and_then(cooldown_core::ProjectMutationFile::contents),
            Some(MANIFEST.as_bytes())
        );
        Ok(())
    }

    /// A rollback after a failure takes the candidate back past a manifest edit too.
    #[test]
    fn a_rollback_takes_the_candidate_back_past_a_manifest_edit() -> eyre::Result<()> {
        let (_directory, project, lock_path, mut owned) = transaction_fixture()?;
        let mut transaction =
            SpeculativeLockTransaction::begin(&mut owned, &lock_path, "resolver", "candidate")?;
        std::fs::write(project.root.join("Cargo.toml"), EDITED_MANIFEST)?;

        transaction.rollback()?;

        assert_eq!(std::fs::read_to_string(&lock_path)?, "resolver");
        assert_eq!(
            std::fs::read_to_string(project.root.join("Cargo.toml"))?,
            EDITED_MANIFEST
        );
        Ok(())
    }

    #[test]
    fn inner_failure_rolls_back_before_releasing_ownership() -> eyre::Result<()> {
        let (_directory, project, lock_path, mut owned) = transaction_fixture()?;
        let mut transaction =
            SpeculativeLockTransaction::begin(&mut owned, &lock_path, "resolver", "candidate")?;

        let result: cooldown_core::Result<()> = rollback_after_error(
            &mut transaction,
            CoreError::Filesystem("injected inner failure".to_string()),
        );
        let error = result
            .err()
            .ok_or_else(|| eyre::eyre!("inner failure unexpectedly succeeded"))?;

        std::assert_matches!(error, CoreError::Filesystem(_));
        assert_eq!(std::fs::read_to_string(&lock_path)?, "resolver");
        assert!(
            !project
                .root
                .join(crate::publication::RECOVERY_MARKER)
                .exists()
        );
        Ok(())
    }

    #[test]
    fn failed_inner_rollback_discards_the_disposable_trial() -> eyre::Result<()> {
        let (_directory, project, lock_path, mut owned) = transaction_fixture()?;
        let mut transaction =
            SpeculativeLockTransaction::begin(&mut owned, &lock_path, "resolver", "candidate")?;
        std::fs::write(&lock_path, b"external")?;

        let result: cooldown_core::Result<()> = rollback_after_error(
            &mut transaction,
            CoreError::Filesystem("injected inner failure".to_string()),
        );
        let error = result
            .err()
            .ok_or_else(|| eyre::eyre!("inner failure unexpectedly succeeded"))?;

        std::assert_matches!(error, CoreError::Filesystem(_));
        assert!(
            error
                .to_string()
                .contains("source project was not modified")
        );
        assert_eq!(std::fs::read_to_string(&lock_path)?, "external");
        assert!(
            !project
                .root
                .join(crate::publication::RECOVERY_MARKER)
                .exists()
        );
        Ok(())
    }

    #[test]
    fn clean_inner_rollback_reclassifies_lock_errors() {
        let error = released_failure(CoreError::LockConflict(
            "injected inner state conflict".to_string(),
        ));

        std::assert_matches!(error, CoreError::Filesystem(_));
    }

    #[test]
    fn partition_isolation_tries_large_groups_before_singletons() {
        let subsets = partition_subsets(5);

        assert_eq!(&subsets[..2], &[vec![0, 1], vec![2, 3, 4]]);
        let first_singleton = subsets
            .iter()
            .position(|subset| subset.len() == 1)
            .unwrap_or(usize::MAX);
        assert!(first_singleton >= 2);
    }

    #[test]
    fn balanced_retry_units_keep_reciprocal_swaps_atomic() {
        let lock = indoc! {r#"
            version = 4

            [[package]]
            name = "consumer-a"
            version = "1.0.0"
            dependencies = ["dep 1.0.0"]

            [[package]]
            name = "consumer-b"
            version = "1.0.0"
            dependencies = ["dep 2.0.0"]

            [[package]]
            name = "dep"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "dep"
            version = "2.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"
        "#};
        let rewrites = vec![
            EdgeRewrite {
                dependent: path_key("consumer-a", "1.0.0"),
                dependency: "dep".to_string(),
                from: "1.0.0".to_string(),
                to: "2.0.0".to_string(),
            },
            EdgeRewrite {
                dependent: path_key("consumer-b", "1.0.0"),
                dependency: "dep".to_string(),
                from: "2.0.0".to_string(),
                to: "1.0.0".to_string(),
            },
        ];

        let units = balanced_retry_units(&view(lock), &rewrites);

        assert_eq!(units, vec![rewrites]);
    }

    #[test]
    fn isolation_budget_reason_is_distinct_from_cargo_rejection() {
        let mut guarded = GuardedRewrites {
            accepted: Vec::new(),
            rejected: Vec::new(),
        };
        reject(
            &mut guarded,
            EdgeRewrite {
                dependent: LockPackageId::new("consumer", "1.0.0", None::<String>),
                dependency: "dep".to_string(),
                from: "1.0.0".to_string(),
                to: "2.0.0".to_string(),
            },
            ISOLATION_BUDGET_REASON,
        );

        assert_eq!(guarded.rejected[0].reason, ISOLATION_BUDGET_REASON);
    }
}
