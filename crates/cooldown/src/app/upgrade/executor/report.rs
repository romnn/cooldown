use crate::app::{SkippedInfo, UpgradeItem};
use cooldown_core::{Change, Dependency, SkipReason, Status, ToolRead, WindowSpec};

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
        // The change itself stays on its major, so say which package would not.
        (SkipReason::NeedsMajor, Some(offending)) => {
            format!("needs --major: would move {offending} to another major")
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
        index: change.package.index().map(str::to_owned),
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

/// A declared companion still in cooldown at the exact version of a security fix.
/// The resolver still decides whether the packages can move together.
pub(super) fn cooling_companion(
    reader: &dyn ToolRead,
    change: &Change,
    graph: &[Dependency],
    judged: &[crate::app::FetchedRelease<super::Judged>],
    now: jiff::Timestamp,
) -> Option<String> {
    let companions = reader.release_companions(change, graph);
    judged
        .iter()
        .filter_map(|fact| {
            let dep = &fact.dependency;
            if !dep.direct || dep.current != change.from || !companions.contains(&dep.package) {
                return None;
            }
            let verdict = &fact.result.as_ref().ok()?.verdict;
            if verdict.status == Status::Held {
                return None;
            }
            let candidate = verdict.candidates.iter().find(|candidate| {
                candidate.version == change.to && candidate.status == Status::InCooldown
            })?;
            let published = candidate.published_at?;
            if matches!(candidate.window.spec, WindowSpec::Freeze(date) if published > date) {
                return None;
            }
            let WindowSpec::MinAge(age) = candidate.window.effective_spec(now) else {
                return None;
            };
            let matures = published.checked_add(age).ok()?;
            Some((matures, &dep.package.name))
        })
        .max()
        .map(|(matures, name)| {
            format!(
                "{name} {} matures on {} UTC",
                change.to,
                matures.strftime("%F")
            )
        })
}
