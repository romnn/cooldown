//! The warnings that the tool itself still refuses a security fix the run landed early, decided
//! from the lock the run leaves.

use super::{LockBytes, ProjectLock};
use camino::Utf8PathBuf;
use cooldown_core::{Diagnostic, DiagnosticKind, FileImages, PackageId, ToolWrite, Version};
use jiff::{SignedDuration, Timestamp};

/// A release that the run planned because the security window admits it.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app::upgrade) struct EarlyFix {
    pub(in crate::app::upgrade) package: PackageId,
    pub(in crate::app::upgrade) version: Version,
    pub(in crate::app::upgrade) published_at: Timestamp,
}

/// One warning for each early fix of `evidence` that `last`, the lock the run leaves, holds and
/// that is younger than `age`, which the tool requires of every release.
pub(super) fn early_fix_warnings(
    evidence: &ProjectLock,
    last: Option<&LockBytes>,
    writer: &dyn ToolWrite,
    age: SignedDuration,
    now: Timestamp,
) -> Vec<Diagnostic> {
    let Some(last) = last else {
        return Vec::new();
    };
    let image = FileImages::from([(Utf8PathBuf::from(evidence.lock), last.clone())]);
    let tool = evidence.tool;
    let mut warned: Vec<&EarlyFix> = Vec::new();
    for fix in &evidence.early_fixes {
        let held = writer.locks_advisory_release(&image, &fix.package.name, &fix.version);
        if held == Some(true) && !warned.contains(&fix) {
            warned.push(fix);
        }
    }
    warned
        .into_iter()
        .filter_map(|fix| {
            let accepted = fix.published_at.checked_add(age).ok()?;
            (accepted > now).then(|| {
                Diagnostic::new(
                    DiagnosticKind::StricterNative,
                    format!(
                        "{tool} has no exception for a security fix and requires an age of {age}d: \
                         until {accepted}, a plain {tool} update takes {name} back from {version}, \
                         or fails where a requirement needs it",
                        age = cooldown_core::duration::duration_as_days(age),
                        accepted = accepted.strftime("%Y-%m-%d"),
                        name = fix.package.name,
                        version = fix.version,
                    ),
                )
                .with_package(&fix.package.name)
                .with_tool(tool.as_str())
                .with_project(evidence.project.clone())
            })
        })
        .collect()
}
