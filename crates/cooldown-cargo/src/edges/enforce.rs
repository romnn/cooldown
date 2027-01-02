//! Proposes, guards, verifies, commits, and reports edge-policy outcomes.

use super::isolate::{CommittedRewrites, Verifier, apply_rewrites};
use super::observe::observe_bindings;
use super::{BindingChange, EdgeRewrite, LockEdgeView, RequirementIndex, guard_rewrites};
use crate::CARGO_ID;
use crate::cargocmd::{CRATES_IO_SOURCE, ResolvedGraph};
use crate::locked_reads::LockedReader;
use crate::lockfile::{CargoLock, LockEdge};
use cooldown_core::{
    ApplyObserver, EdgeBindingAction, EdgePolicy, EdgeReason, EdgeRebind, PackageId, Project,
    ProjectMutationState, Result, Version,
};
use std::collections::{BTreeMap, BTreeSet};

/// The reported binding outcomes and the graph that describes the committed lock.
pub(crate) struct EnforcementResult {
    pub(crate) rebinds: Vec<EdgeRebind>,
    pub(crate) graph: Option<ResolvedGraph>,
    /// A binding change between the baseline and the enforced lock could not be verified.
    pub(crate) unverifiable: bool,
}

#[derive(Debug)]
enum BindingOutcome {
    Corrected {
        rewrite: EdgeRewrite,
        action: EdgeBindingAction,
    },
    Withheld {
        rewrite: EdgeRewrite,
        reason: EdgeReason,
    },
    /// A withheld correction whose edge binding demonstrably moved baseline → final: one row
    /// carrying the real bindings, with the failed attempt in the reason. Splitting it into a
    /// `Withheld` proposal row plus an observation row reported the same decision twice, with the
    /// proposal's To naming a version the final lock does not contain.
    HeldObserved {
        change: BindingChange,
        reason: EdgeReason,
    },
    ObservedAllowed(BindingChange),
    Unaddressable {
        change: BindingChange,
        reason: EdgeReason,
    },
}

/// Enforces `policy` over the resolver-produced lock and reports every committed or limited move.
///
/// Every lock the correction installs or puts back is a checked write through `owned`.
/// Cargo verifies each candidate with a locked read, and completes one whose bindings need other
/// entries.
#[expect(
    clippy::too_many_arguments,
    reason = "the correction's read-only inputs come from two callers with different contexts, \
              beside the mutation state its writes are checked against"
)]
pub(crate) async fn enforce(
    reader: LockedReader<'_>,
    project: &Project,
    owned: &mut ProjectMutationState,
    policy: EdgePolicy,
    before: Option<&CargoLock>,
    graph: Option<ResolvedGraph>,
    generated: &[super::LockPackageId],
    observer: Option<&dyn ApplyObserver>,
) -> Result<EnforcementResult> {
    let lock_path = project.root.join("Cargo.lock");
    let resolver_text = std::fs::read_to_string(&lock_path)?;
    let resolver_lock = CargoLock::parse(&resolver_text)?;
    let resolver_view = LockEdgeView::from_lock(&resolver_lock);
    let before_view = before.map(LockEdgeView::from_lock);

    let proposed = match (policy, graph.as_ref()) {
        // Without metadata there are no declared requirements to validate a rewrite against.
        (EdgePolicy::None, _) | (_, None) => Vec::new(),
        (EdgePolicy::Preserve, Some(graph)) => before_view
            .as_ref()
            .map(|before_view| {
                super::preserve::restorations(
                    before_view,
                    &resolver_view,
                    &RequirementIndex::new(graph),
                )
            })
            .unwrap_or_default(),
        (EdgePolicy::Canonicalize, Some(graph)) => {
            super::canonicalize::rebindings(&resolver_view, &RequirementIndex::new(graph))
        }
    };
    let mut guarded = guard_rewrites(&resolver_view, proposed);
    let verifier = Verifier {
        reader,
        project,
        observer,
    };
    let application =
        apply_rewrites(verifier, owned, &lock_path, &resolver_text, &mut guarded).await?;

    let (corrected, final_text, verified_graph) = match application.committed {
        CommittedRewrites::Unchanged => (Vec::new(), None, None),
        CommittedRewrites::Changed {
            corrected,
            lock_text,
            graph,
        } => (corrected, Some(lock_text), Some(*graph)),
    };
    let graph = verified_graph.or(graph);
    let corrected_action = match policy {
        EdgePolicy::Preserve => EdgeBindingAction::Restored,
        EdgePolicy::Canonicalize => EdgeBindingAction::Canonicalized,
        EdgePolicy::None => EdgeBindingAction::Rebound,
    };
    let mut outcomes: Vec<BindingOutcome> = corrected
        .into_iter()
        .map(|rewrite| BindingOutcome::Corrected {
            rewrite,
            action: corrected_action,
        })
        .collect();
    let mut withheld_by_key: BTreeMap<(super::LockPackageId, String), (EdgeRewrite, EdgeReason)> =
        guarded
            .rejected
            .iter()
            .map(|rejected| {
                (
                    (
                        rejected.rewrite.dependent.clone(),
                        rejected.rewrite.dependency.clone(),
                    ),
                    (rejected.rewrite.clone(), rejected.reason.clone()),
                )
            })
            .collect();

    let mut unverifiable = false;
    if let Some(before_view) = &before_view {
        let final_view = match final_text {
            Some(final_text) => LockEdgeView::from_lock(&CargoLock::parse(&final_text)?),
            None => resolver_view,
        };
        let covered: BTreeSet<_> = outcomes.iter().filter_map(outcome_edge_key).collect();
        let requirements = graph.as_ref().map(RequirementIndex::new);
        let observation = observe_bindings(before_view, &final_view);
        unverifiable = observation.unverifiable;
        let residuals = residual_outcomes(
            policy,
            observation.changes,
            &final_view,
            &covered,
            requirements.as_ref(),
        );
        merge_residuals_with_withheld(&mut outcomes, residuals, &mut withheld_by_key);
    }
    // Withheld corrections whose binding shows no residual change (or with no baseline to compare
    // against) keep the proposal presentation: attempted target in To, applied=false.
    outcomes.extend(
        withheld_by_key
            .into_values()
            .map(|(rewrite, reason)| BindingOutcome::Withheld { rewrite, reason }),
    );

    let mut rebinds: Vec<EdgeRebind> = outcomes.into_iter().map(outcome_row).collect();
    drop_generated_follows(&mut rebinds, generated);
    Ok(EnforcementResult {
        rebinds,
        graph,
        unverifiable,
    })
}

/// Drops the observed moves of a generated member's own edges: its requirements are rewritten
/// to follow the moves the run lands, so its edge moving *is* the follow — one row per followed
/// crate would restate the regeneration note the report already carries. A generated
/// requirement names one line, so its edge never has two coexisting versions to be rebound
/// between; a correction or a held attempt on it is still reported, since the policy acted.
/// Matched on the member's full lock identity, since a source-less dependent can also be an
/// external path package that merely shares the name.
fn drop_generated_follows(rebinds: &mut Vec<EdgeRebind>, generated: &[super::LockPackageId]) {
    if generated.is_empty() {
        return;
    }
    rebinds.retain(|rebind| {
        let observed = matches!(
            rebind.action,
            EdgeBindingAction::Rebound | EdgeBindingAction::Unaddressable
        );
        let dependent = super::LockPackageId::new(
            &rebind.dependent,
            rebind.dependent_version.as_str(),
            rebind.dependent_source.as_deref(),
        );
        !(observed && generated.contains(&dependent))
    });
}

/// Folds each residual binding change whose edge also carries a withheld correction into a single
/// held row over the real baseline → final bindings: the binding moved and the policy's
/// counter-move failed — one decision, one row. Residuals without a withheld sibling pass through;
/// consumed withheld entries are removed from `withheld_by_key`.
fn merge_residuals_with_withheld(
    outcomes: &mut Vec<BindingOutcome>,
    residuals: Vec<BindingOutcome>,
    withheld_by_key: &mut BTreeMap<(super::LockPackageId, String), (EdgeRewrite, EdgeReason)>,
) {
    for outcome in residuals {
        let change = match &outcome {
            BindingOutcome::ObservedAllowed(change)
            | BindingOutcome::Unaddressable { change, .. } => Some(change),
            _ => None,
        };
        let held = change.and_then(|change| {
            withheld_by_key.remove(&(change.dependent.clone(), change.dependency.clone()))
        });
        match (held, outcome) {
            (
                Some((_, reason)),
                BindingOutcome::ObservedAllowed(change)
                | BindingOutcome::Unaddressable { change, .. },
            ) => outcomes.push(BindingOutcome::HeldObserved { change, reason }),
            (_, outcome) => outcomes.push(outcome),
        }
    }
}

/// Restores the pre-candidate lock when a prior enforcement terminated during verification.
///
/// The mutation lifecycle calls this only while holding the project's exclusive lock.
pub(crate) fn recover_pending(
    project: &Project,
    authority: &cooldown_core::fs::RecoveryAuthority,
) -> Result<cooldown_core::MutationRecovery> {
    crate::publication::recover_pending(project, authority)
}

/// Refuses a read while an interrupted mutation still owns recovery state.
pub(crate) fn ensure_no_pending(project: &Project) -> Result<()> {
    crate::publication::ensure_no_pending(project)
}

/// Reconciles committed batch corrections with the final saved binding state.
///
/// A later state-changing batch outcome supersedes an earlier correction even when the final
/// binding eventually returns to the same version.
/// Final-pass corrections win over batch provenance; otherwise a surviving batch correction
/// replaces the generic run-level observation for that edge while final held attempts remain
/// visible beside it.
pub(crate) fn reconcile_committed_outcomes(
    final_lock: &CargoLock,
    final_outcomes: &mut Vec<EdgeRebind>,
    committed: &[EdgeRebind],
) {
    let final_edges = final_lock.edges();
    let mut latest_state = BTreeMap::new();
    for outcome in committed {
        if outcome.action != EdgeBindingAction::Held {
            latest_state.insert(rebind_edge_key(outcome), outcome);
        }
    }

    let final_corrections: BTreeSet<_> = final_outcomes
        .iter()
        .filter(|outcome| is_correction(outcome.action))
        .map(rebind_edge_key)
        .collect();
    for (key, outcome) in latest_state {
        if !is_correction(outcome.action)
            || final_corrections.contains(&key)
            || !outcome_matches_final_binding(&final_edges, outcome)
        {
            continue;
        }
        final_outcomes.retain(|existing| {
            rebind_edge_key(existing) != key
                || !matches!(
                    existing.action,
                    EdgeBindingAction::Rebound | EdgeBindingAction::Unaddressable
                )
        });
        if !final_outcomes.contains(outcome) {
            final_outcomes.push(outcome.clone());
        }
    }
}

fn rebind_edge_key(rebind: &EdgeRebind) -> (super::LockPackageId, String) {
    (
        super::LockPackageId::new(
            &rebind.dependent,
            rebind.dependent_version.as_str(),
            rebind.dependent_source.as_deref(),
        ),
        rebind.dependency.name.clone(),
    )
}

fn is_correction(action: EdgeBindingAction) -> bool {
    matches!(
        action,
        EdgeBindingAction::Restored | EdgeBindingAction::Canonicalized
    )
}

/// Whether one of the final lock's edges still binds `outcome`'s target.
fn outcome_matches_final_binding(final_edges: &[LockEdge<'_>], outcome: &EdgeRebind) -> bool {
    let (dependent, dependency) = rebind_edge_key(outcome);
    final_edges
        .iter()
        .any(|edge| edge.binds(&dependent, &dependency, outcome.to.as_str()))
}

fn residual_outcomes(
    policy: EdgePolicy,
    changes: Vec<BindingChange>,
    after: &LockEdgeView,
    covered: &BTreeSet<(super::LockPackageId, String)>,
    requirements: Option<&RequirementIndex<'_>>,
) -> Vec<BindingOutcome> {
    changes
        .into_iter()
        .filter_map(|change| {
            let key = (change.dependent.clone(), change.dependency.clone());
            if covered.contains(&key) {
                return None;
            }
            let limitation = corrective_limitation(policy, after, requirements, &change);
            Some(match limitation {
                Some(reason) => BindingOutcome::Unaddressable { change, reason },
                None => BindingOutcome::ObservedAllowed(change),
            })
        })
        .collect()
}

fn corrective_limitation(
    policy: EdgePolicy,
    after: &LockEdgeView,
    requirements: Option<&RequirementIndex<'_>>,
    change: &BindingChange,
) -> Option<EdgeReason> {
    if !matches!(policy, EdgePolicy::Preserve | EdgePolicy::Canonicalize) {
        return None;
    }
    if let Some(reason) = after.unaddressable_reason(&change.dependent, &change.dependency) {
        return Some(reason.clone());
    }
    // The corrective policies rewrite crates.io bindings only, and `RequirementIndex::identifies`
    // maps lock edges through crates.io identities alone — so an edge resolving to a git, path, or
    // alternate-registry target is never identified even when metadata names its requirement fine.
    // Blaming a metadata gap there would mislead; the true limitation is policy scope.
    if change.after.source() != Some(CRATES_IO_SOURCE) {
        return Some(EdgeReason::OutsideCratesIo);
    }
    match requirements {
        Some(requirements)
            if requirements.identifies(
                &change.dependent,
                &change.dependency,
                &change.after.version,
            ) =>
        {
            None
        }
        Some(_) => Some(EdgeReason::RequirementUnidentified),
        None => Some(EdgeReason::MetadataUnavailable),
    }
}

fn outcome_edge_key(outcome: &BindingOutcome) -> Option<(super::LockPackageId, String)> {
    match outcome {
        BindingOutcome::Corrected { rewrite, .. } => {
            Some((rewrite.dependent.clone(), rewrite.dependency.clone()))
        }
        BindingOutcome::Withheld { .. }
        | BindingOutcome::HeldObserved { .. }
        | BindingOutcome::ObservedAllowed(_)
        | BindingOutcome::Unaddressable { .. } => None,
    }
}

fn outcome_row(outcome: BindingOutcome) -> EdgeRebind {
    match outcome {
        BindingOutcome::Corrected { rewrite, action } => corrective_row(&rewrite, action, None),
        BindingOutcome::Withheld { rewrite, reason } => {
            corrective_row(&rewrite, EdgeBindingAction::Held, Some(reason))
        }
        BindingOutcome::HeldObserved { change, reason } => {
            observed_row(change, EdgeBindingAction::Held, Some(reason))
        }
        BindingOutcome::ObservedAllowed(change) => {
            observed_row(change, EdgeBindingAction::Rebound, None)
        }
        BindingOutcome::Unaddressable { change, reason } => {
            observed_row(change, EdgeBindingAction::Unaddressable, Some(reason))
        }
    }
}

fn corrective_row(
    rewrite: &EdgeRewrite,
    action: EdgeBindingAction,
    reason: Option<EdgeReason>,
) -> EdgeRebind {
    EdgeRebind {
        dependent: rewrite.dependent.name.clone(),
        dependent_version: Version::new(rewrite.dependent.version.clone()),
        dependent_source: rewrite.dependent.source().map(str::to_string),
        dependency: PackageId::new(
            CARGO_ID,
            rewrite.dependency.clone(),
            Some(CRATES_IO_SOURCE.to_string()),
        ),
        from: Version::new(rewrite.from.clone()),
        from_source: Some(CRATES_IO_SOURCE.to_string()),
        to: Version::new(rewrite.to.clone()),
        action,
        reason,
    }
}

fn observed_row(
    change: BindingChange,
    action: EdgeBindingAction,
    reason: Option<EdgeReason>,
) -> EdgeRebind {
    EdgeRebind {
        dependent_source: change.dependent.source().map(str::to_string),
        dependent: change.dependent.name,
        dependent_version: Version::new(change.dependent.version),
        dependency: PackageId::new(
            CARGO_ID,
            change.dependency,
            change.after.source().map(str::to_string),
        ),
        from_source: change.before.source().map(str::to_string),
        from: Version::new(change.before.version),
        to: Version::new(change.after.version),
        action,
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        GIT_ENTRY, GIT_SECOND_COMMIT, REGISTRY_ENTRY, git_rebind_lock, path_key, view,
    };
    use super::*;
    use crate::cargocmd::Cargo;
    use color_eyre::eyre;
    use indoc::{formatdoc, indoc};
    use strum::IntoEnumIterator as _;

    fn generated_row(
        dependent: &str,
        source: Option<&str>,
        action: EdgeBindingAction,
    ) -> EdgeRebind {
        generated_row_at(dependent, "0.1.0", source, action)
    }

    fn generated_row_at(
        dependent: &str,
        version: &str,
        source: Option<&str>,
        action: EdgeBindingAction,
    ) -> EdgeRebind {
        EdgeRebind {
            dependent: dependent.to_string(),
            dependent_version: Version::new(version),
            dependent_source: source.map(str::to_string),
            dependency: PackageId::new(crate::CARGO_ID, "nom", Some(CRATES_IO_SOURCE.to_string())),
            from: Version::new("7.1.3"),
            from_source: Some(CRATES_IO_SOURCE.to_string()),
            to: Version::new("8.0.0"),
            action,
            reason: matches!(
                action,
                EdgeBindingAction::Held | EdgeBindingAction::Unaddressable
            )
            .then_some(EdgeReason::VerificationFailed),
        }
    }

    /// A generated member's edge moving is the follow the run performed, not a rebind to
    /// report; a source-less namesake at another version (an external path package), a namesake
    /// registry crate, an authored member, and a correction or held attempt on the generated
    /// member's edge are all still rows.
    #[test]
    fn generated_member_follows_are_not_rebind_rows() {
        let generated = vec![super::super::LockPackageId::new(
            "workspace-hack",
            "0.1.0",
            None::<&str>,
        )];
        let mut rows = vec![
            generated_row_at("workspace-hack", "0.2.0", None, EdgeBindingAction::Rebound),
            generated_row("workspace-hack", None, EdgeBindingAction::Rebound),
            generated_row("workspace-hack", None, EdgeBindingAction::Unaddressable),
            generated_row("workspace-hack", None, EdgeBindingAction::Restored),
            generated_row("workspace-hack", None, EdgeBindingAction::Held),
            generated_row(
                "workspace-hack",
                Some(crate::lockfile::CRATES_IO_SOURCE),
                EdgeBindingAction::Rebound,
            ),
            generated_row("app", None, EdgeBindingAction::Rebound),
        ];
        drop_generated_follows(&mut rows, &generated);
        let kept: Vec<(&str, EdgeBindingAction)> = rows
            .iter()
            .map(|row| (row.dependent.as_str(), row.action))
            .collect();
        assert_eq!(
            kept,
            [
                ("workspace-hack", EdgeBindingAction::Rebound),
                ("workspace-hack", EdgeBindingAction::Restored),
                ("workspace-hack", EdgeBindingAction::Held),
                ("workspace-hack", EdgeBindingAction::Rebound),
                ("app", EdgeBindingAction::Rebound),
            ]
        );

        let mut undeclared = vec![generated_row(
            "workspace-hack",
            None,
            EdgeBindingAction::Rebound,
        )];
        drop_generated_follows(&mut undeclared, &[]);
        assert_eq!(
            undeclared.len(),
            1,
            "without a declaration every row stands"
        );
    }

    const AMBIGUOUS_LOCK: &str = indoc! {r#"
        version = 4

        [[package]]
        name = "app"
        version = "0.1.0"
        dependencies = [
         "dep 1.0.0",
         "dep 2.0.0",
        ]

        [[package]]
        name = "dep"
        version = "1.0.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"

        [[package]]
        name = "dep"
        version = "2.0.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"
    "#};

    /// The end of `app`'s dependency list in [`AMBIGUOUS_LOCK`], one edge to each `dep`.
    const BOTH_DEPS: &str = indoc! {r#"
         "dep 1.0.0",
         "dep 2.0.0",
        ]"#};

    /// [`BOTH_DEPS`] after a churn that rebinds the second edge to `dep 1.0.0`.
    const CHURNED_DEPS: &str = indoc! {r#"
         "dep 1.0.0",
         "dep 1.0.0",
        ]"#};

    const SIMPLE_LOCK: &str = indoc! {r#"
        version = 4

        [[package]]
        name = "app"
        version = "0.1.0"
        dependencies = [
         "dep 1.0.0",
        ]

        [[package]]
        name = "dep"
        version = "1.0.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"

        [[package]]
        name = "dep"
        version = "2.0.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"
    "#};

    fn graph_with_app_requirement() -> ResolvedGraph {
        Cargo::build_graph_from_json(indoc! {r#"
            {
                "packages": [
                    {
                        "id": "app 0.1.0 (path+file:///app)",
                        "name": "app",
                        "version": "0.1.0",
                        "dependencies": [{"name": "dep", "req": ">=1, <3"}]
                    },
                    {
                        "id": "dep 2.0.0 (registry+https://github.com/rust-lang/crates.io-index)",
                        "name": "dep",
                        "version": "2.0.0",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "dependencies": []
                    }
                ],
                "workspace_members": ["app 0.1.0 (path+file:///app)"],
                "workspace_root": "/app",
                "resolve": {"nodes": [{
                    "id": "app 0.1.0 (path+file:///app)",
                    "deps": [{
                        "name": "dep",
                        "pkg": "dep 2.0.0 (registry+https://github.com/rust-lang/crates.io-index)"
                    }]
                }]}
            }
        "#})
    }

    fn rebind(action: EdgeBindingAction, from: &str, to: &str) -> EdgeRebind {
        corrective_row(
            &EdgeRewrite {
                dependent: path_key("app", "0.1.0"),
                dependency: "dep".to_string(),
                from: from.to_string(),
                to: to.to_string(),
            },
            action,
            None,
        )
    }

    #[test]
    fn corrective_policy_reports_ambiguous_churn_as_unaddressable() {
        let after_text = AMBIGUOUS_LOCK.replace(BOTH_DEPS, CHURNED_DEPS);
        let outcomes = residual_outcomes(
            EdgePolicy::Canonicalize,
            observe_bindings(&view(AMBIGUOUS_LOCK), &view(&after_text)).changes,
            &view(&after_text),
            &BTreeSet::new(),
            None,
        );

        std::assert_matches!(outcomes.as_slice(),
            [BindingOutcome::Unaddressable { change, reason }]
                if change.before.version == "2.0.0"
                    && change.after.version == "1.0.0"
            && *reason == EdgeReason::SharedEntryName);
    }

    /// Renamed entries `1.0.0`, `2.0.0` becoming `2.0.0`, `3.0.0`, all three blocks coexisting,
    /// moved either `1 → 2` beside `2 → 3` or `1 → 3` beside an unmoved `2`: no row names a pair,
    /// and a corrective policy cannot verify the binding, while observation claims nothing.
    #[test]
    fn an_unpairable_entry_move_is_no_row_and_unverifiable_under_a_corrective_policy() {
        let lock = |app: &str| {
            indoc::formatdoc! {r#"
                version = 4

                [[package]]
                name = "app"
                version = "0.1.0"
                dependencies = [{app}]

                [[package]]
                name = "holder"
                version = "1.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"
                dependencies = [
                 "dep 1.0.0",
                 "dep 2.0.0",
                 "dep 3.0.0",
                ]

                [[package]]
                name = "dep"
                version = "1.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"

                [[package]]
                name = "dep"
                version = "2.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"

                [[package]]
                name = "dep"
                version = "3.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            "#}
        };
        let before = lock(r#""dep 1.0.0", "dep 2.0.0""#);
        let after = lock(r#""dep 2.0.0", "dep 3.0.0""#);
        let outcomes = |policy| {
            residual_outcomes(
                policy,
                observe_bindings(&view(&before), &view(&after)).changes,
                &view(&after),
                &BTreeSet::new(),
                None,
            )
        };

        for policy in EdgePolicy::iter() {
            assert!(outcomes(policy).is_empty(), "{policy:?}");
        }
        assert!(observe_bindings(&view(&before), &view(&after)).unverifiable);
    }

    /// `app` binds crates.io `foo 1.0.0` and `foo 2.0.0`; once another package brings an
    /// alternate-source `foo 1.0.0`, Cargo qualifies `app`'s first entry with its source. Both
    /// targets stayed, but the lock alone cannot tell this respelling from a move whose entry kept
    /// its text, so a corrective policy reports it unverifiable rather than verified, the
    /// documented cost of failing closed.
    #[test]
    fn a_source_qualified_respelling_counts_as_unverifiable() {
        let lock = |entry: &str, other: &str| {
            indoc::formatdoc! {r#"
                version = 4

                [[package]]
                name = "app"
                version = "0.1.0"
                dependencies = [
                 "{entry}",
                 "foo 2.0.0",
                ]
                {other}
                [[package]]
                name = "foo"
                version = "1.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"

                [[package]]
                name = "foo"
                version = "2.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            "#}
        };
        let other = indoc! {r#"
            [[package]]
            name = "other"
            version = "0.1.0"
            dependencies = [
             "foo 1.0.0 (registry+https://alt.example/index)",
            ]

            [[package]]
            name = "foo"
            version = "1.0.0"
            source = "registry+https://alt.example/index"
        "#};
        let before = lock("foo 1.0.0", "");
        let after = lock(
            "foo 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)",
            other,
        );

        assert!(observe_bindings(&view(&before), &view(&after)).unverifiable);
    }

    /// `app` binds registry `foo 1.0.0` and a local `foo 1.0.0`, and its local entry moves to a
    /// local `foo 2.0.0`, while registry and local copies of both versions stay locked. Cargo
    /// spells a path target without a source, so neither local entry names one block, and the
    /// move is unverifiable.
    #[test]
    fn an_unresolved_entry_move_is_unverifiable() {
        let lock = |local: &str| {
            indoc::formatdoc! {r#"
                version = 4

                [[package]]
                name = "app"
                version = "0.1.0"
                dependencies = [
                 "foo 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)",
                 "{local}",
                ]

                [[package]]
                name = "foo"
                version = "1.0.0"

                [[package]]
                name = "foo"
                version = "1.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"

                [[package]]
                name = "foo"
                version = "2.0.0"

                [[package]]
                name = "foo"
                version = "2.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            "#}
        };

        assert!(
            observe_bindings(&view(&lock("foo 1.0.0")), &view(&lock("foo 2.0.0"))).unverifiable
        );
    }

    /// A rebind onto a git block whose entry omits the commit, as Cargo spells it, is one row
    /// naming both complete targets: rebound under `none`, and under a corrective policy
    /// unaddressable because the entry carries a source suffix.
    #[test]
    fn a_rebind_onto_a_git_entry_without_its_commit_is_one_row() {
        let before = view(&git_rebind_lock(REGISTRY_ENTRY, ""));
        let after = view(&git_rebind_lock(GIT_ENTRY, ""));
        let row = |action, reason| EdgeRebind {
            dependent: "app".to_string(),
            dependent_version: Version::new("0.1.0"),
            dependent_source: None,
            dependency: PackageId::new(
                crate::CARGO_ID,
                "foo",
                Some("git+https://example.com/foo?branch=main#abc123".to_string()),
            ),
            from: Version::new("1.0.0"),
            from_source: Some(CRATES_IO_SOURCE.to_string()),
            to: Version::new("1.0.0"),
            action,
            reason,
        };
        let rows = |policy| -> Vec<EdgeRebind> {
            residual_outcomes(
                policy,
                observe_bindings(&before, &after).changes,
                &after,
                &BTreeSet::new(),
                None,
            )
            .into_iter()
            .map(outcome_row)
            .collect()
        };

        assert_eq!(
            rows(EdgePolicy::None),
            [row(EdgeBindingAction::Rebound, None)]
        );
        assert_eq!(
            rows(EdgePolicy::Preserve),
            [row(
                EdgeBindingAction::Unaddressable,
                Some(EdgeReason::SourceSuffixedEntry)
            )]
        );
    }

    /// `app` binds git `foo 1.0.0` throughout, while `holder` keeps `foo 2.0.0` locked.
    /// Once `newcomer` brings crates.io `foo 1.0.0`, Cargo respells `app`'s entry `foo 1.0.0` with
    /// its git source; both spellings resolve to the same git block, so no policy reports a
    /// rebind and the move is not unverifiable.
    #[test]
    fn a_git_entry_respelled_with_its_source_is_no_rebind() {
        let lock = |entry: &str, newcomer: &str| {
            indoc::formatdoc! {r#"
                version = 4

                [[package]]
                name = "app"
                version = "0.1.0"
                dependencies = [
                 "{entry}",
                ]

                [[package]]
                name = "holder"
                version = "1.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"
                dependencies = [
                 "foo 2.0.0",
                ]

                [[package]]
                name = "foo"
                version = "1.0.0"
                source = "git+https://example.com/foo?branch=main#abc123"

                [[package]]
                name = "foo"
                version = "2.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"
                {newcomer}
            "#}
        };
        let newcomer = formatdoc! {r#"

            [[package]]
            name = "newcomer"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"
            dependencies = [
             "{REGISTRY_ENTRY}",
            ]

            [[package]]
            name = "foo"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"
        "#};
        let before = view(&lock("foo 1.0.0", ""));
        let after = view(&lock(GIT_ENTRY, &newcomer));

        for policy in EdgePolicy::iter() {
            assert!(
                residual_outcomes(
                    policy,
                    observe_bindings(&before, &after).changes,
                    &after,
                    &BTreeSet::new(),
                    None,
                )
                .is_empty(),
                "{policy:?}"
            );
        }
        assert!(!observe_bindings(&before, &after).unverifiable);
    }

    /// `app` holds crates.io `foo 1.0.0` and `foo 2.0.0`, then crates.io and git `foo 1.0.0`.
    /// The entry matching stays unverifiable whether the git entry names one commit or two.
    #[test]
    fn an_unpairable_move_onto_a_git_entry_without_its_commit_is_unverifiable() {
        let lock = |entries: &str, extra_blocks: &str| {
            indoc::formatdoc! {r#"
                version = 4

                [[package]]
                name = "app"
                version = "0.1.0"
                dependencies = [{entries}]

                [[package]]
                name = "foo"
                version = "1.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"

                [[package]]
                name = "foo"
                version = "1.0.0"
                source = "git+https://example.com/foo?branch=main#abc123"

                [[package]]
                name = "foo"
                version = "2.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"
                {extra_blocks}
            "#}
        };
        for extra in ["", GIT_SECOND_COMMIT] {
            let before = lock(&format!(r#""{REGISTRY_ENTRY}", "foo 2.0.0""#), extra);
            let after = lock(&format!(r#""{GIT_ENTRY}", "{REGISTRY_ENTRY}""#), extra);

            let observation = observe_bindings(&view(&before), &view(&after));
            assert_eq!(observation.changes, []);
            assert!(observation.unverifiable);
        }
    }

    #[test]
    fn observation_policy_allows_the_same_ambiguous_churn() {
        let after_text = AMBIGUOUS_LOCK.replace(BOTH_DEPS, CHURNED_DEPS);
        let outcomes = residual_outcomes(
            EdgePolicy::None,
            observe_bindings(&view(AMBIGUOUS_LOCK), &view(&after_text)).changes,
            &view(&after_text),
            &BTreeSet::new(),
            None,
        );

        std::assert_matches!(outcomes.as_slice(),
            [BindingOutcome::ObservedAllowed(change)]
        if change.before.version == "2.0.0" && change.after.version == "1.0.0");
    }

    #[test]
    fn unchanged_ambiguous_lock_does_not_invent_a_held_target() {
        let lock = view(AMBIGUOUS_LOCK);
        assert!(
            residual_outcomes(
                EdgePolicy::Canonicalize,
                observe_bindings(&lock, &lock).changes,
                &lock,
                &BTreeSet::new(),
                None,
            )
            .is_empty()
        );
    }

    #[test]
    fn missing_requirement_join_is_unaddressable_under_a_corrective_policy() {
        let after_text = SIMPLE_LOCK.replace(r#""dep 1.0.0","#, r#""dep 2.0.0","#);
        let graph = Cargo::build_graph_from_json(indoc! {r#"
            {
                "packages": [],
                "workspace_members": [],
                "workspace_root": "/app",
                "resolve": {"nodes": []}
            }
        "#});
        let requirements = RequirementIndex::new(&graph);

        let outcomes = residual_outcomes(
            EdgePolicy::Preserve,
            observe_bindings(&view(SIMPLE_LOCK), &view(&after_text)).changes,
            &view(&after_text),
            &BTreeSet::new(),
            Some(&requirements),
        );

        std::assert_matches!(outcomes.as_slice(),
            [BindingOutcome::Unaddressable { reason, .. }]
        if *reason == EdgeReason::RequirementUnidentified);
    }

    const GIT_LOCK: &str = indoc! {r#"
        version = 4

        [[package]]
        name = "app"
        version = "0.1.0"
        dependencies = [
         "dep 1.0.0",
        ]

        [[package]]
        name = "dep"
        version = "1.0.0"
        source = "git+https://example.com/dep?rev=aaa#1111111"

        [[package]]
        name = "dep"
        version = "2.0.0"
        source = "git+https://example.com/dep?rev=bbb#2222222"
    "#};

    #[test]
    fn non_crates_io_rebind_is_limited_by_policy_scope_not_a_metadata_gap() {
        // A git→git rebind is never identified by `RequirementIndex::identifies` — it maps lock
        // edges through crates.io identities only — even when metadata names the requirement
        // fine. The Unaddressable row must blame policy scope, not a metadata gap, with or
        // without a requirement index at hand.
        let after_text = GIT_LOCK.replace(r#""dep 1.0.0","#, r#""dep 2.0.0","#);
        let graph = Cargo::build_graph_from_json(indoc! {r#"
            {
                "packages": [],
                "workspace_members": [],
                "workspace_root": "/app",
                "resolve": {"nodes": []}
            }
        "#});
        let requirements = RequirementIndex::new(&graph);

        for requirements in [Some(&requirements), None] {
            let outcomes = residual_outcomes(
                EdgePolicy::Preserve,
                observe_bindings(&view(GIT_LOCK), &view(&after_text)).changes,
                &view(&after_text),
                &BTreeSet::new(),
                requirements,
            );

            std::assert_matches!(outcomes.as_slice(),
                [BindingOutcome::Unaddressable { reason, .. }]
            if *reason == EdgeReason::OutsideCratesIo);
        }
    }

    #[test]
    fn withheld_target_does_not_cover_the_committed_rebind() {
        let rewrite = EdgeRewrite {
            dependent: path_key("app", "0.1.0"),
            dependency: "dep".to_string(),
            from: "2.0.0".to_string(),
            to: "1.0.0".to_string(),
        };
        let withheld = BindingOutcome::Withheld {
            rewrite,
            reason: EdgeReason::VerificationFailed,
        };
        let graph = graph_with_app_requirement();
        let requirements = RequirementIndex::new(&graph);
        let after_text = SIMPLE_LOCK.replace(r#""dep 1.0.0","#, r#""dep 2.0.0","#);
        let covered = outcome_edge_key(&withheld).into_iter().collect();

        let observed = residual_outcomes(
            EdgePolicy::Canonicalize,
            observe_bindings(&view(SIMPLE_LOCK), &view(&after_text)).changes,
            &view(&after_text),
            &covered,
            Some(&requirements),
        );

        assert!(outcome_edge_key(&withheld).is_none());
        std::assert_matches!(observed.as_slice(),
            [BindingOutcome::ObservedAllowed(change)]
        if change.before.version == "1.0.0" && change.after.version == "2.0.0");
    }

    #[test]
    fn surviving_batch_correction_replaces_the_generic_final_observation() -> eyre::Result<()> {
        let final_text = SIMPLE_LOCK.replace(r#""dep 1.0.0","#, r#""dep 2.0.0","#);
        let correction = rebind(EdgeBindingAction::Canonicalized, "1.0.0", "2.0.0");
        let held = rebind(EdgeBindingAction::Held, "2.0.0", "1.0.0");
        let mut final_outcomes = vec![
            rebind(EdgeBindingAction::Rebound, "1.0.0", "2.0.0"),
            held.clone(),
        ];

        reconcile_committed_outcomes(
            &CargoLock::parse(&final_text)?,
            &mut final_outcomes,
            std::slice::from_ref(&correction),
        );

        assert_eq!(final_outcomes, vec![held, correction]);
        Ok(())
    }

    /// A correction survives only while the final lock binds its edge to the complete target it
    /// chose: once the `2.0.0` the edge binds is a git block, the crates.io correction to `2.0.0`
    /// is gone, though the entry still spells the same version.
    #[test]
    fn a_correction_whose_target_changed_source_is_dropped() -> eyre::Result<()> {
        let final_text = SIMPLE_LOCK
            .replace(
                indoc! {r#"
                [[package]]
                name = "dep"
                version = "2.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            "#},
                indoc! {r#"
                [[package]]
                name = "dep"
                version = "2.0.0"
                source = "git+https://example.com/dep#abcdef"
            "#},
            )
            .replace(r#""dep 1.0.0","#, r#""dep 2.0.0","#);
        assert!(final_text.contains("git+https://example.com/dep#abcdef"));
        let mut final_outcomes = Vec::new();

        reconcile_committed_outcomes(
            &CargoLock::parse(&final_text)?,
            &mut final_outcomes,
            &[rebind(EdgeBindingAction::Canonicalized, "1.0.0", "2.0.0")],
        );

        assert_eq!(final_outcomes, []);
        Ok(())
    }

    /// Cargo leaves the version out of an entry once the lock has one copy of the package, which is
    /// still the correction's target.
    #[test]
    fn a_correction_to_the_only_copy_left_survives() -> eyre::Result<()> {
        let final_text = indoc! {r#"
            version = 4

            [[package]]
            name = "app"
            version = "0.1.0"
            dependencies = [
             "dep",
            ]

            [[package]]
            name = "dep"
            version = "2.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"
        "#};
        let correction = rebind(EdgeBindingAction::Canonicalized, "1.0.0", "2.0.0");
        let mut final_outcomes = Vec::new();

        reconcile_committed_outcomes(
            &CargoLock::parse(final_text)?,
            &mut final_outcomes,
            std::slice::from_ref(&correction),
        );

        assert_eq!(final_outcomes, [correction]);
        Ok(())
    }

    /// A correction an earlier pass committed says nothing once a later pass removed its
    /// dependent: the final lock holds no such binding, so no row reports it.
    #[test]
    fn a_correction_whose_dependent_left_the_lock_is_dropped() -> eyre::Result<()> {
        let final_text = SIMPLE_LOCK.replace(
            indoc! {r#"
                [[package]]
                name = "app"
                version = "0.1.0"
                dependencies = [
                 "dep 1.0.0",
                ]

            "#},
            "",
        );
        assert_ne!(final_text, SIMPLE_LOCK, "the fixture edit must apply");
        let mut final_outcomes = Vec::new();

        reconcile_committed_outcomes(
            &CargoLock::parse(&final_text)?,
            &mut final_outcomes,
            &[rebind(EdgeBindingAction::Canonicalized, "1.0.0", "2.0.0")],
        );

        assert_eq!(final_outcomes, []);
        Ok(())
    }

    #[test]
    fn a_later_committed_rebound_invalidates_an_earlier_correction() -> eyre::Result<()> {
        let final_text = SIMPLE_LOCK.replace(r#""dep 1.0.0","#, r#""dep 2.0.0","#);
        let correction = rebind(EdgeBindingAction::Canonicalized, "1.0.0", "2.0.0");
        let rebound = rebind(EdgeBindingAction::Rebound, "1.0.0", "2.0.0");
        let mut final_outcomes = vec![rebound.clone()];

        reconcile_committed_outcomes(
            &CargoLock::parse(&final_text)?,
            &mut final_outcomes,
            &[correction, rebound.clone()],
        );

        assert_eq!(final_outcomes, vec![rebound]);
        Ok(())
    }
}
