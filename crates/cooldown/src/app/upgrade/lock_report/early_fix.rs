//! The warnings that the tool can take back a security fix the run landed early.

use super::{ProjectLock, is_applied_version_row, of_project};
use crate::app::UpgradeItem;
use cooldown_core::{Diagnostic, DiagnosticKind, PackageId, Version};
use jiff::{SignedDuration, Timestamp};
use std::collections::BTreeSet;

/// One warning for each security fix that a row of `evidence`'s project lands before the `age` that
/// the tool is configured to require of every release.
pub(super) fn early_fix_warnings(
    items: &[UpgradeItem],
    evidence: &ProjectLock,
    age: SignedDuration,
    now: Timestamp,
) -> Vec<Diagnostic> {
    let ProjectLock { tool, project, .. } = evidence;
    let mut warned = BTreeSet::new();
    items
        .iter()
        .filter(|item| of_project(item, *tool, project) && is_applied_version_row(item))
        .filter_map(|item| {
            let package = PackageId::new(*tool, item.name.clone(), item.registry.clone());
            let landed = (package, Version::new(item.to.clone()));
            let accepted = evidence.early_fixes.get(&landed)?.checked_add(age).ok()?;
            (accepted > now && warned.insert((&item.name, &item.to))).then(|| {
                Diagnostic::new(
                    DiagnosticKind::StricterNative,
                    format!(
                        "{tool} is configured to require an age of {age}d, with no exception for a \
                         security fix: until {accepted}, a plain {tool} update can take {name} back \
                         from {version}, or fail",
                        age = cooldown_core::duration::duration_as_days(age),
                        accepted = accepted.strftime("%Y-%m-%d"),
                        name = item.name,
                        version = item.to,
                    ),
                )
                .with_package(&item.name)
                .with_tool(tool.as_str())
                .with_project(project.clone())
            })
        })
        .collect()
}
