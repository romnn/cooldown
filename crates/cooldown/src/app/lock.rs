//! Shared read and exclusive write access for project and repository package-manager resources.

use cooldown_core::fs::{
    ManifestFamily, ProjectCoordination, ProjectReadLease, ProjectWriteLease,
    RepositoryResourceReadLease, RepositoryResourceWriteLease,
};
use cooldown_core::{CoreError, ToolId};
#[cfg(unix)]
use std::collections::HashSet;
#[cfg(unix)]
use std::fs::TryLockError;
#[cfg(any(unix, test))]
use std::fs::{File, OpenOptions};
#[cfg(unix)]
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(any(unix, test))]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::{Mutex, OnceLock};
#[cfg(unix)]
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
const STALE_LOCK_AGE: Duration = Duration::from_hours(720);
#[cfg(unix)]
const STALE_COLLECTION_INTERVAL: Duration = Duration::from_hours(24);

/// The target-derived directory where every process rendezvouses for project access.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
struct CoordinationRoot(PathBuf);

#[cfg(test)]
impl CoordinationRoot {
    fn resolve(target: &camino::Utf8Path) -> Result<(Self, camino::Utf8PathBuf), CoreError> {
        let coordination = ProjectCoordination::resolve(target)?;
        Ok((
            CoordinationRoot(coordination.directory().to_owned()),
            coordination.project().to_owned(),
        ))
    }

    #[cfg(test)]
    fn project_lock(&self, project: &camino::Utf8Path) -> PathBuf {
        self.0
            .join(cooldown_core::fs::project_lease_name(project, &family()))
    }
}

/// Holds an OS-backed shared lock for project reads.
#[derive(Debug)]
pub(crate) struct ProjectReadGuard {
    lease: ProjectReadLease,
}

/// Holds an OS-backed exclusive lock for project mutations.
#[derive(Debug)]
pub(crate) struct ProjectWriteGuard {
    lease: ProjectWriteLease,
}

/// Holds an OS-backed shared lock for one repository-wide tool resource.
#[derive(Debug)]
pub(crate) struct RepoToolReadGuard {
    #[expect(dead_code, reason = "the field keeps the repository read lease alive")]
    lease: RepositoryResourceReadLease,
}

/// Holds an OS-backed exclusive lock for one repository-wide tool resource.
#[derive(Debug)]
pub(crate) struct RepoToolWriteGuard {
    #[expect(dead_code, reason = "the field keeps the repository write lease alive")]
    lease: RepositoryResourceWriteLease,
}

/// Holds every shared lease needed to read one project's package-manager state.
#[derive(Debug)]
pub(crate) struct ProjectAccessReadGuard {
    // Field order captures final evidence before either access lease is released.
    evidence: Option<super::evidence::Session>,
    #[expect(dead_code, reason = "the field keeps the repository read lease alive")]
    repo: Option<RepoToolReadGuard>,
    project: ProjectReadGuard,
}

/// Holds every exclusive/shared lease needed to mutate one project's package-manager state.
#[derive(Debug)]
pub(crate) struct ProjectAccessWriteGuard {
    // Field order captures final evidence before either access lease is released.
    evidence: Option<super::evidence::Session>,
    #[expect(dead_code, reason = "the field keeps the repository read lease alive")]
    repo: Option<RepoToolReadGuard>,
    project: ProjectWriteGuard,
    shared: Vec<SharedFileWriteGuard>,
}

/// Holds the exclusive lease on one file that projects beyond the leased one may rewrite; see
/// [`ToolWrite::shared_write_files`](cooldown_core::ToolWrite::shared_write_files).
#[derive(Debug)]
struct SharedFileWriteGuard {
    /// The file's path as [`cooldown_core::canonical_shared_file`] spells it.
    path: camino::Utf8PathBuf,
    #[expect(dead_code, reason = "the field keeps the shared file's lease alive")]
    lease: ProjectWriteGuard,
}

impl SharedFileWriteGuard {
    /// Leases `path` as the family named by its file name at its parent directory, so every
    /// process resolving one file to one canonical spelling meets on one lease.
    fn acquire(path: camino::Utf8PathBuf) -> Result<Self, CoreError> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(CoreError::Filesystem(format!(
                "shared mutation file {path} has no parent directory"
            )));
        };
        let lease = ProjectWriteGuard::acquire(parent, &ManifestFamily::named(name))?;
        Ok(SharedFileWriteGuard { path, lease })
    }
}

impl ProjectReadGuard {
    /// Acquires shared access to `family`'s state at `root`, waiting per
    /// [`LockWait::default`](cooldown_core::fs::LockWait) while a writer of that family owns
    /// the project.
    pub(crate) fn acquire(
        root: &camino::Utf8Path,
        family: &ManifestFamily,
    ) -> Result<Self, CoreError> {
        let coordination = project_coordination(root)?;
        Ok(ProjectReadGuard {
            lease: ProjectReadLease::acquire_coordination(coordination, family)?,
        })
    }

    /// Returns the coordination identity captured by this shared lease.
    pub(crate) fn coordination(&self) -> &ProjectCoordination {
        self.lease.coordination()
    }
}

impl ProjectWriteGuard {
    /// Acquires exclusive access to `family`'s state at `root`, waiting per
    /// [`LockWait::default`](cooldown_core::fs::LockWait) while another reader or writer of
    /// that family is active.
    pub(crate) fn acquire(
        root: &camino::Utf8Path,
        family: &ManifestFamily,
    ) -> Result<Self, CoreError> {
        let coordination = project_coordination(root)?;
        Ok(ProjectWriteGuard {
            lease: ProjectWriteLease::acquire_coordination(coordination, family)?,
        })
    }

    /// Returns the coordination identity captured by this exclusive lease.
    pub(crate) fn coordination(&self) -> &ProjectCoordination {
        self.lease.coordination()
    }
}

impl RepoToolReadGuard {
    /// Acquires shared access to one tool's repository-wide native state.
    pub(crate) fn acquire(root: &camino::Utf8Path, tool: ToolId) -> Result<Self, CoreError> {
        let coordination = project_coordination(root)?;
        Ok(RepoToolReadGuard {
            lease: RepositoryResourceReadLease::acquire_coordination(coordination, tool)?,
        })
    }
}

impl RepoToolWriteGuard {
    /// Acquires exclusive access to one tool's repository-wide native state.
    pub(crate) fn acquire(root: &camino::Utf8Path, tool: ToolId) -> Result<Self, CoreError> {
        let coordination = project_coordination(root)?;
        Ok(RepoToolWriteGuard {
            lease: RepositoryResourceWriteLease::acquire_coordination(coordination, tool)?,
        })
    }
}

/// Runs a lease acquisition in the blocking pool, so a wait for a foreign holder (a sleeping
/// retry loop, up to `COOLDOWN_LOCK_WAIT`) never stalls the lanes that share the caller's task.
async fn acquired<T>(
    acquire: impl FnOnce() -> Result<T, CoreError> + Send + 'static,
) -> Result<T, CoreError>
where
    T: Send + 'static,
{
    tokio::task::spawn_blocking(acquire)
        .await
        .map_err(|error| {
            CoreError::System(format!("lease acquisition did not complete: {error}"))
        })?
}

impl ProjectAccessReadGuard {
    pub(crate) fn observe(
        &mut self,
        reader: &dyn cooldown_core::ToolRead,
        project: &cooldown_core::Project,
        phase: cooldown_core::trace::SnapshotPhase,
    ) {
        self.evidence = super::evidence::Session::start(reader, project, phase);
    }

    /// [`acquire`](Self::acquire) off the async runtime: the wait for a foreign holder runs in
    /// the blocking pool, so sibling lanes keep running and releasing their own leases.
    pub(crate) async fn acquire_async(
        repo_root: &camino::Utf8Path,
        root: &camino::Utf8Path,
        family: &ManifestFamily,
        tool: ToolId,
        repo_scoped: bool,
    ) -> Result<Self, CoreError> {
        let repo_root = repo_root.to_owned();
        let root = root.to_owned();
        let family = family.clone();
        acquired(move || Self::acquire(&repo_root, &root, &family, tool, repo_scoped)).await
    }

    /// Acquires the repository resource before the project lease to preserve global lock order.
    /// The project lease is the one of `family`, the tool's declared lease family, at `root`.
    pub(crate) fn acquire(
        repo_root: &camino::Utf8Path,
        root: &camino::Utf8Path,
        family: &ManifestFamily,
        tool: ToolId,
        repo_scoped: bool,
    ) -> Result<Self, CoreError> {
        let repo = repo_scoped
            .then(|| RepoToolReadGuard::acquire(repo_root, tool))
            .transpose()?;
        let project = ProjectReadGuard::acquire(root, family)?;
        Ok(ProjectAccessReadGuard {
            evidence: None,
            repo,
            project,
        })
    }

    /// Returns the coordination identity captured by the project read lease.
    pub(crate) fn coordination(&self) -> &ProjectCoordination {
        self.project.coordination()
    }
}

impl ProjectAccessWriteGuard {
    pub(crate) fn observe(
        &mut self,
        reader: &dyn cooldown_core::ToolRead,
        project: &cooldown_core::Project,
        phase: cooldown_core::trace::SnapshotPhase,
    ) {
        self.evidence = super::evidence::Session::start(reader, project, phase);
    }

    /// [`acquire`](Self::acquire) off the async runtime; see
    /// [`ProjectAccessReadGuard::acquire_async`].
    pub(crate) async fn acquire_async(
        repo_root: &camino::Utf8Path,
        root: &camino::Utf8Path,
        family: &ManifestFamily,
        tool: ToolId,
        repo_scoped: bool,
        shared_files: Vec<camino::Utf8PathBuf>,
    ) -> Result<Self, CoreError> {
        let repo_root = repo_root.to_owned();
        let root = root.to_owned();
        let family = family.clone();
        acquired(move || {
            Self::acquire(&repo_root, &root, &family, tool, repo_scoped, &shared_files)
        })
        .await
    }

    /// Acquires a shared repository-resource lease, then an exclusive lease on each of
    /// `shared_files`, then exclusive project access, which is the one global lease order.
    /// The project lease is the one of `family`, the tool's declared lease family, at `root`.
    /// Shared files are leased in sorted canonical order, so two processes leasing the same
    /// set never wait on each other crosswise.
    pub(crate) fn acquire(
        repo_root: &camino::Utf8Path,
        root: &camino::Utf8Path,
        family: &ManifestFamily,
        tool: ToolId,
        repo_scoped: bool,
        shared_files: &[camino::Utf8PathBuf],
    ) -> Result<Self, CoreError> {
        let repo = repo_scoped
            .then(|| RepoToolReadGuard::acquire(repo_root, tool))
            .transpose()?;
        let mut canonical = shared_files
            .iter()
            .map(|path| cooldown_core::canonical_shared_file(path))
            .collect::<Result<Vec<_>, CoreError>>()?;
        canonical.sort();
        canonical.dedup();
        let shared = canonical
            .into_iter()
            .map(SharedFileWriteGuard::acquire)
            .collect::<Result<Vec<_>, CoreError>>()?;
        let project = ProjectWriteGuard::acquire(root, family)?;
        Ok(ProjectAccessWriteGuard {
            evidence: None,
            repo,
            project,
            shared,
        })
    }

    /// The canonical paths of the shared files this guard leases.
    pub(crate) fn shared_files(&self) -> impl Iterator<Item = &camino::Utf8Path> {
        self.shared.iter().map(|guard| guard.path.as_path())
    }

    /// Returns the coordination identity captured by the project write lease.
    pub(crate) fn coordination(&self) -> &ProjectCoordination {
        self.project.coordination()
    }
}

/// The process's turn to write an environment: a `--build` step or an apply that installs.
///
/// The turn is process-wide rather than per root because the environments such steps write are
/// shared beyond a root: the active virtualenv or conda prefix is the process's, whichever
/// project is being built, and the family leases deliberately leave environments open.
static ENVIRONMENT_TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Holds the environment turn and the exclusive lease on the environment at one root; see
/// [`Workspace::build_project`](super::Workspace::build_project).
///
/// Fields drop in declaration order, so the lease is released before the turn: the next holder
/// of the turn never meets this lease in the held-lock registry, which would fail it at once.
#[derive(Debug)]
pub(crate) struct EnvironmentWriteGuard {
    #[expect(dead_code, reason = "the field keeps the environment lease alive")]
    lease: ProjectWriteLease,
    #[expect(dead_code, reason = "the field keeps the turn until the guard drops")]
    turn: tokio::sync::MutexGuard<'static, ()>,
}

impl EnvironmentWriteGuard {
    /// Takes the turn, then the lease off the async runtime like
    /// [`ProjectAccessReadGuard::acquire_async`].
    ///
    /// The turn admits one holder, so the lease never meets a holder in this process and only
    /// ever waits for another cooldown at the root.
    /// That wait runs under the turn, so builds and installs at other roots in this process
    /// wait too, as they would in a sequential run; it is bounded by `COOLDOWN_LOCK_WAIT` and
    /// noted on stderr like every lease wait.
    pub(crate) async fn acquire_async(root: &camino::Utf8Path) -> Result<Self, CoreError> {
        let turn = ENVIRONMENT_TURN.lock().await;
        let root = root.to_owned();
        let lease = acquired(move || {
            let coordination = project_coordination(&root)?;
            ProjectWriteLease::acquire_environment(coordination)
        })
        .await?;
        Ok(EnvironmentWriteGuard { lease, turn })
    }
}

fn project_coordination(root: &camino::Utf8Path) -> Result<ProjectCoordination, CoreError> {
    let coordination = ProjectCoordination::resolve(root)?;
    collect_stale_locks_once(coordination.directory());
    Ok(coordination)
}

#[cfg(unix)]
fn lock_error(path: &Path, error: &std::io::Error) -> CoreError {
    CoreError::Filesystem(format!("{}: {error}", path.display()))
}

#[cfg(any(unix, test))]
fn open_lock_file(path: &Path) -> Result<File, CoreError> {
    let parent = path.parent().ok_or_else(|| {
        CoreError::Filesystem(format!(
            "coordination lock has no parent: {}",
            path.display()
        ))
    })?;
    let metadata = std::fs::symlink_metadata(parent)?;
    if !metadata.file_type().is_dir() {
        return Err(CoreError::Filesystem(format!(
            "coordination lock parent is not a regular directory: {}",
            parent.display()
        )));
    }
    let parent_identity = same_file::Handle::from_path(parent)?;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            return Err(CoreError::Filesystem(format!(
                "coordination lock is not a regular file: {}",
                path.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(CoreError::Filesystem(format!(
            "coordination lock did not open as a regular file: {}",
            path.display()
        )));
    }
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file()
        || same_file::Handle::from_file(file.try_clone()?)? != same_file::Handle::from_path(path)?
        || parent_identity != same_file::Handle::from_path(parent)?
    {
        return Err(CoreError::Filesystem(format!(
            "coordination lock changed identity while opening: {}",
            path.display()
        )));
    }
    #[cfg(unix)]
    require_single_link(&file.metadata()?, path)?;
    Ok(file)
}

#[cfg(test)]
fn open_coordinated_lock_file(path: &Path) -> Result<(File, File), CoreError> {
    let Some(directory) = path.parent() else {
        return Err(CoreError::Filesystem(format!(
            "lock path has no parent: {}",
            path.display()
        )));
    };
    collect_stale_locks_once(directory);
    let coordination_path = directory.join(".maintenance.lock");
    let coordination = open_lock_file(&coordination_path)?;
    coordination.lock_shared().map_err(CoreError::from)?;
    let file = open_lock_file(path)?;
    Ok((file, coordination))
}

fn collect_stale_locks_once(directory: &std::path::Path) {
    std::cfg_select! {
        unix => {
            static COLLECTED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
            let collected = COLLECTED.get_or_init(|| Mutex::new(HashSet::new()));
            {
                let Ok(mut collected) = collected.lock() else {
                    return;
                };
                if !collected.insert(directory.to_owned()) {
                    return;
                }
            }
            if !matches!(
                collect_stale_lock_files(directory, STALE_LOCK_AGE),
                Ok(true)
            ) && let Ok(mut collected) = collected.lock()
            {
                collected.remove(directory);
            }
        }
        _ => {
            let _ = directory;
        }
    }
}

#[cfg(unix)]
fn collect_stale_lock_files(directory: &Path, minimum_age: Duration) -> Result<bool, CoreError> {
    let coordination_path = directory.join(".maintenance.lock");
    let mut coordination = open_lock_file(&coordination_path)?;
    match coordination.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(false),
        Err(TryLockError::Error(error)) => return Err(lock_error(&coordination_path, &error)),
    }
    require_single_link(&coordination.metadata()?, &coordination_path)?;

    let now = SystemTime::now();
    if maintenance_is_recent(&mut coordination, now, STALE_COLLECTION_INTERVAL)? {
        return Ok(true);
    }

    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if path == coordination_path
            || path.extension().and_then(|value| value.to_str()) != Some("lock")
        {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let old_enough = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= minimum_age);
        if !old_enough {
            continue;
        }
        // The probe's handle closes with this block, before the file is removed.
        {
            let Ok(file) = open_lock_file(&path) else {
                continue;
            };
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Error(error)) => {
                    tracing::debug!(path = %path.display(), %error, "could not inspect stale access lock");
                    continue;
                }
            }
        }
        if let Err(error) = std::fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(path = %path.display(), %error, "could not remove stale access lock");
        }
    }
    record_maintenance(&mut coordination, now)?;
    Ok(true)
}

#[cfg(unix)]
fn maintenance_is_recent(
    file: &mut File,
    now: SystemTime,
    interval: Duration,
) -> Result<bool, CoreError> {
    file.seek(SeekFrom::Start(0))?;
    let mut timestamp = String::new();
    file.read_to_string(&mut timestamp)?;
    let Some(previous) = timestamp.trim().parse::<u64>().ok() else {
        return Ok(false);
    };
    let now = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs();
    Ok(previous <= now && now - previous < interval.as_secs())
}

#[cfg(unix)]
fn record_maintenance(file: &mut File, now: SystemTime) -> Result<(), CoreError> {
    let timestamp = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs();
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    writeln!(file, "{timestamp}")?;
    file.sync_data()?;
    Ok(())
}

#[cfg(unix)]
fn require_single_link(metadata: &std::fs::Metadata, path: &Path) -> Result<(), CoreError> {
    use std::os::unix::fs::MetadataExt as _;
    if metadata.nlink() == 1 {
        return Ok(());
    }
    Err(CoreError::Filesystem(format!(
        "coordination lock has multiple hard links: {}",
        path.display()
    )))
}

#[cfg(test)]
fn family() -> ManifestFamily {
    ManifestFamily::named("Cargo.toml")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::canonical_path;
    use color_eyre::eyre;
    use indoc::indoc;

    /// Handing the environment turn from one lane to the next never meets the first lane's
    /// lease: the lease drops before the turn, so on the multi-thread runtime, where the next
    /// holder runs at once, no acquisition fails fast against this process.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_environment_turn_hands_over_after_the_lease_is_released() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = camino::Utf8PathBuf::from_path_buf(directory.path().to_owned())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        for _ in 0..100 {
            let lanes = [root.clone(), root.clone()].map(|root| {
                tokio::spawn(
                    async move { EnvironmentWriteGuard::acquire_async(&root).await.map(drop) },
                )
            });
            for lane in lanes {
                lane.await??;
            }
        }
        Ok(())
    }

    /// Two projects whose mutations share one file, like the modules of one Go workspace and its
    /// `go.work`, take turns: while one holds write access the other's fails, although their
    /// project leases are distinct and each alone is free.
    #[test]
    fn projects_sharing_a_file_take_turns_on_it() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = canonical_path(
            camino::Utf8Path::from_path(directory.path())
                .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?,
        )?;
        for module in ["a", "b"] {
            std::fs::create_dir_all(workspace.join(module))?;
        }
        let work = workspace.join("go.work");
        std::fs::write(&work, "go 1.24.0\n")?;
        let family = ManifestFamily::named("go.mod");
        let acquire = |module: &str, shared: &[camino::Utf8PathBuf]| {
            ProjectAccessWriteGuard::acquire(
                &workspace,
                &workspace.join(module),
                &family,
                ToolId("go"),
                false,
                shared,
            )
        };

        // The first module leases the workspace file under its canonical spelling.
        let first = acquire("a", std::slice::from_ref(&work))?;
        assert_eq!(first.shared_files().collect::<Vec<_>>(), [work.as_path()]);

        // The sibling's project lease is free, but the shared file is not.
        drop(acquire("b", &[])?);
        std::assert_matches!(
            acquire("b", std::slice::from_ref(&work)),
            Err(CoreError::LockConflict(_))
        );
        // Another spelling of the same file on a case-insensitive volume meets the same lease.
        #[cfg(windows)]
        std::assert_matches!(
            acquire("b", &[workspace.join("GO.WORK")]),
            Err(CoreError::LockConflict(_))
        );

        // Releasing the first lease frees the shared file for the sibling.
        // ast-grep-ignore: no-explicit-drop
        drop(first);
        drop(acquire("b", std::slice::from_ref(&work))?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn maintenance_lock_symlink_cannot_truncate_a_project_file() -> eyre::Result<()> {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(directory.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        let manifest = root.join("Cargo.toml");
        std::fs::write(
            &manifest,
            indoc! {r#"
            [package]
            name = "safe"
        "#},
        )?;
        let (coordination, canonical) = CoordinationRoot::resolve(root)?;
        symlink("../../Cargo.toml", coordination.0.join(".maintenance.lock"))?;

        let result = open_coordinated_lock_file(&coordination.project_lock(&canonical));

        std::assert_matches!(result, Err(CoreError::Filesystem(_)));
        assert_eq!(
            std::fs::read_to_string(&manifest)?,
            indoc! {r#"
                [package]
                name = "safe"
            "#}
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn project_lock_symlink_cannot_truncate_a_project_file() -> eyre::Result<()> {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(directory.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        let manifest = root.join("Cargo.toml");
        std::fs::write(
            &manifest,
            indoc! {r#"
            [package]
            name = "safe"
        "#},
        )?;
        let (coordination, canonical) = CoordinationRoot::resolve(root)?;
        symlink("../../Cargo.toml", coordination.project_lock(&canonical))?;

        let error = open_coordinated_lock_file(&coordination.project_lock(&canonical))
            .err()
            .ok_or_else(|| eyre::eyre!("project-lock symlink was accepted"))?;

        std::assert_matches!(error, CoreError::Filesystem(_), "{error:?}");
        assert_eq!(
            std::fs::read_to_string(&manifest)?,
            indoc! {r#"
                [package]
                name = "safe"
            "#}
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn coordination_directory_symlink_is_rejected() -> eyre::Result<()> {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(directory.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        std::fs::create_dir_all(outside.path().join("locks"))?;
        symlink(outside.path(), root.join(".cooldown"))?;
        let error = CoordinationRoot::resolve(root)
            .err()
            .ok_or_else(|| eyre::eyre!("coordination symlink was accepted"))?;
        std::assert_matches!(error, CoreError::Filesystem(_), "{error:?}");
        Ok(())
    }

    #[test]
    fn maintenance_hard_link_cannot_truncate_a_project_file() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(directory.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        let manifest = root.join("Cargo.toml");
        std::fs::write(
            &manifest,
            indoc! {r#"
            [package]
            name = "safe"
        "#},
        )?;
        let (coordination, canonical) = CoordinationRoot::resolve(root)?;
        std::fs::hard_link(&manifest, coordination.0.join(".maintenance.lock"))?;

        let result = open_coordinated_lock_file(&coordination.project_lock(&canonical));
        std::cfg_select! {
            unix => std::assert_matches!(result, Err(CoreError::Filesystem(_))),
            _ => drop(result?),
        }
        assert_eq!(
            std::fs::read_to_string(&manifest)?,
            indoc! {r#"
                [package]
                name = "safe"
            "#}
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn shared_coordination_directory_is_rejected() -> eyre::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(directory.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        std::fs::create_dir(root.join(".cooldown"))?;
        std::fs::set_permissions(
            root.join(".cooldown"),
            std::fs::Permissions::from_mode(0o777),
        )?;
        let error = CoordinationRoot::resolve(root)
            .err()
            .ok_or_else(|| eyre::eyre!("shared coordination directory was accepted"))?;

        std::assert_matches!(error, CoreError::Filesystem(_), "{error:?}");
        Ok(())
    }

    #[test]
    fn readers_can_share_project_access() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(dir.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        let _first = ProjectReadGuard::acquire(root, &family())?;

        ProjectReadGuard::acquire(root, &family())?;
        Ok(())
    }

    #[test]
    fn reader_and_writer_exclude_each_other() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(dir.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        let _reader = ProjectReadGuard::acquire(root, &family())?;

        std::assert_matches!(
            ProjectWriteGuard::acquire(root, &family()),
            Err(CoreError::LockConflict(_))
        );
        Ok(())
    }

    #[test]
    fn writer_excludes_readers_and_writers() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(dir.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        let _writer = ProjectWriteGuard::acquire(root, &family())?;

        std::assert_matches!(
            ProjectReadGuard::acquire(root, &family()),
            Err(CoreError::LockConflict(_))
        );
        std::assert_matches!(
            ProjectWriteGuard::acquire(root, &family()),
            Err(CoreError::LockConflict(_))
        );
        Ok(())
    }

    #[test]
    fn write_access_can_be_reacquired_after_drop() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(dir.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;

        {
            let _guard = ProjectWriteGuard::acquire(root, &family())?;
        }

        ProjectWriteGuard::acquire(root, &family())?;
        Ok(())
    }

    #[test]
    fn git_projects_rendezvous_in_the_repository_metadata() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(directory.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        let nested = root.join("packages/app");
        std::fs::create_dir_all(root.join(".git"))?;
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n")?;
        std::fs::create_dir_all(&nested)?;

        let (coordination, _) = CoordinationRoot::resolve(&nested)?;

        assert_eq!(
            coordination.0,
            canonical_path(&root.join(".git/cooldown/locks"))?
        );
        Ok(())
    }

    #[test]
    fn linked_worktrees_share_the_git_common_directory() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(directory.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        let common = root.join("common.git");
        let git_dir = common.join("worktrees/demo");
        let worktree = root.join("worktree");
        std::fs::create_dir_all(&git_dir)?;
        std::fs::create_dir_all(&worktree)?;
        std::fs::write(common.join("HEAD"), "ref: refs/heads/main\n")?;
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n")?;
        std::fs::write(git_dir.join("commondir"), "../..\n")?;
        std::fs::write(worktree.join(".git"), format!("gitdir: {git_dir}\n"))?;

        let (coordination, _) = CoordinationRoot::resolve(&worktree)?;

        assert_eq!(
            coordination.0,
            canonical_path(&common.join("cooldown/locks"))?
        );
        Ok(())
    }

    #[test]
    fn non_git_projects_use_an_adjacent_coordination_directory() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(directory.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        let (coordination, canonical) = CoordinationRoot::resolve(root)?;

        assert_eq!(coordination.0, canonical.join(".cooldown/locks"));
        Ok(())
    }

    #[test]
    fn repository_tool_access_coordinates_the_shared_resource() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(dir.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        let _reader = RepoToolReadGuard::acquire(root, ToolId("uv"))?;

        // Readers share one tool resource, its writer conflicts, and another tool stays
        // independent.
        RepoToolReadGuard::acquire(root, ToolId("uv"))?;
        std::assert_matches!(
            RepoToolWriteGuard::acquire(root, ToolId("uv")),
            Err(CoreError::LockConflict(_))
        );
        RepoToolWriteGuard::acquire(root, ToolId("cargo"))?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn stale_unheld_lock_entries_are_collected_safely() -> eyre::Result<()> {
        let locks = tempfile::tempdir()?;
        let stale = locks.path().join("stale.lock");
        let held = locks.path().join("held.lock");
        drop(open_lock_file(&stale)?);
        let held_file = open_lock_file(&held)?;
        held_file.try_lock()?;

        assert!(collect_stale_lock_files(locks.path(), Duration::ZERO)?);

        // Maintenance removes only an inactive inode and preserves the one with a live lease.
        assert!(!stale.exists());
        assert!(held.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn maintenance_timestamp_throttles_collection_across_calls() -> eyre::Result<()> {
        let locks = tempfile::tempdir()?;
        let first = locks.path().join("first.lock");
        drop(open_lock_file(&first)?);
        assert!(collect_stale_lock_files(locks.path(), Duration::ZERO)?);
        assert!(!first.exists());

        let second = locks.path().join("second.lock");
        drop(open_lock_file(&second)?);
        assert!(collect_stale_lock_files(locks.path(), Duration::ZERO)?);

        assert!(second.exists());
        Ok(())
    }
}
