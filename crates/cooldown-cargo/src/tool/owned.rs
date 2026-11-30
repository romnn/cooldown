//! The steps through which a Cargo apply advances the project state it carries.
//!
//! An apply starts from the prepared journal's preimage and advances that state only through its
//! own checked writes and restores and through the lock each Cargo command wrote, never through a
//! read of the disk.
//! A rollback against it therefore refuses to overwrite a change someone else made while the
//! apply ran, on the in-place path a platform without recovery authority takes as on a staged
//! copy.

use std::future::Future;

use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{CoreError, Project, ProjectMutationJournal, ProjectMutationState, Result};

/// Runs `command`, a Cargo command, which may write the lock and nothing else, as
/// [`ProjectMutationState::run_native`] runs a native step.
///
/// Every lock change the command leaves is Cargo's, even when it fails: Cargo writes the lock of a
/// resolve it then fails to finish, which a later restore of a checkpoint puts back.
/// The command stays on the heap, so the apply's futures carry one pointer per Cargo command
/// rather than the command's whole future.
///
/// # Errors
///
/// Returns what [`ProjectMutationState::run_native`] returns, the command's own result inside.
pub(super) fn run_cargo<T>(
    owned: &mut ProjectMutationState,
    command: impl Future<Output = Result<T>>,
) -> impl Future<Output = Result<Result<T>>> {
    let command = Box::pin(command);
    async move {
        owned
            .run_native(&[Utf8Path::new("Cargo.lock")], command, |_| true)
            .await
    }
}

/// A writer for the manifest rewrites, which writes each manifest's new text through `owned` while
/// `journal` still validates `project`.
pub(super) fn owned_writer<'a>(
    project: &'a Project,
    journal: &'a ProjectMutationJournal,
    owned: &'a mut ProjectMutationState,
) -> impl FnMut(&Utf8Path, &str) -> Result<()> + 'a {
    move |path, text| {
        journal.validate_project(&project.root)?;
        owned.write_owned(path, text.as_bytes())
    }
}

/// A checkpoint of the write-set files at `paths` holding the bytes `owned` expects there, which
/// [`restore_checkpoint`] puts back.
///
/// The bytes come from the state rather than the disk, so a change someone else made before the
/// checkpoint is never taken for one to restore.
pub(super) fn checkpoint(
    project: &Project,
    owned: &ProjectMutationState,
    paths: impl IntoIterator<Item = Utf8PathBuf>,
) -> Result<ProjectMutationJournal> {
    let files = paths
        .into_iter()
        .map(|path| {
            owned.file(&path).cloned().ok_or_else(|| {
                CoreError::LockConflict(format!(
                    "{} is not in the mutation write set; took no checkpoint of it",
                    project.root.join(&path)
                ))
            })
        })
        .collect::<Result<Vec<_>>>()?;
    ProjectMutationJournal::from_snapshot(&project.root, files)
}

/// Puts `checkpoint` back while `journal` still validates `project` and every file of the
/// checkpoint holds what `owned` expects there, so a change someone else made since is kept
/// rather than overwritten.
pub(super) fn restore_checkpoint(
    project: &Project,
    journal: &ProjectMutationJournal,
    owned: &mut ProjectMutationState,
    checkpoint: &ProjectMutationJournal,
) -> Result<()> {
    journal.validate_project(&project.root)?;
    owned.restore_journal(checkpoint)
}
