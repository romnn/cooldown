//! Checks edits of the manifests a lock resolves against before they are published.
//!
//! A project can path-depend on a member of another workspace, so its lock also resolves against
//! manifests that belong to that workspace.

use crate::cargocmd::{Cargo, RawMeta, memoizable_resolver_rejection};
use crate::staging::{StagingLayout, reject_custom_lockfile};
use crate::tool::resolve_conflicted_lock;
use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{CoreError, ObservedLock, Project, Result};
use parking_lot::Mutex;
use std::collections::BTreeMap;

/// A lock that resolved when it was observed.
pub(crate) struct ObservedCargoLock {
    cargo: Cargo,
    project: Project,
    /// The topology of that resolve, which Cargo cannot describe once the lock is stale.
    layout: StagingLayout,
    /// The contents of the manifests it reads that it is known to resolve beside, at first those
    /// that resolve read.
    resolvable: Mutex<Vec<Manifests>>,
}

/// The contents of manifests, by path.
type Manifests = BTreeMap<Utf8PathBuf, Vec<u8>>;

impl ObservedCargoLock {
    /// No edit can break a lock that does not resolve as it is.
    pub(crate) async fn read(cargo: &Cargo, project: &Project) -> Result<Option<RawMeta>> {
        reject_custom_lockfile(&project.root)?;
        match cargo.locked_metadata(&project.root).await {
            Ok(raw) => Ok(Some(raw)),
            Err(CoreError::StaleLock(_)) => Ok(None),
            Err(err) if memoizable_resolver_rejection(&err) => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub(crate) fn capture(
        cargo: &Cargo,
        project: &Project,
        layout: StagingLayout,
    ) -> Result<Box<dyn ObservedLock>> {
        Ok(Box::new(Self {
            cargo: cargo.clone(),
            project: project.clone(),
            resolvable: Mutex::new(vec![layout.manifests(|path| Some(path.to_owned()))?]),
            layout,
        }))
    }

    /// Resolves the lock of `project`, a copy, the way a run refreshes a lock its own edits left
    /// stale or unresolvable.
    async fn refresh(&self, project: &Project) -> Result<()> {
        match self.cargo.staging_metadata(&project.root).await {
            Ok(_) => Ok(()),
            Err(CoreError::StaleLock(_)) => {
                self.cargo.refresh_lock(&project.root).await?;
                Ok(())
            }
            Err(error) if memoizable_resolver_rejection(&error) => {
                resolve_conflicted_lock(&self.cargo, project, None).await?;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
}

#[async_trait]
impl ObservedLock for ObservedCargoLock {
    async fn refusal(&self, root: &Utf8Path, tree: &Utf8Path) -> Result<Option<CoreError>> {
        let root = crate::staging::canonical_utf8(root)?;
        // A copy holds the manifests its own project reads, which need not be all of these
        let in_tree = |path: &Utf8Path| {
            let file = tree.join(path.strip_prefix(&root).ok()?);
            file.is_file().then_some(file)
        };
        if self.layout.manifests(in_tree)?.is_empty() {
            return Ok(None);
        }
        // Edits that other projects published before this one count too
        let together = |path: &Utf8Path| Some(in_tree(path).unwrap_or_else(|| path.to_owned()));
        let manifests = self.layout.manifests(together)?;
        if self.resolvable.lock().contains(&manifests) {
            return Ok(None);
        }
        let copy = self.layout.copy(&self.project, &manifests)?;
        match self.refresh(&copy.project).await {
            Ok(()) => {
                self.resolvable.lock().push(manifests);
                Ok(None)
            }
            Err(error) if memoizable_resolver_rejection(&error) => Ok(Some(copy.at_source(error))),
            Err(error) => Err(copy.at_source(error)),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::ObservedCargoLock;
    use crate::CARGO_ID;
    use crate::cargocmd::Cargo;
    use camino::Utf8PathBuf;
    use color_eyre::eyre;
    use cooldown_core::{CoreError, ObservedLock, Project};
    use indoc::{formatdoc, indoc};
    use std::os::unix::fs::PermissionsExt as _;

    /// A `cargo` that reads `down`'s local packages, and judges its lock by the `dep` requirement
    /// `up` declares: 1 is current, 2 only stale, 3 a conflict, and 4 stale with a refresh that
    /// needs an unreachable registry. A `clash` in `down`'s own manifest makes 1 a conflict too.
    const FAKE_CARGO: &str = indoc! {r#"
        #!/bin/sh
        set -eu
        printf '%s\n' "$*" >> "$(dirname "$0")/invocations"
        here="$(pwd -P)"
        required="$(sed -n 's/^dep = "\(.*\)"$/\1/p' shared-link/Cargo.toml)"
        if grep -q clash Cargo.toml && [ "$required" = 1 ]; then required=3; fi
        case "$required $*" in
          "2 update --workspace") exit 0 ;;
          "4 update --workspace")
            echo 'error: failed to download from `https://registry.example/dep`' >&2
            exit 101 ;;
          "2 "*|"4 "*)
            echo 'error: cannot update the lock file because --locked was passed to prevent this' >&2
            exit 101 ;;
          "3 "*)
            echo "error: failed to select a version for \`dep\` of package \`down ($here)\`" >&2
            exit 101 ;;
          "5 "*)
            echo 'error: failed to download from `https://registry.example/dep`' >&2
            exit 101 ;;
        esac
        cat <<JSON
        {"workspace_root": "$here", "workspace_members": ["down"], "resolve": null, "packages": [
          {"id": "down", "name": "down", "version": "0.1.0", "source": null, "dependencies": [],
           "manifest_path": "$here/Cargo.toml",
           "targets": [{"kind": ["lib"], "src_path": "$here/lib.rs"}]},
          {"id": "shared", "name": "shared", "version": "0.1.0", "source": null, "dependencies": [],
           "manifest_path": "$here/shared-link/Cargo.toml",
           "targets": [{"kind": ["lib"], "src_path": "$here/shared-link/lib.rs"}]}
        ]}
        JSON
    "#};

    /// `up`, a package, and `down`, a workspace of its own that path-depends on it through a link.
    struct Fixture {
        directory: tempfile::TempDir,
        root: Utf8PathBuf,
    }

    impl Fixture {
        fn new() -> eyre::Result<Self> {
            let directory = tempfile::tempdir()?;
            let root = Utf8PathBuf::from_path_buf(directory.path().canonicalize()?)
                .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
            for project in ["up", "trial", "down"] {
                std::fs::create_dir(root.join(project))?;
                std::fs::write(root.join(project).join("lib.rs"), "")?;
            }
            std::os::unix::fs::symlink("../up", root.join("down/shared-link"))?;
            let down = indoc! {r#"
                [workspace]

                [package]
                name = "down"
                version = "0.1.0"

                [dependencies]
                shared = { path = "shared-link" }
            "#};
            std::fs::write(root.join("down/Cargo.toml"), down)?;
            std::fs::write(root.join("down/Cargo.lock"), "version = 4\n")?;
            let cargo = root.join("cargo");
            std::fs::write(&cargo, FAKE_CARGO)?;
            std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755))?;
            let fixture = Fixture { directory, root };
            fixture.require("up", "1")?;
            Ok(fixture)
        }

        /// Makes `project`'s manifest, `up`'s own or the one a trial of it has, require `dep`.
        fn require(&self, project: &str, requirement: &str) -> eyre::Result<()> {
            let manifest = formatdoc! {r#"
                [package]
                name = "shared"
                version = "0.1.0"

                [dependencies]
                dep = "{requirement}"
            "#};
            std::fs::write(self.root.join(project).join("Cargo.toml"), manifest)?;
            Ok(())
        }

        async fn observe(&self) -> eyre::Result<Option<Box<dyn ObservedLock>>> {
            let project = Project {
                root: self.root.join("down"),
                manifest: self.root.join("down/Cargo.toml"),
                kind: CARGO_ID,
                exclude_newer: None,
                exclude_newer_package: std::collections::BTreeMap::new(),
                generated_members: cooldown_core::GeneratedMembers::undeclared(),
            };
            let cargo = Cargo::with_bin(self.root.join("cargo").as_str());
            let Some(raw) = ObservedCargoLock::read(&cargo, &project).await? else {
                return Ok(None);
            };
            let layout = super::StagingLayout::new(&project, Cargo::topology(&raw)?)?;
            Ok(Some(ObservedCargoLock::capture(&cargo, &project, layout)?))
        }

        /// What `down`'s lock answers for a trial in which `up` requires `requirement`.
        async fn judge(
            &self,
            requirement: &str,
        ) -> eyre::Result<Result<Option<CoreError>, CoreError>> {
            let lock = self.observe().await?;
            let lock = lock.ok_or_else(|| eyre::eyre!("the lock resolves as it is"))?;
            self.require("trial", requirement)?;
            let (up, trial) = (self.root.join("up"), self.root.join("trial"));
            Ok(lock.refusal(&up, &trial).await)
        }

        fn invocations(&self) -> eyre::Result<Vec<String>> {
            let log = std::fs::read_to_string(self.directory.path().join("invocations"))?;
            Ok(log.lines().map(ToOwned::to_owned).collect())
        }
    }

    /// The copy takes the trial's manifest although the lock reads it through a link, and the
    /// refusal spells the project's own path rather than the copy's.
    #[tokio::test]
    async fn an_edit_the_lock_cannot_resolve_is_refused() -> eyre::Result<()> {
        let fixture = Fixture::new()?;

        let verdict = fixture.judge("3").await?;

        let Ok(Some(CoreError::Tool { stderr, .. })) = verdict else {
            eyre::bail!("the edit is refused: {verdict:?}");
        };
        let down = fixture.root.join("down");
        assert_eq!(
            stderr,
            format!("error: failed to select a version for `dep` of package `down ({down})`")
        );
        Ok(())
    }

    /// An edit that only stales the lock is one the run refreshes later.
    #[tokio::test]
    async fn an_edit_a_refresh_resolves_is_accepted() -> eyre::Result<()> {
        let fixture = Fixture::new()?;

        std::assert_matches!(fixture.judge("2").await?, Ok(None));

        let invocations = fixture.invocations()?;
        assert_eq!(
            invocations.last().map(String::as_str),
            Some("update --workspace")
        );
        Ok(())
    }

    /// Cargo exits the same way when it cannot reach a registry, which refuses nothing.
    #[tokio::test]
    async fn a_refresh_that_cannot_reach_its_registry_is_an_error() -> eyre::Result<()> {
        let verdict = Fixture::new()?.judge("4").await?;

        std::assert_matches!(
            verdict,
            Err(CoreError::Tool { stderr, .. }) if stderr.contains("failed to download")
        );
        Ok(())
    }

    /// A trial that leaves the manifests as they were asks Cargo nothing.
    #[tokio::test]
    async fn unchanged_manifests_need_no_check() -> eyre::Result<()> {
        let fixture = Fixture::new()?;

        std::assert_matches!(fixture.judge("1").await?, Ok(None));

        assert_eq!(fixture.invocations()?.len(), 1, "only the observation ran");
        Ok(())
    }

    /// An edit is judged beside what other projects published since, which can make even the
    /// manifest the run started with clash.
    #[tokio::test]
    async fn an_edit_is_judged_beside_the_other_manifests_of_now() -> eyre::Result<()> {
        let fixture = Fixture::new()?;
        let lock = fixture.observe().await?;
        let lock = lock.ok_or_else(|| eyre::eyre!("the lock resolves as it is"))?;
        let down = fixture.root.join("down/Cargo.toml");
        let manifest = std::fs::read_to_string(&down)?;
        std::fs::write(&down, format!("{manifest}clash = \"1\"\n"))?;
        let (up, trial) = (fixture.root.join("up"), fixture.root.join("trial"));

        fixture.require("trial", "1")?;
        std::assert_matches!(lock.refusal(&up, &trial).await, Ok(Some(_)));
        fixture.require("trial", "2")?;
        std::assert_matches!(lock.refusal(&up, &trial).await, Ok(None));
        Ok(())
    }

    /// Manifests the lock resolved beside once are not resolved again, such as those of a project
    /// that later changes only its own lock.
    #[tokio::test]
    async fn manifests_known_to_resolve_are_not_checked_again() -> eyre::Result<()> {
        let fixture = Fixture::new()?;
        let lock = fixture.observe().await?;
        let lock = lock.ok_or_else(|| eyre::eyre!("the lock resolves as it is"))?;
        let (up, trial) = (fixture.root.join("up"), fixture.root.join("trial"));
        fixture.require("trial", "2")?;
        std::assert_matches!(lock.refusal(&up, &trial).await, Ok(None));
        let checked = fixture.invocations()?;

        std::assert_matches!(lock.refusal(&up, &trial).await, Ok(None));

        assert_eq!(fixture.invocations()?, checked);
        Ok(())
    }

    /// A lock that was already stale or unresolvable holds no edit back, and one that cannot be
    /// read is an error rather than either.
    #[tokio::test]
    async fn a_lock_that_does_not_resolve_is_not_observed() -> eyre::Result<()> {
        let fixture = Fixture::new()?;
        for requirement in ["2", "3"] {
            fixture.require("up", requirement)?;
            assert!(fixture.observe().await?.is_none(), "{requirement}");
        }
        fixture.require("up", "5")?;
        assert!(fixture.observe().await.is_err());
        Ok(())
    }
}
