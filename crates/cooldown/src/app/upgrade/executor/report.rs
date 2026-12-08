use crate::app::{SkippedInfo, UpgradeItem};
use cooldown_core::{Change, LockStatus, SkipReason};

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
        made_room_for: None,
    }
}
