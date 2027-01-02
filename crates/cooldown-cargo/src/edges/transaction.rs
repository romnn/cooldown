//! Owns reversible edge-correction probes inside a disposable Cargo project.

use camino::Utf8Path;
use cooldown_core::{CoreError, ProjectMutationFile, ProjectMutationState, Result};
use std::future::Future;

/// A reversible lock correction whose entire lifetime stays inside a disposable project copy.
///
/// Every lock it installs or puts back goes through the carried mutation state, so the state
/// follows each correction exactly and a lock someone else changed is never written over.
/// A candidate is installed with a checked write of the whole write set, while putting back an
/// earlier lock checks the lock alone: a manifest someone saved while Cargo verified the
/// candidate stays theirs, and the candidate, still cooldown's own, is still taken back.
pub(super) struct SpeculativeLockTransaction<'s> {
    owned: &'s mut ProjectMutationState,
    lock_path: camino::Utf8PathBuf,
    original_lock: String,
    current_lock: String,
    staged_lock: Option<String>,
    /// The state's entry for the lock the transaction started from, which a rollback restores.
    original_entry: ProjectMutationFile,
    /// The state's entry for the last accepted lock, which a rejection restores.
    current_entry: ProjectMutationFile,
}

impl<'s> SpeculativeLockTransaction<'s> {
    /// Starts with `candidate_lock` installed as the pending decision.
    pub(super) fn begin(
        owned: &'s mut ProjectMutationState,
        lock_path: &Utf8Path,
        original_lock: &str,
        candidate_lock: &str,
    ) -> Result<Self> {
        ensure_lock_equals(
            lock_path,
            original_lock,
            "starting an edge-correction probe",
        )?;
        let original_entry = lock_entry(owned)?;
        write_lock(owned, candidate_lock)?;
        ensure_lock_equals(
            lock_path,
            candidate_lock,
            "staging an edge-correction probe",
        )?;
        Ok(SpeculativeLockTransaction {
            owned,
            lock_path: lock_path.to_owned(),
            original_lock: original_lock.to_string(),
            current_lock: original_lock.to_string(),
            staged_lock: Some(candidate_lock.to_string()),
            current_entry: original_entry.clone(),
            original_entry,
        })
    }

    /// Installs another candidate from the last accepted or rejected state.
    pub(super) fn stage(&mut self, candidate_lock: &str) -> Result<()> {
        if self.staged_lock.is_some() {
            return Err(CoreError::System(
                "cannot stage a Cargo.lock candidate while another is awaiting a decision"
                    .to_string(),
            ));
        }
        ensure_lock_equals(
            &self.lock_path,
            &self.current_lock,
            "preparing an edge-correction probe",
        )?;
        write_lock(self.owned, candidate_lock)?;
        ensure_lock_equals(
            &self.lock_path,
            candidate_lock,
            "staging an edge-correction probe",
        )?;
        self.staged_lock = Some(candidate_lock.to_string());
        Ok(())
    }

    /// Runs `command`, a Cargo resolve of the staged candidate, whose lock becomes the candidate.
    ///
    /// # Errors
    ///
    /// Returns what [`ProjectMutationState::run_native`] returns, the command's own result inside.
    pub(super) async fn resolve<T>(
        &mut self,
        command: impl Future<Output = Result<T>>,
    ) -> Result<Result<T>> {
        let resolved = self
            .owned
            .run_native(&[Utf8Path::new("Cargo.lock")], command, |_| true)
            .await;
        // A conflict over another file still leaves the lock Cargo wrote, which a rollback takes back.
        let lock = lock_entry(self.owned)?;
        let lock = lock.contents().unwrap_or_default();
        self.staged_lock = Some(
            String::from_utf8(lock.to_vec())
                .map_err(|error| CoreError::LockUnreadable(error.to_string()))?,
        );
        resolved
    }

    /// The candidate awaiting a decision.
    pub(super) fn staged(&self) -> Result<&str> {
        self.staged_lock
            .as_deref()
            .ok_or_else(|| CoreError::System("no staged Cargo.lock candidate to read".to_string()))
    }

    /// Accepts the staged bytes only when they are still the verified live lock.
    pub(super) fn accept(&mut self) -> Result<()> {
        let candidate = self.staged_lock.as_ref().ok_or_else(|| {
            CoreError::System("no staged Cargo.lock candidate to accept".to_string())
        })?;
        ensure_lock_equals(
            &self.lock_path,
            candidate,
            "accepting the verified edge correction",
        )?;
        self.current_lock.clone_from(candidate);
        self.current_entry = lock_entry(self.owned)?;
        self.staged_lock = None;
        Ok(())
    }

    /// Rejects the staged bytes and restores the last accepted state after checking for drift.
    pub(super) fn reject(&mut self) -> Result<()> {
        let candidate = self.staged_lock.as_ref().ok_or_else(|| {
            CoreError::System("no staged Cargo.lock candidate to reject".to_string())
        })?;
        ensure_lock_equals(
            &self.lock_path,
            candidate,
            "rejecting an unverified edge correction",
        )?;
        self.owned.restore_file(&self.current_entry)?;
        ensure_lock_equals(
            &self.lock_path,
            &self.current_lock,
            "restoring the prior edge-correction state",
        )?;
        self.staged_lock = None;
        Ok(())
    }

    /// Verifies that no pending decision remains in the disposable copy.
    pub(super) fn commit(&mut self) -> Result<()> {
        if self.staged_lock.is_some() {
            return Err(CoreError::System(
                "cannot commit a Cargo.lock transaction with an undecided candidate".to_string(),
            ));
        }
        ensure_lock_equals(
            &self.lock_path,
            &self.current_lock,
            "committing the verified edge correction",
        )?;
        Ok(())
    }

    /// Restores the transaction-start lock after checking the live candidate for drift.
    pub(super) fn rollback(&mut self) -> Result<()> {
        let expected = self
            .staged_lock
            .as_deref()
            .unwrap_or(self.current_lock.as_str());
        ensure_lock_equals(
            &self.lock_path,
            expected,
            "rolling back the edge-correction probe",
        )?;
        if expected != self.original_lock {
            self.owned.restore_file(&self.original_entry)?;
        }
        ensure_lock_equals(
            &self.lock_path,
            &self.original_lock,
            "finishing edge-correction rollback",
        )?;
        self.current_lock.clone_from(&self.original_lock);
        self.current_entry = self.original_entry.clone();
        self.staged_lock = None;
        Ok(())
    }
}

fn write_lock(owned: &mut ProjectMutationState, lock: &str) -> Result<()> {
    owned.write_owned(Utf8Path::new("Cargo.lock"), lock.as_bytes())
}

/// What `owned` expects the lock to hold.
fn lock_entry(owned: &ProjectMutationState) -> Result<ProjectMutationFile> {
    owned
        .file(Utf8Path::new("Cargo.lock"))
        .cloned()
        .ok_or_else(|| {
            CoreError::LockConflict(
                "Cargo.lock is not in the mutation write set; corrected none of its edges"
                    .to_string(),
            )
        })
}

fn ensure_lock_equals(lock_path: &Utf8Path, expected: &str, transition: &str) -> Result<()> {
    if std::fs::read_to_string(lock_path)? == expected {
        return Ok(());
    }
    Err(CoreError::LockConflict(format!(
        "Cargo.lock changed independently while {transition}; left the disposable project untouched"
    )))
}
