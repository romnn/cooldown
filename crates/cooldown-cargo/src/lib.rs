//! The Rust/Cargo tool adapter: `Cargo.lock`/`cargo metadata` for the resolved graph,
//! crates.io sparse-index publish times, and `cargo`-driven resolution/apply. Verdicts are computed
//! in the core; cargo is used only to resolve/apply a chosen window. `[package.metadata.cooldown]`
//! and cargo's own crates.io `min-publish-age` are read as a native config layer, and `sync` writes
//! the repository window back as that age.

pub mod cargocmd;
mod command_memo;
mod edges;
pub mod index;
mod locked_reads;
mod lockfile;
mod lockstep;
mod manifest;
mod msrv;
mod native;
mod observed_lock;
mod ownership;
mod publication;
mod publish_age;
mod rejection_memo;
mod staging;
#[cfg(test)]
mod test_support;
pub mod tool;
pub mod version;

use cooldown_core::ToolId;

/// The [`ToolId`] identifying the Rust/Cargo tool (`"cargo"`).
pub const CARGO_ID: ToolId = ToolId("cargo");

/// The manifest cargo records and rewrites, which names the family its project lease guards.
pub const CARGO_MANIFEST: &str = "Cargo.toml";

/// How Cargo projects are detected below a scan root, declared once for every caller (the adapter
/// itself and the recovery scan, which must look for the same thing).
///
/// The `Cargo.toml` is what marks a Cargo project, not the lock: a manifest whose lock is missing
/// is a project cooldown cannot evaluate, not one that is absent, and detecting it by the lock let
/// it pass the gate unevaluated. Whether a usable `Cargo.lock` exists is decided later by the
/// lock-currency probe, which reports a missing one as `stale_lock`.
///
/// A `Cargo.toml` marks a workspace root: `cargo metadata` there already covers every member, so
/// nested manifests below it are not separate projects — except those no root above them owns,
/// which `ownership` recognizes and the orchestrator turns back into projects.
pub const PROJECT_MARKER: cooldown_core::ProjectMarker = cooldown_core::ProjectMarker {
    marker: CARGO_MANIFEST,
    manifest: CARGO_MANIFEST,
    alternate_manifests: &[],
    workspace_root: true,
};

/// The project-relative marker for an interrupted Cargo mutation transaction.
pub const RECOVERY_MARKER: &str = publication::RECOVERY_MARKER;

/// A canonical project scope for explicit or repository-wide Cargo recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryScope {
    root: camino::Utf8PathBuf,
    kind: RecoveryScopeKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveryScopeKind {
    Repository,
    Explicit,
}

/// Trusted authority projects and non-fatal artifacts that could not be validated safely.
#[derive(Debug)]
pub struct RecoveryAuthorityDiscovery {
    /// Canonical project roots whose authority belongs to the requested scope.
    pub projects: Vec<camino::Utf8PathBuf>,
    /// Authority artifacts that could not be attributed or revalidated.
    pub warnings: Vec<RecoveryDiscoveryWarning>,
}

/// A recovery authority artifact that could not be attributed or revalidated safely.
#[derive(Debug)]
pub struct RecoveryDiscoveryWarning {
    /// The untrusted artifact path.
    pub path: camino::Utf8PathBuf,
    /// The validation failure that prevented trusted discovery.
    pub error: cooldown_core::CoreError,
}

impl RecoveryScope {
    /// Canonicalizes a repository root whose descendant Cargo projects may be recovered.
    ///
    /// # Errors
    ///
    /// Returns a filesystem or path-encoding error when `root` cannot be canonicalized.
    pub fn repository(root: &camino::Utf8Path) -> cooldown_core::Result<Self> {
        Self::canonical(root, RecoveryScopeKind::Repository)
    }

    /// Canonicalizes an explicit project subtree and its relevant ancestor projects.
    ///
    /// # Errors
    ///
    /// Returns a filesystem or path-encoding error when `root` cannot be canonicalized.
    pub fn explicit(root: &camino::Utf8Path) -> cooldown_core::Result<Self> {
        Self::canonical(root, RecoveryScopeKind::Explicit)
    }

    fn canonical(root: &camino::Utf8Path, kind: RecoveryScopeKind) -> cooldown_core::Result<Self> {
        let canonical = std::fs::canonicalize(root)?;
        let root = camino::Utf8PathBuf::from_path_buf(canonical).map_err(|path| {
            cooldown_core::CoreError::PathEncoding(format!(
                "non-UTF-8 recovery scope: {}",
                path.display()
            ))
        })?;
        Ok(RecoveryScope { root, kind })
    }

    /// Returns the root used for artifact and project discovery.
    #[must_use]
    pub fn root(&self) -> &camino::Utf8Path {
        &self.root
    }

    /// Returns whether `project` belongs to this recovery request.
    #[must_use]
    pub fn includes(&self, project: &camino::Utf8Path) -> bool {
        match self.kind {
            RecoveryScopeKind::Repository => project.starts_with(&self.root),
            RecoveryScopeKind::Explicit => {
                project.starts_with(&self.root) || self.root.starts_with(project)
            }
        }
    }

    /// Returns whether malformed authority without a project identity must fail discovery.
    #[must_use]
    pub(crate) const fn requires_complete_authority_scan(&self) -> bool {
        matches!(self.kind, RecoveryScopeKind::Repository)
    }

    pub(crate) fn includes_unknown_authority(&self, authority_name: &str) -> bool {
        if !matches!(self.kind, RecoveryScopeKind::Explicit) {
            return true;
        }
        self.root
            .ancestors()
            .any(|ancestor| authority_name == publication::recovery_anchor_name(ancestor))
    }
}

/// Discovers trusted authority projects and non-fatal invalid artifacts in `scope`'s Git
/// repository.
///
/// # Errors
///
/// Returns a [`cooldown_core::CoreError`] when the shared authority namespace cannot be inspected
/// safely or repository-wide discovery encounters malformed authority that cannot be attributed to
/// a project.
pub fn recovery_authority_projects(
    scope: &RecoveryScope,
) -> cooldown_core::Result<RecoveryAuthorityDiscovery> {
    publication::recovery_authority_projects(scope)
}

/// Returns whether a file name uses Cargo mutation recovery's reserved artifact shape.
///
/// This recognizes the public transaction marker, private transaction state, and private
/// publication names that may remain after an interrupted publication.
#[must_use]
pub fn is_recovery_artifact_name(name: &str) -> bool {
    publication::is_recovery_artifact_name(name)
}

/// Settles an interrupted Cargo mutation transaction rooted at `project_root`.
///
/// This recovery-only entry point performs no manifest parsing, registry setup, or Cargo command.
/// It acquires exclusive project access before inspecting or consuming recovery evidence.
/// A project without recovery artifacts returns unchanged without requiring recovery authority.
/// Settling present recovery state fails closed outside a Git worktree and on platforms where
/// cooldown cannot prove the recovery authority is private to the current user.
///
/// # Errors
///
/// Returns a [`cooldown_core::CoreError`] when recovery state is malformed, belongs to another
/// project, no longer matches the tracked manifests and lock, or cannot be read or settled safely.
pub fn recover_interrupted_mutation(
    project_root: &camino::Utf8Path,
) -> cooldown_core::Result<cooldown_core::MutationRecovery> {
    // Recovery must observe a concurrent run, not wait it out: while another cooldown process
    // owns the project, its journal is live and there is nothing valid to recover.
    let lease = cooldown_core::fs::ProjectWriteLease::acquire_with_wait(
        project_root,
        &cooldown_core::fs::ManifestFamily::named(CARGO_MANIFEST),
        cooldown_core::fs::LockWait::fail_fast(),
    )?;
    let project_root = lease.coordination().project().to_owned();
    let project = cooldown_core::Project {
        root: project_root.clone(),
        manifest: project_root.join(CARGO_MANIFEST),
        kind: CARGO_ID,
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    if lease.coordination().recovery_authority().is_none()
        && !publication::has_project_recovery_artifacts(&project.root.join("Cargo.lock"))?
    {
        return Ok(cooldown_core::MutationRecovery::settled(
            cooldown_core::RecoveryDisposition::Unchanged,
        ));
    }
    let authority = publication::require_recovery_authority(&project, lease.coordination())?;
    publication::recover_pending(&project, authority)
}

pub use index::CratesIoIndex;
pub use lockstep::release_family;
pub use tool::CargoTool;

#[cfg(test)]
mod tests {
    use super::{RecoveryScope, recover_interrupted_mutation};
    use crate::test_support::canonical_root;
    use color_eyre::eyre;
    use indoc::indoc;

    #[test]
    fn recovery_scope_canonicalizes_repository_and_explicit_roots() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let temp_root = canonical_root(&directory)?;
        let root = temp_root.as_path();
        std::fs::create_dir_all(root.join("project/member"))?;
        std::fs::create_dir_all(root.join("sibling"))?;

        let repository = RecoveryScope::repository(&root.join("project/.."))?;
        assert!(repository.includes(&root.join("project")));
        assert!(repository.includes(&root.join("sibling")));

        let explicit = RecoveryScope::explicit(&root.join("project/member/.."))?;
        assert!(explicit.includes(root));
        assert!(explicit.includes(&root.join("project/member")));
        assert!(!explicit.includes(&root.join("sibling")));
        Ok(())
    }

    #[test]
    fn clean_non_git_project_needs_no_recovery_authority() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(directory.path())
            .ok_or_else(|| eyre::eyre!("temporary directory is not UTF-8"))?;
        std::fs::write(
            root.join("Cargo.toml"),
            indoc! {r#"
                [workspace]
                resolver = "3"
            "#},
        )?;

        let recovery = recover_interrupted_mutation(root)?;

        std::assert_matches!(
            recovery.disposition,
            cooldown_core::RecoveryDisposition::Unchanged
        );
        Ok(())
    }

    #[test]
    fn non_git_recovery_artifact_still_requires_authority() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(directory.path())
            .ok_or_else(|| eyre::eyre!("temporary directory is not UTF-8"))?;
        let marker = root.join(super::RECOVERY_MARKER);
        std::fs::write(&marker, "untrusted recovery state")?;

        let error = recover_interrupted_mutation(root)
            .err()
            .ok_or_else(|| eyre::eyre!("project-local recovery state bypassed authority"))?;

        std::assert_matches!(error, cooldown_core::CoreError::LockUnreadable(_));
        assert!(marker.exists());
        Ok(())
    }
}
