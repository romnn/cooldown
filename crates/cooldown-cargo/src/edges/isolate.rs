//! Verifies correction batches and isolates a deterministic safe subset within a fixed Cargo
//! budget.
//! Partition and singleton probes improve coverage without claiming optimality.

use super::transaction::SpeculativeLockTransaction;
use super::{
    EdgeRewrite, GuardedRewrites, LockEdgeView, RejectedRewrite, guard_rewrites, rewrite_lock_text,
};
use crate::cargocmd::{ResolvedGraph, seed_resolver_rejection};
use crate::locked_reads::LockedReader;
use crate::lockfile::CargoLock;
use camino::Utf8Path;
use cooldown_core::{ApplyObserver, CoreError, EdgeReason, Project, ProjectMutationState, Result};
use std::collections::{BTreeSet, VecDeque};

/// Bounds the candidates Cargo validates after the initial all-rewrites candidate fails.
const MAX_ISOLATION_PROBES: usize = 64;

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

/// Has Cargo judge corrected locks of one project.
#[derive(Clone, Copy)]
pub(super) struct Verifier<'a> {
    pub(super) reader: LockedReader<'a>,
    pub(super) project: &'a Project,
    pub(super) observer: Option<&'a dyn ApplyObserver>,
}

impl Verifier<'_> {
    /// Accepts the staged `candidate` and returns the lock it became with its graph, or takes it
    /// back and returns `None` when Cargo does not accept it.
    ///
    /// A binding decides which features the package it names has, and so which entries Cargo lists
    /// there.
    /// Where that leaves the candidate stale, Cargo completes it, from the packages it has.
    async fn verify(
        &self,
        transaction: &mut SpeculativeLockTransaction<'_>,
        candidate: String,
    ) -> Result<Option<(String, ResolvedGraph)>> {
        self.notify();
        match self.reader.graph(self.project).await {
            Ok(graph) => {
                transaction.accept()?;
                return Ok(Some((candidate, graph)));
            }
            Err(CoreError::StaleLock(_)) => {}
            Err(error) => return Err(error),
        }
        self.notify();
        let Project {
            root,
            generated_members,
            ..
        } = self.project;
        let resolved = transaction
            .resolve(self.reader.cargo.metadata(root, generated_members))
            .await?;
        let graph = match resolved {
            Ok(graph) => graph,
            Err(error) if seed_resolver_rejection(&error) => {
                transaction.reject()?;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let completed = transaction.staged()?.to_owned();
        if !CargoLock::parse(&completed)?.only_completes(&CargoLock::parse(&candidate)?) {
            transaction.reject()?;
            return Ok(None);
        }
        transaction.accept()?;
        Ok(Some((completed, graph)))
    }

    fn notify(&self) {
        if let Some(observer) = self.observer {
            observer.resolver_started(None);
        }
    }
}

pub(super) async fn apply_rewrites(
    verifier: Verifier<'_>,
    owned: &mut ProjectMutationState,
    lock_path: &Utf8Path,
    resolver_text: &str,
    guarded: &mut GuardedRewrites,
) -> Result<RewriteApplication> {
    if guarded.accepted.is_empty() {
        return Ok(RewriteApplication {
            committed: CommittedRewrites::Unchanged,
        });
    }
    let Some(rewritten) = rewrite_lock_text(resolver_text, &guarded.accepted) else {
        reject_all(guarded, &EdgeReason::TextMismatch);
        return Ok(RewriteApplication {
            committed: CommittedRewrites::Unchanged,
        });
    };
    let mut transaction =
        SpeculativeLockTransaction::begin(owned, lock_path, resolver_text, &rewritten)?;
    let result = apply_transaction(
        verifier,
        resolver_text,
        guarded,
        rewritten,
        &mut transaction,
    )
    .await;
    match result {
        Ok(application) => Ok(application),
        Err(error) => rollback_after_error(&mut transaction, error),
    }
}

async fn apply_transaction(
    verifier: Verifier<'_>,
    resolver_text: &str,
    guarded: &mut GuardedRewrites,
    rewritten: String,
    transaction: &mut SpeculativeLockTransaction<'_>,
) -> Result<RewriteApplication> {
    let mut committed = match verifier.verify(transaction, rewritten).await? {
        Some((lock_text, graph)) => CommittedRewrites::Changed {
            corrected: std::mem::take(&mut guarded.accepted),
            lock_text,
            graph: Box::new(graph),
        },
        // A lock cargo will not accept is this candidate's verdict, not a run failure: fall back
        // to isolating the rewrites one at a time.
        None => isolate_rewrites(verifier, resolver_text, guarded, transaction).await?,
    };
    if let CommittedRewrites::Changed {
        corrected,
        lock_text,
        ..
    } = &mut committed
    {
        let lock = CargoLock::parse(lock_text)?;
        let edges = lock.edges();
        // A corrected binding can switch off the feature that another corrected one came with.
        corrected.retain(|rewrite| {
            edges
                .iter()
                .any(|edge| edge.binds(&rewrite.dependent, &rewrite.dependency, &rewrite.to))
        });
    }
    transaction.commit()?;
    Ok(RewriteApplication { committed })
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
    verifier: Verifier<'_>,
    resolver_text: &str,
    guarded: &mut GuardedRewrites,
    transaction: &mut SpeculativeLockTransaction<'_>,
) -> Result<CommittedRewrites> {
    let mut corrected = Vec::new();
    let mut current_text = resolver_text.to_string();
    let mut verified_graph: Option<Box<ResolvedGraph>> = None;
    let mut isolation_probes = MAX_ISOLATION_PROBES;

    let mut components: VecDeque<_> =
        super::rewrite::rewrite_components(std::mem::take(&mut guarded.accepted)).into();
    while let Some(component) = components.pop_front() {
        match try_isolation_candidate(
            verifier,
            transaction,
            &current_text,
            &component,
            &mut isolation_probes,
        )
        .await?
        {
            IsolationCandidate::Verified(candidate_text, graph) => {
                corrected.extend(component);
                current_text = candidate_text;
                verified_graph = Some(graph);
            }
            IsolationCandidate::Rejected(reason) if component.len() > 1 => {
                match verified_subset(
                    verifier,
                    transaction,
                    &current_text,
                    &component,
                    &mut isolation_probes,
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
                            reject(guarded, rewrite, EdgeReason::IsolationBudgetExhausted);
                        }
                    }
                    SubsetSearch::Rejected => {
                        for rewrite in component {
                            reject(guarded, rewrite, reason.clone());
                        }
                    }
                }
            }
            IsolationCandidate::Rejected(reason) => {
                for rewrite in component {
                    reject(guarded, rewrite, reason.clone());
                }
            }
            IsolationCandidate::Exhausted => {
                for rewrite in component {
                    reject(guarded, rewrite, EdgeReason::IsolationBudgetExhausted);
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
    Rejected(EdgeReason),
    Exhausted,
}

async fn verified_subset(
    verifier: Verifier<'_>,
    transaction: &mut SpeculativeLockTransaction<'_>,
    current_text: &str,
    component: &[EdgeRewrite],
    probes_remaining: &mut usize,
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
            verifier,
            transaction,
            current_text,
            &accepted,
            probes_remaining,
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
    verifier: Verifier<'_>,
    transaction: &mut SpeculativeLockTransaction<'_>,
    current_text: &str,
    rewrites: &[EdgeRewrite],
    probes_remaining: &mut usize,
) -> Result<IsolationCandidate> {
    if *probes_remaining == 0 {
        return Ok(IsolationCandidate::Exhausted);
    }
    *probes_remaining -= 1;
    let Some(candidate) = rewrite_lock_text(current_text, rewrites) else {
        return Ok(IsolationCandidate::Rejected(EdgeReason::TextMismatch));
    };
    transaction.stage(&candidate)?;
    Ok(match verifier.verify(transaction, candidate).await? {
        Some((lock_text, graph)) => IsolationCandidate::Verified(lock_text, Box::new(graph)),
        None => IsolationCandidate::Rejected(EdgeReason::VerificationFailed),
    })
}

fn reject(guarded: &mut GuardedRewrites, rewrite: EdgeRewrite, reason: EdgeReason) {
    guarded.rejected.push(RejectedRewrite { rewrite, reason });
}

fn reject_all(guarded: &mut GuardedRewrites, reason: &EdgeReason) {
    for rewrite in guarded.accepted.drain(..) {
        guarded.rejected.push(RejectedRewrite {
            rewrite,
            reason: reason.clone(),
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
    use cooldown_core::ToolId;
    use indoc::indoc;

    const MANIFEST: &str = indoc! {r#"
        [package]
        name = "app"
    "#};
    const EDITED_MANIFEST: &str = indoc! {r#"
        [package]
        name = "app"
        # edited
    "#};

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

    /// A manifest someone saves while Cargo completes a candidate is a conflict, and the lock that
    /// Cargo wrote is taken back all the same.
    #[tokio::test]
    async fn a_completed_candidate_is_rolled_back_past_a_manifest_edit() -> eyre::Result<()> {
        let (_directory, project, lock_path, mut owned) = transaction_fixture()?;
        let manifest = project.root.join("Cargo.toml");
        let mut transaction =
            SpeculativeLockTransaction::begin(&mut owned, &lock_path, "resolver", "candidate")?;
        let resolved = transaction
            .resolve(async {
                std::fs::write(&lock_path, "completed")?;
                std::fs::write(&manifest, EDITED_MANIFEST)?;
                Ok(())
            })
            .await;
        std::assert_matches!(resolved, Err(CoreError::LockConflict(_)));
        assert_eq!(transaction.staged()?, "completed");

        transaction.rollback()?;
        assert_eq!(std::fs::read_to_string(&lock_path)?, "resolver");
        assert_eq!(std::fs::read_to_string(&manifest)?, EDITED_MANIFEST);
        Ok(())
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
            EdgeReason::IsolationBudgetExhausted,
        );

        assert_eq!(
            guarded.rejected[0].reason,
            EdgeReason::IsolationBudgetExhausted
        );
    }
}
