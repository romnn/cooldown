use crate::app::{SecurityInfo, SkippedInfo, UpgradeItem};
use cooldown_core::{
    BaselineViolation, Change, LockStatus, PackageId, SkipReason, ToolId, UpdateKind, Version,
};
use std::collections::{HashMap, HashSet};

/// One collapsed chain: the surviving row and the net fields recomputed for it.
struct CollapsedLeg {
    head: usize,
    net_to: String,
    downgrade: bool,
    kind: UpdateKind,
    security: Option<SecurityInfo>,
}

/// Collapses chronological version legs into the net rows present in the committed lock.
///
/// A transitive that moves from `1.0.44` to `1.0.46` and then reconciles to `1.0.45` must report
/// only `1.0.44` to `1.0.45`.
/// Contiguous chains keep coexisting version lines independent even when they share a package name
/// and registry.
/// A chain that returns to its starting version is removed because it has no net movement.
/// A chain that starts from a version the pass itself brought into the lock (`introduced`) is
/// removed too: the user never had that version, so a row from it would claim a move they never
/// saw. A package that joins the lock is left to the lock diff, as one that leaves it is.
///
/// Legs chain only across batches (`batch_of` yields each row's batch ordinal): one batch report
/// emits one row per copy, so two same-batch rows sharing a name and registry are *coexisting*
/// version lines whose simultaneous moves (`4.17.19 → 4.17.20` beside `4.17.20 → 4.17.21`) merely
/// happen to touch — chaining them would fabricate one net row and hide a copy that still exists.
///
/// Direction is recomputed from the first leg and the violations that existed before the batch.
/// Classification is recomputed through the adapter when it understands the collapsed endpoints.
/// Only applied version rows for the selected project and tool are eligible.
///
/// Returns the indices of the removed rows, ascending, so the caller can keep its batch
/// boundaries aligned with the rows that remain.
pub(in crate::app::upgrade) fn collapse_applied_legs(
    items: &mut Vec<UpgradeItem>,
    project: &str,
    tool: &str,
    prior_violations: &HashSet<BaselineViolation>,
    batch_of: impl Fn(usize) -> usize,
    classify_update_kind: impl Fn(&str, &str) -> Option<UpdateKind>,
    introduced: impl Fn(&UpgradeItem) -> bool,
) -> Vec<usize> {
    let mut groups: HashMap<(String, Option<String>), Vec<usize>> = HashMap::new();
    for (idx, item) in items.iter().enumerate() {
        let applied =
            item.edge.is_none() && item.applied && item.skipped.is_none() && item.error.is_none();
        if applied && item.project == project && item.tool == tool {
            groups
                .entry((item.name.clone(), item.registry.clone()))
                .or_default()
                .push(idx);
        }
    }
    let mut remove: HashSet<usize> = HashSet::new();
    // Store each chain's first leg and its recomputed net fields.
    let mut retarget: Vec<CollapsedLeg> = Vec::new();
    for indices in groups.values() {
        // Link a leg to the chain whose current target equals the leg's source.
        let mut chains: Vec<Vec<usize>> = Vec::new();
        for &idx in indices {
            let Some(from) = items.get(idx).map(|item| item.from.clone()) else {
                continue;
            };
            let slot = chains.iter_mut().find(|chain| {
                chain.last().is_some_and(|&tail| {
                    items
                        .get(tail)
                        .is_some_and(|tail_item| tail_item.to == from)
                        && batch_of(idx) > batch_of(tail)
                })
            });
            match slot {
                Some(chain) => chain.push(idx),
                None => chains.push(vec![idx]),
            }
        }
        for chain in &chains {
            let (Some(&first), Some(&last)) = (chain.first(), chain.last()) else {
                continue;
            };
            if items.get(first).is_some_and(&introduced) {
                remove.extend(chain.iter().copied());
                continue;
            }
            if first == last {
                // A single-leg chain already represents its net movement.
                continue;
            }
            let (Some(head), Some(net_to)) = (
                items.get(first),
                items.get(last).map(|item| item.to.clone()),
            ) else {
                continue;
            };
            if head.from == net_to {
                // A chain that returns to its source has no committed movement.
                remove.extend(chain.iter().copied());
                continue;
            }
            let downgrade = head.downgrade
                || prior_violations
                    .iter()
                    .any(|violation| violation_matches_report_row(violation, tool, head));
            let kind = classify_update_kind(&head.from, &net_to).unwrap_or(head.kind);
            // The security block describes the row's *target*, so it follows the net one — the
            // first leg's provenance would name a version this row no longer reports.
            let security = items.get(last).and_then(|item| item.security.clone());
            retarget.push(CollapsedLeg {
                head: first,
                net_to,
                downgrade,
                kind,
                security,
            });
            remove.extend(chain.iter().skip(1).copied());
        }
    }
    for leg in retarget {
        if let Some(head) = items.get_mut(leg.head) {
            head.to = leg.net_to;
            head.downgrade = leg.downgrade;
            head.kind = leg.kind;
            head.security = leg.security;
        }
    }
    if remove.is_empty() {
        return Vec::new();
    }
    *items = std::mem::take(items)
        .into_iter()
        .enumerate()
        .filter(|(idx, _)| !remove.contains(idx))
        .map(|(_, item)| item)
        .collect();
    let mut removed: Vec<usize> = remove.into_iter().collect();
    removed.sort_unstable();
    removed
}

/// Whether an applied row starts at a version the pass itself brought into the lock, as
/// [`collapse_applied_legs`] asks: `introduced` holds the pins the pass's graph reads found that its
/// first read did not.
///
/// A build-backend floor raise (`floor_moves`) is a manifest move that no graph read sees, so a
/// lock copy of the same name arriving at the old floor's version must not take its row with it.
pub(super) fn starts_at_introduced_pin(
    item: &UpgradeItem,
    tool: ToolId,
    introduced: &HashSet<(PackageId, Version)>,
    floor_moves: &HashSet<(PackageId, Version, Version)>,
) -> bool {
    let package = PackageId::new(tool, item.name.clone(), item.registry.clone());
    let from = Version::new(item.from.clone());
    let floor = (package, from, Version::new(item.to.clone()));
    if floor_moves.contains(&floor) {
        return false;
    }
    let (package, from, _) = floor;
    introduced.contains(&(package, from))
}

fn violation_matches_report_row(
    violation: &BaselineViolation,
    tool: &str,
    item: &UpgradeItem,
) -> bool {
    violation.package.tool.as_str() == tool
        && violation.package.name == item.name
        && violation.package.registry == item.registry
        && violation.version.as_str() == item.from
}

pub(super) const fn combine_lock_status(
    current: Option<LockStatus>,
    next: LockStatus,
) -> LockStatus {
    match (current, next) {
        (Some(LockStatus::Stale), _) | (_, LockStatus::Stale) => LockStatus::Stale,
        (Some(LockStatus::Unknown), _) | (_, LockStatus::Unknown) => LockStatus::Unknown,
        _ => LockStatus::Current,
    }
}

/// Builds the user-facing message for a skipped version change.
///
/// A graph ceiling, or a resolver conflict an adapter could still pin on another package, names
/// that package because it is the actionable reason the candidate cannot land.
/// Other skips retain the message owned by their typed reason.
pub(super) fn conflict_skip_message(
    reason: SkipReason,
    offending: Option<&str>,
    changed: &str,
) -> String {
    match (reason, offending) {
        // A self-conflict keeps the reason's own message because it has no distinct blocker.
        (SkipReason::ResolverConflict | SkipReason::GraphCeilingHeld, Some(offending))
            if offending != changed =>
        {
            format!("held: conflicts with {offending}")
        }
        // The adapter normally supplies the peer's verbatim range, making this a fallback.
        (SkipReason::PeerHeld, Some(offending)) => {
            format!("held: {offending} declares an incompatible peer range")
        }
        // Name the stuck transitive so the user knows what to baseline or wait out.
        (SkipReason::TransitiveInCooldown, Some(offending)) => {
            format!("{} ({offending})", reason.message())
        }
        // Name the capped package the change would lift, since its ceiling is the one to raise.
        (SkipReason::MaxMajorHeld, Some(offending)) if offending != changed => {
            format!(
                "held: would lift {offending} above its configured max-major; raise it in cooldown.toml to adopt"
            )
        }
        _ => reason.message().to_string(),
    }
}

pub(in crate::app::upgrade) fn plan_item(
    change: &Change,
    project: &str,
    tool: &str,
    applied: bool,
    skipped: Option<SkippedInfo>,
) -> UpgradeItem {
    UpgradeItem {
        name: change.package.name.clone(),
        tool: tool.to_string(),
        project: project.to_string(),
        direct: change.direct,
        downgrade: change.downgrade,
        members: change.members.clone(),
        registry: change.package.registry.clone(),
        from: change.from.to_string(),
        to: change.to.to_string(),
        kind: change.kind,
        applied,
        skipped,
        error: None,
        edge: None,
        security: None,
    }
}
