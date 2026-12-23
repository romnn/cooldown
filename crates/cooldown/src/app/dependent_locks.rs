//! The locks of other projects, which an edit of one project's manifests must leave resolvable.
//!
//! A project's own resolver accepts an edit without reading the locks of the projects that resolve
//! against the edited manifest, so each trial that would commit is judged by those locks too.

use super::lanes::LaneAccess;
use super::resilient_apply::rejection_explanation;
use super::upgrade::{lock_report_path, tools_with_several_projects};
use super::workspace::diag_from_error;
use super::{ProjectCtx, RunOpts, SkippedInfo, Workspace};
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{CoreError, Diagnostic, ObservedLock, Result, SkipReason, ToolId, ToolRead};
use std::collections::HashSet;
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
    /// Observes the locks an edit of this run could break, those of projects outside its scope
    /// included, with a warning for each one that cannot be read.
    pub(crate) async fn observe_locks(&self, opts: &RunOpts) -> (ObservedLocks, Vec<Diagnostic>) {
        let in_scope: HashSet<ToolId> = self.scoped_projects(opts).map(|pctx| pctx.tool).collect();
        // A lone project has no other lock to break
        let several = tools_with_several_projects(self.projects().iter().map(|pctx| pctx.tool));
        let eligible = self.projects().iter().filter(|pctx| {
            in_scope.contains(&pctx.tool)
                && several.contains(&pctx.tool)
                && self
                    .adapter(pctx.tool)
                    .is_some_and(ToolRead::locks_read_other_projects)
        });
        let run = self.owned_run(opts);
        let observed = self
            .lanes_over(eligible, opts, LaneAccess::Shared)
            .run(|pctx| {
                let (run, pctx) = (Arc::clone(&run), pctx.clone());
                async move { run.workspace.observe_project_lock(&pctx).await }
            })
            .await;
        let mut locks = Vec::new();
        let mut warnings = Vec::new();
        for observed in observed.into_iter().flatten() {
            match observed {
                Ok(lock) => locks.push(lock),
                Err(warning) => warnings.push(warning),
            }
        }
        let locks = locks.into();
        (ObservedLocks { locks }, warnings)
    }

    /// `pctx`'s lock, a warning when it cannot be read, or `None` when no edit can break it.
    async fn observe_project_lock(
        &self,
        pctx: &ProjectCtx,
    ) -> Option<std::result::Result<ProjectLock, Diagnostic>> {
        let (reader, writer) = (self.adapter(pctx.tool)?, self.mutator(pctx.tool)?);
        let observed = match self.project_read_guard(pctx).await {
            Ok(_guard) => reader.observe_lock(&pctx.project).await,
            Err(error) => Err(error),
        };
        let path = lock_report_path(pctx, writer);
        match observed {
            Ok(lock) => Some(Ok(ProjectLock {
                tool: pctx.tool,
                root: pctx.project.root.clone(),
                path,
                lock: lock?,
            })),
            // The run reports an interruption once
            Err(CoreError::Interrupted(_)) => None,
            Err(error) => {
                let mut warning = diag_from_error(&error, pctx.tool, pctx.rel_path.as_str(), None);
                warning.message = format!(
                    "{path} is not checked against this run's edits of other projects: {}",
                    warning.message
                );
                Some(Err(warning))
            }
        }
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
