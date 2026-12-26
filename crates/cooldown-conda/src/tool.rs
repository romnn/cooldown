//! The conda-lock adapter, which reads the lock and never writes it.
//! The lockfile pins a mix of conda-channel and PyPI packages, so — like the
//! Deno adapter — this tool carries two registry clients and dispatches each
//! dependency's publish-time lookup to the one named on its [`PackageId`].
//! Each registry's versions compare by its own rules (see [`version`]).

use crate::lock::{self, Kind};
use crate::registry::{CONDA, Conda};
use crate::version::versions_of;
use async_trait::async_trait;
use camino::Utf8Path;
use cooldown_adapter_util::{build_registry_releases, verify_current_unknown};
use cooldown_core::{
    CandidateScope, Capabilities, CoreError, DepScope, Dependency, FetchContext, LockVerifyReport,
    NativePolicyLayer, PackageId, PackageRegistry, Project, ProjectMarker, Release, ReleaseFetcher,
    ReleaseOrder, Result, ToolId, ToolRead, UpdateKind, Version,
};
use cooldown_registry::SharedHttp;
use cooldown_uv::PyPi;
use jiff::Timestamp;
use std::collections::HashSet;

/// The [`ToolId`] for the conda-lock adapter (`"conda"`).
const CONDA_ID: ToolId = ToolId("conda");

/// The lock conda-lock writes, which is the project marker and the resolved graph.
const LOCKFILE: &str = "conda-lock.yml";

/// The names conda gives the file that declares an environment, in the order they are looked for.
const ENVIRONMENT_FILES: [&str; 2] = ["environment.yml", "environment.yaml"];

/// The conda-lock implementation of the [`ToolRead`] port.
///
/// It has no writer: conda-lock cannot write a lock that keeps chosen versions, and `conda install`
/// changes the active environment rather than the lock.
pub struct CondaTool {
    conda: Conda,
    pypi: PyPi,
}

impl CondaTool {
    /// Creates the adapter from the conda and PyPI registry clients.
    #[must_use]
    pub fn new(conda: Conda, pypi: PyPi) -> Self {
        CondaTool { conda, pypi }
    }

    /// Creates the adapter from a shared HTTP client, building both registry clients.
    #[must_use]
    pub fn from_http(http: SharedHttp) -> Self {
        CondaTool::new(Conda::new(http.clone()), PyPi::new(http))
    }
}

/// The packages the project's environment file declares, or `None` without one, so the caller treats
/// every locked package as direct.
fn declared_names(root: &Utf8Path) -> Result<Option<HashSet<(Kind, String)>>> {
    for file in ENVIRONMENT_FILES {
        match std::fs::read_to_string(root.join(file)) {
            Ok(content) => {
                return lock::declared_names(&content)
                    .map(Some)
                    .map_err(|err| CoreError::Parse(format!("{file}: {err}")));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(None)
}

/// Dates the locked version among the `releases` of `dep` by the builds the lock holds.
pub(crate) fn date_locked(
    releases: &mut [Release],
    dep: &Dependency,
    published_at: Option<Timestamp>,
) {
    for release in releases {
        if release.version == dep.current {
            release.published_at = published_at;
        }
    }
}

/// The release `dep` is locked at, published at `published_at`.
pub(crate) fn locked_release(dep: &Dependency, published_at: Option<Timestamp>) -> Release {
    let versions = versions_of(dep.package.registry.as_deref());
    Release {
        version: dep.current.clone(),
        order: ReleaseOrder(Vec::new()),
        major: (versions.major_key)(dep.current.as_str()),
        major_number: (versions.major_number)(dep.current.as_str()),
        kind_from_current: None,
        beyond_declared_bound: false,
        beyond_latest_tag: false,
        needs_rust: None,
        published_at,
        yanked: false,
        quality: dep.current_quality,
    }
}

#[async_trait]
impl ToolRead for CondaTool {
    fn evidence(&self, project: &Project) -> Result<cooldown_core::trace::Evidence> {
        use cooldown_core::trace::GraphCoverage;
        let evidence = cooldown_adapter_util::evidence::native(
            project,
            LOCKFILE,
            GraphCoverage::Inventory {
                reason: "native lock retains its original platform-specific package evidence"
                    .into(),
            },
            &ENVIRONMENT_FILES,
            &[],
        );
        Ok(evidence)
    }

    fn id(&self) -> ToolId {
        CONDA_ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            has_pseudo: false,
            has_incompatible: false,
            has_dist_tags: false,
            can_sync: false,
            artifact_granular: false,
            // Conda and PyPI packages share this graph, so no single OSV ecosystem is safe.
            advisory_ecosystem: None,
            honors_generated_members: false,
        }
    }

    fn project_marker(&self) -> cooldown_core::ProjectMarker {
        ProjectMarker {
            marker: LOCKFILE,
            manifest: LOCKFILE,
            alternate_manifests: &[],
            workspace_root: false,
        }
    }

    fn classify_update_kind(
        &self,
        package: &PackageId,
        from: &str,
        to: &str,
    ) -> Option<UpdateKind> {
        (versions_of(package.registry.as_deref()).classify_kind)(from, to)
    }

    fn compare_versions(
        &self,
        package: &PackageId,
        left: &str,
        right: &str,
    ) -> Option<std::cmp::Ordering> {
        let versions = versions_of(package.registry.as_deref());
        Some((versions.compare)(left, right))
    }

    /// `check` refuses every `conda-lock.yml`.
    async fn unjudged(&self, _project: &Project) -> Result<Vec<cooldown_core::UnjudgedPackage>> {
        Ok(Vec::new())
    }

    async fn dependencies(&self, project: &Project, scope: DepScope) -> Result<Vec<Dependency>> {
        // The lock does not mark direct vs. transitive, so a package the environment file names is
        // direct and the rest transitive.
        let lock = lock::read(&std::fs::read_to_string(project.root.join(LOCKFILE))?)?;
        let declared = declared_names(&project.root)?.filter(|names| !names.is_empty());
        let deps = lock.into_iter().map(|package| {
            let registry = package.registry.map(ToOwned::to_owned);
            let key = (package.kind, package.name);
            let direct = declared.as_ref().is_none_or(|names| names.contains(&key));
            let (_, name) = key;
            let current = Version::new(package.version);
            let versions = versions_of(registry.as_deref());
            Dependency {
                package: PackageId::new(CONDA_ID, name, registry),
                // No advisory-database ecosystem maps conda channels (see `capabilities`), so
                // no package carries an advisory identity.
                advisory_identity: None,
                current_quality: (versions.classify_quality)(current.as_str()),
                graph_ceiling: package.capped.then(|| current.clone()),
                current,
                direct,
                artifacts: package.builds,
                graph_floor: None,
                declared_bound: None,
                members: Vec::new(),
                pinned: false,
                hold_edges: Vec::new(),
            }
        });
        Ok(deps
            .filter(|dep| dep.direct || scope == DepScope::Graph)
            .collect())
    }

    async fn native_policy(&self, _project: &Project) -> Result<Option<NativePolicyLayer>> {
        Ok(None)
    }

    async fn verify_lock_current(&self, _project: &Project) -> Result<LockVerifyReport> {
        Ok(verify_current_unknown(LOCKFILE))
    }
}

#[async_trait]
impl ReleaseFetcher for CondaTool {
    async fn releases(
        &self,
        dep: &Dependency,
        _fetch: &FetchContext<'_>,
        _candidates: CandidateScope,
    ) -> Result<Vec<Release>> {
        let registry = dep.package.registry.as_deref();
        let versions = versions_of(registry);
        let build = |raw| build_registry_releases(dep.current.as_str(), raw, versions);
        match registry {
            Some(CONDA) => {
                // First, so that both read a list that holds the locked builds.
                let locked = self
                    .conda
                    .published_at(&dep.package, &dep.current, &dep.artifacts)
                    .await?;
                let raw = self.conda.releases(&dep.package, &dep.current).await?;
                let mut releases = build(raw);
                date_locked(&mut releases, dep, locked);
                Ok(releases)
            }
            Some(_) => Ok(build(self.pypi.releases(&dep.package, &dep.current).await?)),
            None => Ok(Vec::new()),
        }
    }

    async fn locked_release(&self, dep: &Dependency, _fetch: &FetchContext<'_>) -> Result<Release> {
        let published_at = match dep.package.registry.as_deref() {
            Some(CONDA) => {
                self.conda
                    .published_at(&dep.package, &dep.current, &dep.artifacts)
                    .await?
            }
            Some(_) => {
                self.pypi
                    .published_at(&dep.package, &dep.current, &[])
                    .await?
            }
            None => None,
        };
        Ok(locked_release(dep, published_at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cooldown_registry::HttpOptions;
    use cooldown_uv::pypi::PYPI;
    use indoc::indoc;

    const LOCK: &str = indoc! {"
        version: 1
        package:
        - name: numpy
          version: 2.0.0
          manager: conda
          platform: linux-64
          dependencies: {}
          url: https://conda.anaconda.org/conda-forge/linux-64/numpy-2.0.0-py312h22e1c76_0.conda
          hash:
            md5: 7a4ac8ec4b3a2f8d0f9f5c0f2f8d8b8a
        - name: iniconfig
          version: 2.0.0
          manager: pip
          platform: linux-64
          dependencies: {}
          url: https://pypi.example/iniconfig-2.0.0-py3-none-any.whl
          hash: {}
    "};

    struct Fixture {
        /// Holds the project and the HTTP cache for as long as the fixture lives.
        _directory: tempfile::TempDir,
        project: Project,
        tool: CondaTool,
    }

    fn fixture() -> Result<Fixture> {
        let directory = tempfile::tempdir()?;
        let root = Utf8Path::from_path(directory.path())
            .ok_or_else(|| CoreError::PathEncoding("non-UTF-8 temporary directory".into()))?;
        std::fs::write(root.join(LOCKFILE), LOCK)?;
        let environment = "dependencies:\n- numpy\n";
        std::fs::write(root.join("environment.yaml"), environment)?;
        let project = Project::detected(root.to_owned(), CONDA_ID, root.join(LOCKFILE));
        // Offline with an empty cache, so asking a registry fails.
        let http = SharedHttp::new(
            root.join("cache"),
            HttpOptions {
                offline: true,
                ..HttpOptions::default()
            },
        )?;
        Ok(Fixture {
            _directory: directory,
            project,
            tool: CondaTool::from_http(http),
        })
    }

    /// The final gate compares two locked versions of a package by the rules of its registry.
    /// Python sorts a development release before a release candidate, and conda after it.
    #[test]
    fn a_package_compares_by_the_rules_of_its_registry() -> Result<()> {
        let tool = fixture()?.tool;
        let from = |registry: &str| PackageId::new(CONDA_ID, "bokeh", Some(registry.to_owned()));
        let compare = |registry| tool.compare_versions(&from(registry), "3.10.1.dev0", "3.10.1rc1");
        assert_eq!(compare(PYPI), Some(std::cmp::Ordering::Less));
        assert_eq!(compare(CONDA), Some(std::cmp::Ordering::Greater));
        assert_eq!(tool.classify_update_kind(&from(PYPI), "9e", "10e"), None);
        assert_eq!(
            tool.classify_update_kind(&from(CONDA), "9e", "10e"),
            Some(UpdateKind::Major)
        );
        Ok(())
    }

    /// The environment file tells direct from transitive packages, and a package from another
    /// index has no registry, so its age is unknown rather than that of a public namesake.
    #[tokio::test]
    async fn a_package_of_another_index_has_an_unknown_age() -> Result<()> {
        let fixture = fixture()?;
        let deps = fixture
            .tool
            .dependencies(&fixture.project, DepScope::Graph)
            .await?;
        let [iniconfig, numpy] = deps.as_slice() else {
            return Err(CoreError::System(format!(
                "expected two packages: {deps:?}"
            )));
        };
        assert!(numpy.direct);
        assert_eq!(numpy.package.registry.as_deref(), Some(CONDA));
        assert!(!iniconfig.direct);
        assert_eq!(iniconfig.package.registry, None);

        let fetch = FetchContext {
            project: &fixture.project,
            artifacts: cooldown_core::ArtifactScope::Environment,
            batch: None,
        };
        let locked = fixture.tool.locked_release(iniconfig, &fetch).await?;
        assert_eq!(locked.published_at, None);
        let releases = fixture
            .tool
            .releases(iniconfig, &fetch, CandidateScope::CurrentMajorOnly)
            .await?;
        assert!(releases.is_empty());
        Ok(())
    }

    #[test]
    fn mixed_registry_graphs_have_no_single_osv_ecosystem() {
        let cache = tempfile::tempdir().expect("cache");
        let http = SharedHttp::new(cache.path(), HttpOptions::default()).expect("http");
        assert_eq!(
            CondaTool::from_http(http).capabilities().advisory_ecosystem,
            None
        );
    }
}
