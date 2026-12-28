//! The locks of other projects, which an edit of one project's manifests must leave resolvable.
//!
//! A project's own resolver accepts an edit without reading the locks of the projects that resolve
//! against the edited manifest, so each trial that would commit is judged by those locks too.

use super::resilient_apply::rejection_explanation;
use super::upgrade::lock_report_path;
use super::workspace::diag_from_error;
use super::{ProjectCtx, SkippedInfo, Workspace};
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{CoreError, Diagnostic, ObservedLock, Result, SkipReason, ToolId};
use std::sync::Arc;

/// Every lock an edit of the run could break, as it was before the run changed anything.
#[derive(Clone, Default)]
pub(crate) struct ObservedLocks {
    locks: Arc<[ProjectLock]>,
}

struct ProjectLock {
    tool: ToolId,
    root: Utf8PathBuf,
    /// The lock as the report spells its path.
    path: String,
    lock: Box<dyn ObservedLock>,
}

impl Workspace {
    /// A warning names the lock a trial cannot check, even outside the run's selection.
    pub(super) fn observed_locks(
        &self,
        observations: impl Iterator<Item = (ProjectCtx, Result<Option<Box<dyn ObservedLock>>>)>,
    ) -> (ObservedLocks, Vec<Diagnostic>) {
        let mut locks = Vec::new();
        let mut warnings = Vec::new();
        for (pctx, observation) in observations {
            let Some(writer) = self.mutator(pctx.tool) else {
                continue;
            };
            let path = lock_report_path(&pctx, writer);
            match observation {
                Ok(Some(lock)) => locks.push(ProjectLock {
                    tool: pctx.tool,
                    root: pctx.project.root,
                    path,
                    lock,
                }),
                // The run reports an interruption once
                Ok(None) | Err(CoreError::Interrupted(_)) => {}
                Err(error) => {
                    let mut warning =
                        diag_from_error(&error, pctx.tool, pctx.rel_path.as_str(), None);
                    warning.message = format!(
                        "{path} is not checked against this run's edits of other projects: {}",
                        warning.message
                    );
                    warnings.push(warning);
                }
            }
        }
        (
            ObservedLocks {
                locks: locks.into(),
            },
            warnings,
        )
    }
}

impl ObservedLocks {
    /// Why `tool`'s project at `root` cannot take the files of `tree`, itself or a copy of it: the
    /// first other lock they leave unresolvable, or `None` when every one still resolves.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] when a check cannot run.
    pub(crate) async fn refusal(
        &self,
        tool: ToolId,
        root: &Utf8Path,
        tree: &Utf8Path,
    ) -> Result<Option<SkippedInfo>> {
        let others = self
            .locks
            .iter()
            .filter(|other| other.tool == tool && other.root != root);
        for other in others {
            if let Some(refusal) = other.lock.refusal(root, tree).await? {
                let explanation =
                    rejection_explanation(&refusal).unwrap_or_else(|| refusal.to_string());
                return Ok(Some(SkippedInfo {
                    reason: SkipReason::ResolverConflict,
                    message: format!("it leaves {} unresolvable: {explanation}", other.path),
                    offending: None,
                }));
            }
        }
        Ok(None)
    }
}
