//! The warnings that a run moved a package away from a release fixing an advisory, decided from
//! the lock the run leaves.
//!
//! That a committed change moved away from a fix is a fact of its batch, but the warning also
//! says the fix is no longer locked, which only the run's last image of the lock can tell: a later
//! step or rerun may lock the release again, and another copy may still bind it.
//! So each batch records only its departures ([`AbandonedFix`]), and the run's end asks the writer
//! whether that image still locks each fixed release
//! ([`ToolWrite::locks_advisory_release`]).

use super::{LockBytes, ProjectLock};
use camino::Utf8PathBuf;
use cooldown_core::{Diagnostic, DiagnosticKind, FileImages, PackageId, ToolWrite, Version};

/// A committed change that moved a package away from a release fixing an advisory.
///
/// The batch's outcome carries it until the run accepts the batch, so a trial the run restores
/// discards it with the outcome.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app::upgrade) struct AbandonedFix {
    pub(in crate::app::upgrade) package: PackageId,
    /// The release the change moved away from.
    pub(in crate::app::upgrade) fixed: Version,
    /// What the change did, naming the advisories `fixed` fixes, such as `the resolve rolled t
    /// back from 1.0.2 — the fix for GHSA-x — to 1.0.1`.
    pub(in crate::app::upgrade) step: String,
}

/// The warning that `steps`, the changes that moved `package` away from its fixed release
/// `fixed`, left the fix behind, or `None` when `held` says the lock the run leaves still holds
/// it.
///
/// `held` is `None` when cooldown cannot tell, and the warning then says so instead of claiming
/// the fix is gone.
/// A dry run's warning speaks in the conditional, like its steps.
pub(in crate::app::upgrade) fn fix_loss_warning(
    package: &PackageId,
    fixed: &Version,
    steps: &[&str],
    held: Option<bool>,
    dry_run: bool,
) -> Option<Diagnostic> {
    let outcome = match held {
        Some(true) => return None,
        Some(false) if dry_run => {
            "the fix would no longer be locked (pin or `baseline` it to keep it)".to_owned()
        }
        Some(false) => "the fix is no longer locked (pin or `baseline` it to keep it)".to_owned(),
        None if dry_run => format!(
            "cooldown could not confirm whether the final lock would still hold {} {fixed}",
            package.name
        ),
        None => format!(
            "cooldown could not confirm whether the final lock still holds {} {fixed}",
            package.name
        ),
    };
    Some(
        Diagnostic::new(
            DiagnosticKind::AdvisoryRollback,
            format!("{}; {outcome}", steps.join("; ")),
        )
        .with_package(&package.name),
    )
}

/// The warnings of the fixes `evidence` records, one per fixed release of a package with every
/// change that moved away from it, each decided from `last`, the lock the run leaves.
///
/// `last` is `None` where no read confirmed that lock, such as for a trail broken by a change
/// cooldown did not make, and the warnings then say the fix could not be confirmed gone, as do
/// those of a writer that cannot read its lock's releases.
pub(in crate::app::upgrade) fn fix_loss_warnings(
    evidence: &ProjectLock,
    last: Option<&LockBytes>,
    writer: &dyn ToolWrite,
    dry_run: bool,
) -> Vec<Diagnostic> {
    let fixes = &evidence.abandoned_fixes;
    if fixes.is_empty() {
        return Vec::new();
    }
    let same = |a: &AbandonedFix, b: &AbandonedFix| a.package == b.package && a.fixed == b.fixed;
    let mut releases: Vec<&AbandonedFix> = Vec::new();
    for fix in fixes {
        if !releases.iter().any(|release| same(release, fix)) {
            releases.push(fix);
        }
    }
    let last =
        last.map(|last| FileImages::from([(Utf8PathBuf::from(evidence.lock), last.clone())]));
    releases
        .into_iter()
        .filter_map(|release| {
            let mut steps: Vec<&str> = Vec::new();
            for fix in fixes.iter().filter(|fix| same(release, fix)) {
                if !steps.contains(&fix.step.as_str()) {
                    steps.push(&fix.step);
                }
            }
            let held = last.as_ref().and_then(|image| {
                writer.locks_advisory_release(image, &release.package.name, &release.fixed)
            });
            fix_loss_warning(&release.package, &release.fixed, &steps, held, dry_run)
        })
        .map(|warning| {
            warning
                .with_tool(evidence.tool.as_str())
                .with_project(evidence.project.clone())
        })
        .collect()
}
