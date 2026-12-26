//! The conda-lock [`Tool`](cooldown_core::Tool).
//! The lockfile pins a mix of conda-channel and PyPI packages, so — like the
//! Deno adapter — this tool carries two registry clients and dispatches each
//! dependency's publish-time lookup to the one named on its [`PackageId`].
//! The lock is read, never written.
//! Versions use the PEP 440 model reused from [`cooldown_uv`] (a close
//! approximation of conda's own ordering for the common `X.Y.Z` shapes).

use crate::lock;
use crate::registry::{CONDA, Conda};
use async_trait::async_trait;
use camino::Utf8Path;
use cooldown_adapter_util::{
    RegistryVersionClassifier, build_registry_releases, verify_current_unknown,
};
use cooldown_core::{
    ApplyAttempt, ApplyObserver, ApplyReport, CandidateScope, Capabilities, Change, DepScope,
    Dependency, FetchContext, LockVerifyReport, NativePolicyLayer, PackageId, PackageRegistry,
    Plan, PreparedMutation, Project, ProjectMarker, ProjectMutationJournal, RawRelease, Release,
    ReleaseFetcher, ReleaseOrder, ReleaseQuality, Result, SkipReason, Skipped, ToolId, ToolRead,
    ToolWrite, UpdateKind, VerifyReport, Version,
};
use cooldown_registry::SharedHttp;
use cooldown_uv::version;
use cooldown_uv::{PyPi, published_at_for_artifacts};
use std::collections::HashSet;

/// The [`ToolId`] for the conda-lock adapter (`"conda"`).
const CONDA_ID: ToolId = ToolId("conda");

/// The lock conda-lock writes, which is the project marker and the resolved graph.
const LOCKFILE: &str = "conda-lock.yml";

/// The names conda gives the file that declares an environment, in the order they are looked for.
const ENVIRONMENT_FILES: [&str; 2] = ["environment.yml", "environment.yaml"];

/// The conda-lock implementation of the [`Tool`](cooldown_core::Tool) port.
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

/// The package names the project's `environment.yml` declares, or `None` without one, so the caller
/// treats every locked package as direct.
fn declared_names(root: &Utf8Path) -> Result<Option<HashSet<String>>> {
    for name in ENVIRONMENT_FILES {
        match std::fs::read_to_string(root.join(name)) {
            Ok(content) => return lock::declared_names(&content).map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(None)
}

pub(crate) fn classify_quality(v: &str) -> ReleaseQuality {
    if version::is_prerelease(v) {
        ReleaseQuality::Prerelease
    } else {
        ReleaseQuality::Stable
    }
}

pub(crate) fn build_releases(current: &str, raw: Vec<RawRelease>) -> Vec<Release> {
    build_registry_releases(
        current,
        raw,
        RegistryVersionClassifier {
            is_valid: |value| version::parse(value).is_some(),
            compare: version::compare,
            major_key: version::major_key,
            major_number: version::major_number,
            classify_kind: version::classify_kind,
            classify_quality,
        },
    )
}

#[async_trait]
impl ToolRead for CondaTool {
    fn evidence(&self, project: &Project) -> Result<cooldown_core::trace::Evidence> {
        use cooldown_core::trace::GraphCoverage;
        let mut evidence = cooldown_adapter_util::evidence::native(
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

    fn classify_update_kind(&self, from: &str, to: &str) -> Option<UpdateKind> {
        version::classify_kind(from, to)
    }

    fn compare_versions(&self, left: &str, right: &str) -> Option<std::cmp::Ordering> {
        Some(version::compare(left, right))
    }

    async fn dependencies(&self, project: &Project, scope: DepScope) -> Result<Vec<Dependency>> {
        // The lock does not mark direct vs. transitive, so a package the environment file names is
        // direct and the rest transitive.
        let lock = lock::read(&std::fs::read_to_string(project.root.join(LOCKFILE))?)?;
        let declared = declared_names(&project.root)?.filter(|names| !names.is_empty());
        let deps = lock.into_iter().map(|package| {
            let direct = declared
                .as_ref()
                .is_none_or(|names| names.contains(&lock::normalize_name(&package.name)));
            let current = Version::new(package.version);
            Dependency {
                package: PackageId::new(
                    CONDA_ID,
                    package.name,
                    package.registry.map(ToOwned::to_owned),
                ),
                // No advisory-database ecosystem maps conda channels (see `capabilities`), so
                // no package carries an advisory identity.
                advisory_identity: None,
                current_quality: classify_quality(current.as_str()),
                graph_ceiling: package.capped.then(|| current.clone()),
                current,
                direct,
                artifacts: package.files,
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
        let raw = match dep.package.registry.as_deref() {
            Some(CONDA) => {
                let mut raw = self.conda.releases(&dep.package, &dep.current).await?;
                for release in &mut raw {
                    if release.version == dep.current {
                        release.published_at =
                            published_at_for_artifacts(&release.artifacts, &dep.artifacts);
                    }
                }
                raw
            }
            Some(_) => self.pypi.releases(&dep.package, &dep.current).await?,
            None => Vec::new(),
        };
        Ok(build_releases(dep.current.as_str(), raw))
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
        Ok(Release {
            version: dep.current.clone(),
            order: ReleaseOrder(Vec::new()),
            major: version::major_key(dep.current.as_str()),
            major_number: version::major_number(dep.current.as_str()),
            kind_from_current: None,
            beyond_declared_bound: false,
            beyond_latest_tag: false,
            needs_rust: None,
            published_at,
            yanked: false,
            quality: dep.current_quality,
        })
    }
}

/// A `conda-lock.yml` is only read, so every change is held.
///
/// conda-lock has no way to write a lock that keeps chosen versions, and `conda install` changes
/// the active environment rather than the lock.
#[async_trait]
impl ToolWrite for CondaTool {
    fn mutation_tool(&self) -> ToolId {
        CONDA_ID
    }

    async fn mutation_journal(
        &self,
        project: &Project,
        _plan: &Plan,
    ) -> Result<ProjectMutationJournal> {
        ProjectMutationJournal::capture(&project.root, [Utf8Path::new(LOCKFILE)])
    }

    async fn apply(&self, mutation: &PreparedMutation) -> Result<ApplyReport> {
        let (_, plan, _) = mutation.parts_for(self)?;
        Ok(ApplyReport {
            skipped: hold_all(plan, "cooldown reads conda-lock.yml but cannot change it"),
            ..ApplyReport::default()
        })
    }

    async fn apply_with_observer(
        &self,
        mutation: &PreparedMutation,
        _observer: &dyn ApplyObserver,
    ) -> Result<ApplyAttempt> {
        let (_, _, journal) = mutation.parts_for(self)?;
        let report = self.apply(mutation).await;
        mutation.finished_attempt(report, &journal.state_for(journal)?)
    }

    async fn build(&self, _project: &Project) -> Result<VerifyReport> {
        Ok(VerifyReport {
            ok: true,
            detail: "cooldown changes nothing in a conda project, so there is nothing to build"
                .into(),
        })
    }
}

/// Every change of `plan`, held as not eligible for `detail`.
pub(crate) fn hold_all(plan: &Plan, detail: &str) -> Vec<Skipped> {
    plan.changes
        .iter()
        .map(|change| hold(change, detail.to_owned()))
        .collect()
}

/// `change`, held as not eligible for `detail`.
pub(crate) fn hold(change: &Change, detail: String) -> Skipped {
    Skipped {
        change: change.clone(),
        reason: SkipReason::NotEligible,
        offending: Some(change.package.clone()),
        detail: Some(detail),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cooldown_core::CoreError;
    use cooldown_registry::HttpOptions;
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

    /// Every change is held with the reason, and the lock stays as it was.
    #[tokio::test]
    async fn every_change_is_held() -> Result<()> {
        let fixture = fixture()?;
        let plan = Plan {
            changes: vec![Change {
                package: PackageId::new(CONDA_ID, "numpy", Some(CONDA.to_string())),
                from: Version::new("2.0.0"),
                to: Version::new("2.5.5"),
                kind: UpdateKind::Minor,
                downgrade: false,
                direct: true,
                members: Vec::new(),
            }],
            ..Plan::default()
        };
        let mutation = PreparedMutation::prepare(&fixture.tool, &fixture.project, &plan).await?;

        let report = fixture.tool.apply(&mutation).await?;

        let ([], [held]) = (report.applied.as_slice(), report.skipped.as_slice()) else {
            return Err(CoreError::System(format!("expected one hold: {report:?}")));
        };
        assert_eq!(held.reason, SkipReason::NotEligible);
        assert_eq!(
            held.detail.as_deref(),
            Some("cooldown reads conda-lock.yml but cannot change it")
        );
        assert_eq!(
            std::fs::read_to_string(fixture.project.root.join(LOCKFILE))?,
            LOCK
        );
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
