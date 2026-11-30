//! The write-set state a Cargo apply carries from its prepared journal to its finished attempt.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, MutexGuard, PoisonError};

use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{CoreError, Project, ProjectMutationJournal, ProjectMutationState, Result};

/// The only file a Cargo command, or cooldown's correction of its edges, writes.
const CARGO_LOCK: &str = "Cargo.lock";

/// What cooldown expects an apply's write set to hold, which only the apply's own steps advance.
///
/// It starts from the prepared journal's preimage and moves through checked writes
/// ([`Self::write`]), checked restores of a checkpoint taken from it ([`Self::restore`]), and the
/// lock a Cargo command or a correction of its edges wrote ([`Self::run_cargo`],
/// [`Self::run_lock_correction`]), never through a read of the disk.
/// A rollback against it therefore refuses to overwrite a change someone else made while the
/// apply ran, on the in-place path a platform without recovery authority takes as on a staged
/// copy.
/// Every write and restore first revalidates the project against the journal.
///
/// The apply's steps pass their context by copy, so they share the state through `&self`, and
/// each step holds it only for its own duration.
pub(super) struct ExpectedState<'a> {
    project: &'a Project,
    journal: &'a ProjectMutationJournal,
    state: Mutex<Option<ProjectMutationState>>,
}

impl<'a> ExpectedState<'a> {
    /// The prepared state of `journal`, the write set of an apply to `project`.
    pub(super) fn prepared(
        project: &'a Project,
        journal: &'a ProjectMutationJournal,
    ) -> Result<Self> {
        Ok(ExpectedState {
            project,
            journal,
            state: Mutex::new(Some(journal.state_for(journal)?)),
        })
    }

    /// The state the apply's steps left, which its finished attempt hands back.
    pub(super) fn into_inner(self) -> Result<ProjectMutationState> {
        self.state
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .ok_or_else(in_use)
    }

    /// Writes `contents` to the write-set file at `path` as
    /// [`ProjectMutationState::write_owned`] does.
    pub(super) fn write(&self, path: &Utf8Path, contents: &[u8]) -> Result<()> {
        self.journal.validate_project(&self.project.root)?;
        self.with(|state| state.write_owned(path, contents))
    }

    /// A writer for the manifest rewrites, which takes each manifest's project-relative path and
    /// new text to [`Self::write`].
    pub(super) fn writer(&self) -> impl FnMut(&Utf8Path, &str) -> Result<()> + '_ {
        |path, text| self.write(path, text.as_bytes())
    }

    /// A checkpoint of the write-set files at `paths` holding the bytes this state expects there,
    /// which [`Self::restore`] puts back.
    ///
    /// The bytes come from this state rather than the disk, so a change someone else made before
    /// the checkpoint is never taken for one to restore.
    pub(super) fn checkpoint(
        &self,
        paths: impl IntoIterator<Item = Utf8PathBuf>,
    ) -> Result<ProjectMutationJournal> {
        let root = &self.project.root;
        let files = self.with(|state| {
            paths
                .into_iter()
                .map(|path| {
                    state.file(&path).cloned().ok_or_else(|| {
                        CoreError::LockConflict(format!(
                            "{} is not in the mutation write set; took no checkpoint of it",
                            root.join(&path)
                        ))
                    })
                })
                .collect::<Result<Vec<_>>>()
        })?;
        ProjectMutationJournal::from_snapshot(root, files)
    }

    /// Puts `checkpoint` back while every file of it still holds what this state expects there,
    /// as [`ProjectMutationState::restore_journal`] does, so a change someone else made since is
    /// kept rather than overwritten.
    pub(super) fn restore(&self, checkpoint: &ProjectMutationJournal) -> Result<()> {
        self.journal.validate_project(&self.project.root)?;
        self.with(|state| state.restore_journal(checkpoint))
    }

    /// Runs `command`, a Cargo command, which may write the lock and nothing else, as
    /// [`ProjectMutationState::run_native`] runs a native step.
    ///
    /// Every lock change the command leaves is Cargo's, even when it fails: Cargo writes the lock
    /// of a resolve it then fails to finish, which a later restore of a checkpoint puts back.
    ///
    /// # Errors
    ///
    /// Returns what [`ProjectMutationState::run_native`] returns, the command's own result inside.
    pub(super) fn run_cargo<T>(
        &self,
        command: impl Future<Output = Result<T>>,
    ) -> impl Future<Output = Result<Result<T>>> {
        self.run_on_lock(Box::pin(command), |_| true)
    }

    /// Runs `correction`, a step of cooldown's own that may rewrite the lock and nothing else,
    /// as [`ProjectMutationState::run_native`] runs a native step.
    ///
    /// Only a correction that succeeded wrote the lock: a failed one puts its starting lock back,
    /// so a lock it leaves changed is a conflict.
    ///
    /// # Errors
    ///
    /// Returns what [`ProjectMutationState::run_native`] returns, the correction's own result
    /// inside.
    pub(super) fn run_lock_correction<T>(
        &self,
        correction: impl Future<Output = Result<T>>,
    ) -> impl Future<Output = Result<Result<T>>> {
        self.run_on_lock(Box::pin(correction), Result::is_ok)
    }

    /// Runs `step` as [`Self::run_cargo`] does, counting the lock as written when `wrote` accepts
    /// its result.
    ///
    /// The step arrives boxed, so the apply's futures carry one pointer per step rather than the
    /// step's whole future.
    async fn run_on_lock<T>(
        &self,
        step: Pin<Box<impl Future<Output = Result<T>>>>,
        wrote: impl FnOnce(&Result<T>) -> bool,
    ) -> Result<Result<T>> {
        let mut state = self.lock().take().ok_or_else(in_use)?;
        let result = state
            .run_native(&[Utf8Path::new(CARGO_LOCK)], step, wrote)
            .await;
        *self.lock() = Some(state);
        result
    }

    fn with<T>(&self, step: impl FnOnce(&mut ProjectMutationState) -> Result<T>) -> Result<T> {
        step(self.lock().as_mut().ok_or_else(in_use)?)
    }

    fn lock(&self) -> MutexGuard<'_, Option<ProjectMutationState>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The state is out only while a step that writes the lock runs, which never starts another step.
fn in_use() -> CoreError {
    CoreError::LockConflict(
        "a Cargo apply step ran while another held the expected project state".to_string(),
    )
}
