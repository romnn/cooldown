//! The warnings that the tool can take back a security fix that the run brought into the lock.

use super::ProjectLock;
use cooldown_core::{Diagnostic, DiagnosticKind, ToolWrite, Version};
use jiff::{SignedDuration, Timestamp};

/// One warning for each release that fixes an advisory, is in the last lock of `evidence`'s trail
/// but not in the first, and is younger than the `age` that the tool is configured to require of
/// every release.
///
/// Which window admitted the release does not matter to the tool, nor whether a row can pair it
/// with the release it replaced.
pub(super) fn early_fix_warnings(
    evidence: &ProjectLock,
    writer: &dyn ToolWrite,
    age: SignedDuration,
    now: Timestamp,
) -> Vec<Diagnostic> {
    let Some(Ok((first, last))) = evidence.trail.as_ref().map(|trail| trail.ends()) else {
        return Vec::new();
    };
    let tool = evidence.tool;
    evidence
        .fixing_releases
        .iter()
        .filter_map(|((name, version), published_at)| {
            let accepted = published_at.checked_add(age).ok()?;
            let release = Version::new(version.clone());
            let holds = |image| writer.locks_advisory_release(image, name, &release);
            if accepted <= now || holds(last) != Some(true) || holds(first) == Some(true) {
                return None;
            }
            let message = format!(
                "{tool} is configured to require an age of {age}d, with no exception for a \
                 security fix: until {accepted}, a plain {tool} update can take {name} back from \
                 {version}, or fail",
                age = cooldown_core::duration::duration_as_days(age),
                accepted = accepted.strftime("%Y-%m-%d %H:%M UTC"),
            );
            Some(
                Diagnostic::new(DiagnosticKind::StricterNative, message)
                    .with_package(name)
                    .with_tool(tool.as_str())
                    .with_project(evidence.project.clone()),
            )
        })
        .collect()
}
