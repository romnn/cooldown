use super::PlanMode;
use crate::app::advisories::{ClassifiedAdvisories, ProjectAdvisories};
use crate::app::{ProjectCtx, RunOpts, TransitiveGate, Workspace};
use cooldown_core::{
    BaselineViolation, Candidate, Change, DepScope, Dependency, GraphHoldEdge, GraphHoldKind,
    MajorKey, PackageId, Release, ResolveContext, ResolvedWindow, RewriteMode, Status, ToolRead,
    UpdateKind, Verdict, Version, evaluate_advised,
};
use jiff::Timestamp;
use std::borrow::Cow;
use std::collections::HashSet;

/// A dependency's candidate releases and the verdict [`UpgradeJudge::judge`] draws from them.
pub(crate) struct Judged {
    pub(crate) releases: Vec<Release>,
    pub(crate) verdict: Verdict,
}

/// The resolve context the forward upgrade plans under: the run's, except that a declared upper
/// bound holds only under the default rewrite mode, since `--rewrite` rewrites it.
pub(super) fn upgrade_resolve_ctx<'a>(pctx: &'a ProjectCtx, opts: &RunOpts) -> ResolveContext<'a> {
    ResolveContext {
        honor_declared_bounds: opts.rewrite == RewriteMode::Auto,
        ..Workspace::resolve_ctx(pctx, opts)
    }
}

/// One policy and advisory snapshot for the planner and `outdated`.
pub(crate) struct UpgradeJudge<'a> {
    pub(crate) reader: &'a dyn ToolRead,
    pub(crate) pctx: &'a ProjectCtx,
    pub(crate) opts: &'a RunOpts,
    pub(crate) now: Timestamp,
    pub(crate) advisories: Option<&'a ProjectAdvisories>,
    pub(crate) allow_transitive_major: bool,
}

impl UpgradeJudge<'_> {
    pub(crate) fn judge(&self, dep: &Dependency, releases: Vec<Release>) -> Judged {
        let advised = self
            .advisories
            .and_then(|project| project.classify(self.reader, dep, &releases));
        let mut ctx = upgrade_resolve_ctx(self.pctx, self.opts);
        let mut candidates = Cow::Borrowed(releases.as_slice());
        if !dep.direct {
            ctx.allow_major &= self.allow_transitive_major && !dep.hold_edges.is_empty();
            if ctx.allow_major
                && let Some(current) = releases.iter().find(|r| r.version == dep.current)
            {
                candidates.to_mut().retain(|r| {
                    r.major == current.major || self.reader.requirers_admit(dep, &r.version)
                });
            }
        }
        let verdict = evaluate_advised(
            &upgrade_view(dep),
            &candidates,
            advised.as_ref().map(ClassifiedAdvisories::context).as_ref(),
            &self.pctx.policy.layers,
            &ctx,
            self.now,
        );
        Judged { releases, verdict }
    }
}

/// Limits fallback to three older adoptable targets on the originally selected line.
pub(super) fn lower_adoptable_targets<'a>(
    releases: &[Release],
    verdict: &'a Verdict,
    target: &Version,
) -> Vec<&'a Candidate> {
    let Some(selected) = releases.iter().find(|release| release.version == *target) else {
        return Vec::new();
    };
    verdict
        .candidates
        .iter()
        .rev()
        .filter(|candidate| matches!(candidate.status, Status::Adoptable | Status::Exempt))
        .filter(|candidate| {
            releases.iter().any(|release| {
                release.version == candidate.version
                    && release.major == selected.major
                    && release.order < selected.order
            })
        })
        .take(3)
        .collect()
}

/// Selects the highest adoptable target on the current version's major line, for a planned
/// target on another line.
///
/// This is the target a run without `--major` would adopt, so a held cross-major move still
/// takes it.
/// A same-line target has no such alternative: anything lower on its line is
/// [`lower_adoptable_targets`]'s concern.
/// Either version missing from `releases` yields none, because its line cannot be proven.
pub(super) fn current_line_target<'a>(
    releases: &[Release],
    verdict: &'a Verdict,
    from: &Version,
    target: &Version,
) -> Option<&'a Candidate> {
    let release_of =
        |version: &Version| releases.iter().find(|release| release.version == *version);
    let (current, selected) = (release_of(from)?, release_of(target)?);
    if current.major == selected.major {
        return None;
    }
    verdict
        .candidates
        .iter()
        .rev()
        .filter(|candidate| matches!(candidate.status, Status::Adoptable | Status::Exempt))
        .find(|candidate| {
            release_of(&candidate.version).is_some_and(|release| {
                release.major == current.major && release.order > current.order
            })
        })
}

/// Whether moving from `from` to `to` leaves the current compatibility line, as the releases'
/// major keys state it.
///
/// A version missing from `releases` never counts as crossing, so an unproven line keeps the
/// node plannable.
pub(super) fn crosses_line(releases: &[Release], from: &Version, to: &Version) -> bool {
    let major_of = |version: &Version| {
        releases
            .iter()
            .find(|release| release.version == *version)
            .map(|release| &release.major)
    };
    matches!((major_of(from), major_of(to)), (Some(from), Some(to)) if from != to)
}

/// Closes `leaving`, the nodes planned onto another compatibility line, over the undeclared nodes
/// whose requirers with a bound are all leaving their lines.
/// A range without a floor can admit a later crossing but does not decide deferral.
///
/// Such a node is not planned beside its requirers: their successors decide its version, which
/// the planner cannot see, so an in-line target planned for it could contradict them and hold
/// them back.
/// The upgrade plans it once its requirers have settled instead (see `run_upgrade`).
/// A declared node, or one without attributed requirers, is never added, which keeps adapters
/// without attribution planning as before.
pub(super) fn line_leaving_nodes(
    deps: &[Dependency],
    mut leaving: HashSet<(String, String)>,
) -> HashSet<(String, String)> {
    loop {
        let followers: Vec<_> = deps
            .iter()
            .filter(|dep| !dep.direct)
            .map(|dep| {
                (
                    dep,
                    (dep.package.name.clone(), dep.current.as_str().to_string()),
                )
            })
            .filter(|(dep, node)| {
                let mut bounded = dep
                    .hold_edges
                    .iter()
                    .filter(|edge| edge.bound.is_some())
                    .peekable();
                !leaving.contains(node)
                    && bounded.peek().is_some()
                    && bounded.all(|edge| {
                        leaving.contains(&(
                            edge.requirer.clone(),
                            edge.requirer_version.as_str().to_string(),
                        ))
                    })
            })
            .map(|(_, node)| node)
            .collect();
        if followers.is_empty() {
            return leaving;
        }
        leaving.extend(followers);
    }
}

/// Selects the dependency scope that supplies upgrade or downgrade candidates.
///
/// Both directions walk the resolved graph by default. Resolvers only promote the minimum a
/// requirement forces, so a matured in-range release of a *transitive* can sit unadopted forever
/// (a security patch no direct pin drags); `upgrade` therefore plans transitives too,
/// and `fix` downgrades too-fresh ones. `--transitive hide` narrows either direction to direct
/// dependencies.
pub(crate) const fn candidate_scope(mode: PlanMode) -> DepScope {
    match mode.transitive_mode() {
        TransitiveGate::Hide => DepScope::Direct,
        TransitiveGate::Enforce | TransitiveGate::Allow => DepScope::Graph,
    }
}

/// Before requirers settle, only an editable direct requirement can change lines.
pub(super) fn dep_resolve_ctx<'a>(
    rctx: &ResolveContext<'a>,
    dep: &Dependency,
) -> ResolveContext<'a> {
    ResolveContext {
        allow_major: dep.direct && rctx.allow_major,
        ..*rctx
    }
}

/// Restores deterministic mutation order after concurrent registry fetches complete.
///
/// Adapters must tolerate any order, but a stable plan keeps conflict winners reproducible.
pub(super) fn sort_planned_changes(changes: &mut [Change]) {
    changes.sort_by(|a, b| {
        a.package
            .name
            .cmp(&b.package.name)
            .then_with(|| a.package.registry.cmp(&b.package.registry))
            .then_with(|| a.from.as_str().cmp(b.from.as_str()))
            .then_with(|| a.to.as_str().cmp(b.to.as_str()))
            .then_with(|| {
                a.members
                    .iter()
                    .map(|member| (&member.name, &member.path))
                    .cmp(b.members.iter().map(|member| (&member.name, &member.path)))
            })
    });
}

/// Returns `dep` as the forward upgrade judges its targets: a declared dependency disregards a
/// graph ceiling that third-party requirers impose.
///
/// The ceiling describes the current graph, and the batch can change it: a pinning requirer can
/// move, drop out of the graph, or stop binding the dependency.
/// Only the resolver's trial can tell, and the acceptance rule never lets a declared crate move
/// outside the plan, so holding it here would also hold back every move that carries it along.
/// A pin the trial finds still in place refuses the target, and the row names it.
/// An undeclared dependency keeps its ceiling: it follows its requirers as collateral.
/// Without attributed ceiling edges the cap's source is unknown, so it keeps holding too.
/// The edges themselves stay, for diagnostics and for planning `fix`.
pub(crate) fn upgrade_view(dep: &Dependency) -> Cow<'_, Dependency> {
    let attributed = dep
        .hold_edges
        .iter()
        .any(|edge| edge.kind == GraphHoldKind::Ceiling);
    if !dep.direct || dep.graph_ceiling.is_none() || !attributed {
        return Cow::Borrowed(dep);
    }
    Cow::Owned(Dependency {
        graph_ceiling: None,
        ..dep.clone()
    })
}

pub(super) fn plan_baseline_violations(
    violations: &HashSet<BaselineViolation>,
) -> Vec<BaselineViolation> {
    let mut baseline = violations.iter().cloned().collect::<Vec<_>>();
    baseline.sort_by(|a, b| {
        a.package
            .tool
            .as_str()
            .cmp(b.package.tool.as_str())
            .then_with(|| a.package.name.cmp(&b.package.name))
            .then_with(|| a.package.registry.cmp(&b.package.registry))
            .then_with(|| a.version.as_str().cmp(b.version.as_str()))
    });
    baseline
}

/// Reports whether `to` precedes `from` in the adapter's canonical release order.
///
/// Unknown endpoints fail closed as not-a-downgrade because their direction cannot be proven.
pub(super) fn is_downgrade(releases: &[Release], from: &Version, to: &Version) -> bool {
    let order = |version: &Version| {
        releases
            .iter()
            .find(|release| &release.version == version)
            .map(|release| &release.order)
    };
    matches!((order(to), order(from)), (Some(target), Some(current)) if target < current)
}

/// Derives the target package identity for a version movement.
///
/// Go path majors are rewritten while ecosystems with stable package names retain their identity.
pub(crate) fn target_package_for(
    releases: &[Release],
    dep: &Dependency,
    target: &Version,
) -> PackageId {
    let current_major = releases
        .iter()
        .find(|release| release.version == dep.current)
        .map_or(MajorKey(String::new()), |release| release.major.clone());
    let target_major = releases
        .iter()
        .find(|release| release.version == *target)
        .map(|release| release.major.clone())
        .unwrap_or(current_major.clone());
    target_package(&dep.package, &current_major, &target_major)
}

/// A violating dependency's graph constraints with circular contributions discounted: the
/// constraints that remain once every hold edge whose requirer is *itself* a too-fresh violation
/// in the same planning round is set aside.
///
/// The raw [`Dependency::graph_floor`]/[`Dependency::graph_ceiling`] describe the current
/// resolution, so a family of violations holds itself in place: each member's floor comes from
/// siblings the fix wants to move — a hold conditioned on the very resolution being questioned.
/// Discounting those edges lets the planner schedule the whole family; the resolver remains the
/// constraint oracle (an infeasible optimistic pin is rejected non-fatally and the next fix round
/// re-plans against the re-locked graph, whose floors are then no longer circular).
pub(super) struct EffectiveHold {
    /// The dependency with its effective floor/ceiling substituted; identical to the input when
    /// nothing was discounted or the adapter provided no attribution.
    pub(super) dep: Dependency,
    /// Whether any hold edge was discounted (so the effective verdict must be re-evaluated).
    pub(super) discounted: bool,
    /// The hold edges left once the discounted ones are set aside.
    pub(super) kept: Vec<GraphHoldEdge>,
}

impl EffectiveHold {
    /// The kept requirer that bounds the dependency the most: an exact-pin ceiling, or else the
    /// floor ordered highest in `releases`, a bound absent from them ranking lowest.
    pub(super) fn strictest_holder(&self, releases: &[Release]) -> Option<&GraphHoldEdge> {
        let order = |edge: &GraphHoldEdge| {
            let bound = edge.bound.as_ref()?;
            releases
                .iter()
                .find(|release| &release.version == bound)
                .map(|release| release.order.clone())
        };
        self.kept
            .iter()
            .find(|edge| matches!(edge.kind, GraphHoldKind::Ceiling))
            .or_else(|| {
                self.kept
                    .iter()
                    .filter(|edge| matches!(edge.kind, GraphHoldKind::Floor))
                    .max_by_key(|edge| order(edge))
            })
    }
}

/// Computes the [`EffectiveHold`] of `dep` against this round's violation set (package name and
/// current version of every too-fresh dependency in scope).
///
/// Without attribution ([`Dependency::hold_edges`] empty) the collapsed constraints stand
/// unchanged. With attribution, the effective floor is derived from the kept (non-violating)
/// floor edges alone: a kept edge flooring the node at its own current version holds it exactly;
/// otherwise the highest kept bound present in `releases` becomes the effective floor (a bound
/// absent from the fetched releases imposes no clamp, matching how `evaluate_fix` treats an
/// unknown collapsed floor). The effective ceiling survives only while a kept exact-pin edge caps
/// the node.
pub(super) fn effective_hold(
    dep: &Dependency,
    releases: &[Release],
    violations: &HashSet<(String, String)>,
) -> EffectiveHold {
    if dep.hold_edges.is_empty() {
        return EffectiveHold {
            dep: dep.clone(),
            discounted: false,
            kept: Vec::new(),
        };
    }
    let kept_edges: Vec<GraphHoldEdge> = dep
        .hold_edges
        .iter()
        .filter(|edge| {
            !violations.contains(&(
                edge.requirer.clone(),
                edge.requirer_version.as_str().to_string(),
            ))
        })
        .cloned()
        .collect();
    let discounted = kept_edges.len() != dep.hold_edges.len();
    if !discounted {
        return EffectiveHold {
            dep: dep.clone(),
            discounted,
            kept: kept_edges,
        };
    }
    let held_at_current = kept_edges.iter().any(|edge| {
        matches!(edge.kind, GraphHoldKind::Floor) && edge.bound.as_ref() == Some(&dep.current)
    });
    let effective_floor = if held_at_current {
        Some(dep.current.clone())
    } else {
        kept_edges
            .iter()
            .filter(|edge| matches!(edge.kind, GraphHoldKind::Floor))
            .filter_map(|edge| edge.bound.as_ref())
            .filter_map(|bound| {
                releases
                    .iter()
                    .find(|release| &release.version == bound)
                    .map(|release| (release.order.clone(), bound.clone()))
            })
            .max_by(|(a, _), (b, _)| a.cmp(b))
            .map(|(_, bound)| bound)
    };
    let effective_ceiling = kept_edges
        .iter()
        .any(|edge| matches!(edge.kind, GraphHoldKind::Ceiling))
        .then(|| dep.current.clone());
    let mut effective = dep.clone();
    effective.graph_floor = effective_floor;
    effective.graph_ceiling = effective_ceiling;
    EffectiveHold {
        dep: effective,
        discounted,
        kept: kept_edges,
    }
}

/// An exemption admits even releases whose index supplies no publish date.
pub(super) fn admitting_cutoff(window: &ResolvedWindow, now: Timestamp) -> Option<Timestamp> {
    (!window.is_exemption(now)).then(|| window.cutoff(now))
}

/// Builds a `fix` change that matures one dependency back to its selected target.
pub(super) fn fix_change(
    releases: &[Release],
    dep: &Dependency,
    target: Version,
    kind: UpdateKind,
) -> Change {
    Change {
        package: target_package_for(releases, dep, &target),
        from: dep.current.clone(),
        to: target,
        kind,
        downgrade: true,
        direct: dep.direct,
        members: dep.members.clone(),
    }
}

pub(super) fn target_package(
    package: &PackageId,
    current_major: &MajorKey,
    target_major: &MajorKey,
) -> PackageId {
    let suffix = &target_major.0;
    let is_path_major = |key: &str| key.starts_with('/') || key.starts_with('.');
    let name = if current_major.0 != target_major.0
        && (is_path_major(&current_major.0) || is_path_major(suffix))
    {
        let prefix = package
            .name
            .strip_suffix(&current_major.0)
            .unwrap_or(&package.name);
        format!("{prefix}{suffix}")
    } else {
        package.name.clone()
    };
    PackageId::new(package.tool, name, package.registry.clone())
}
