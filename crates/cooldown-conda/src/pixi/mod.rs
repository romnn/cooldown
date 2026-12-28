//! The pixi [`Tool`](cooldown_core::Tool): the graph of every environment and platform from
//! `pixi.lock`, the direct split from the manifest, and anaconda.org or PyPI publish times, with a
//! conda package's current age read from the builds the lock holds.
//!
//! An apply locks the project once per batch in a scratch copy whose manifest pins each target
//! and cooldown's cutoff, checks the result against the lock it started from and publishes only
//! `pixi.lock`.

mod land;
mod lock;
mod manifest;

use crate::lock::Kind;
use crate::registry::{CHANNEL, CONDA, Conda};
use crate::tool::{date_locked, locked_release};
use crate::version::versions_of;
use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_adapter_util::{
    Driver, build_registry_releases, canonical_path, single_lock_journal, verify_current_unknown,
};
use cooldown_core::{
    ApplyAttempt, ApplyObserver, ApplyReport, ArtifactId, CandidateScope, Capabilities, Change,
    CoreError, DepScope, Dependency, FetchContext, LockVerifyReport, NativePolicyLayer, PackageId,
    PackageRegistry, Plan, PreparedMutation, Project, ProjectMarker, ProjectMutationJournal,
    RawRelease, Release, ReleaseFetcher, Result, ToolId, ToolRead, ToolWrite, UpdateKind,
    VerifyReport, Version,
};
use cooldown_registry::SharedHttp;
use cooldown_uv::PyPi;
use cooldown_uv::pypi::PYPI;
use jiff::Timestamp;
use manifest::Manifest;
use std::collections::{BTreeMap, BTreeSet};

/// The [`ToolId`] for the pixi adapter (`"pixi"`).
const PIXI_ID: ToolId = ToolId("pixi");

/// The lock pixi writes, which is the project marker and the resolved graph.
const LOCKFILE: &str = "pixi.lock";

/// The pixi implementation of the [`Tool`](cooldown_core::Tool) port.
pub struct PixiTool {
    conda: Conda,
    pypi: PyPi,
    driver: Driver,
}

/// One version of a package the lock holds somewhere.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct LockedVersion {
    kind: Kind,
    name: String,
    version: String,
    /// The index or URL a Python package comes from, unless it is PyPI.
    index: Option<String>,
}

/// What every binding of one [`LockedVersion`] says of it.
#[derive(Default)]
struct Bound {
    /// Whether another package pins any binding exactly.
    capped: bool,
    /// Each of its conda builds, as [`build_id`] observes it.
    builds: BTreeSet<String>,
}

/// One conda build as a graph read observes it: its channel, its digest and its upload time in
/// milliseconds, or `undated`, which a dependency carries as one of its artifacts.
///
/// The age travels with the observation, so a rebuild the lock takes at the same version is
/// another artifact, and the answers cached for the dependency are keyed apart.
fn build_id(binding: &lock::Binding) -> String {
    let uploaded = binding.uploaded.map_or_else(
        || "undated".to_owned(),
        |at| at.as_millisecond().to_string(),
    );
    format!("{} {}@{uploaded}", binding.source, binding.identity)
}

/// Whether all `builds` a dependency is locked at come from conda-forge, on a mirror or not.
fn from_conda_forge(builds: &[ArtifactId]) -> bool {
    builds.iter().all(|build| {
        let channel = build.0.split_once(' ').map(|(channel, _)| channel);
        channel.and_then(|channel| channel.rsplit('/').next()) == Some(CHANNEL)
    })
}

/// When the newest of the conda `builds` a dependency is locked at was uploaded, or `None` when
/// any of them records no time, since the others cannot tell how young that one is.
///
/// A conda version is rebuilt under its own number, so a build the lock holds can be far younger
/// than the version's first upload.
fn locked_age(builds: &[ArtifactId]) -> Option<Timestamp> {
    let ages: Option<Vec<Timestamp>> = builds
        .iter()
        .map(|build| {
            let (_, millis) = build.0.rsplit_once('@')?;
            Timestamp::from_millisecond(millis.parse().ok()?).ok()
        })
        .collect();
    ages?.into_iter().max()
}

/// The ecosystem a change moves a package in.
fn kind_of(change: &Change) -> Kind {
    if change.package.registry.as_deref() == Some(CONDA) {
        Kind::Conda
    } else {
        Kind::Pypi
    }
}

/// The registry name a package of `kind` is tagged with.
fn registry_of(kind: Kind) -> &'static str {
    match kind {
        Kind::Conda => CONDA,
        Kind::Pypi => PYPI,
    }
}

impl PixiTool {
    /// Creates the adapter from the conda and PyPI registry clients.
    #[must_use]
    pub fn new(conda: Conda, pypi: PyPi) -> Self {
        PixiTool {
            conda,
            pypi,
            driver: Driver::new("pixi"),
        }
    }

    /// Creates the adapter from a shared HTTP client, building both registry clients.
    #[must_use]
    pub fn from_http(http: SharedHttp) -> Self {
        PixiTool::new(Conda::new(http.clone()), PyPi::new(http))
    }

    fn registry(&self, dep: &Dependency) -> &dyn PackageRegistry {
        if dep.package.registry.as_deref() == Some(CONDA) {
            &self.conda
        } else {
            &self.pypi
        }
    }
}

#[async_trait]
impl ToolRead for PixiTool {
    fn version_command(&self) -> Option<cooldown_core::trace::ToolVersionCommand> {
        Some(cooldown_core::trace::ToolVersionCommand {
            program: self.driver.program().to_string(),
            arguments: vec!["--version".into()],
        })
    }

    fn evidence(&self, project: &Project) -> Result<cooldown_core::trace::Evidence> {
        use cooldown_core::trace::GraphCoverage;
        let mut evidence = cooldown_adapter_util::evidence::native(
            project,
            LOCKFILE,
            GraphCoverage::Inventory {
                reason: "native lock retains its original platform-specific package evidence"
                    .into(),
            },
            &["pixi.toml", "pyproject.toml"],
            &[".pixi/config.toml"],
        );
        cooldown_adapter_util::evidence::environment(
            &mut evidence,
            &["PIXI_HOME", "PIXI_CONFIG_FILE", "PIXI_NO_CONFIG"],
        );
        Ok(evidence)
    }

    fn id(&self) -> ToolId {
        PIXI_ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            has_pseudo: false,
            has_incompatible: false,
            has_dist_tags: false,
            can_sync: true,
            artifact_granular: false,
            // Conda and PyPI packages share this graph, so no single OSV ecosystem is safe.
            advisory_ecosystem: None,
            honors_generated_members: false,
        }
    }

    fn project_marker(&self) -> ProjectMarker {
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

    /// `check` refuses every `pixi.lock`.
    async fn unjudged(&self, _project: &Project) -> Result<Vec<cooldown_core::UnjudgedPackage>> {
        Ok(Vec::new())
    }

    async fn dependencies(&self, project: &Project, scope: DepScope) -> Result<Vec<Dependency>> {
        let lock = lock::read(&std::fs::read_to_string(project.root.join(LOCKFILE))?)?;
        let manifest = Manifest::read(&project.root)?;
        let mut versions: BTreeMap<LockedVersion, Bound> = BTreeMap::new();
        for (slot, binding) in &lock.bindings {
            let bound = versions
                .entry(LockedVersion {
                    kind: slot.kind,
                    name: slot.name.clone(),
                    version: binding.version.clone(),
                    index: (slot.kind == Kind::Pypi && binding.source != lock::PUBLIC_PYPI)
                        .then(|| binding.source.clone()),
                })
                .or_default();
            bound.capped |= binding.capped;
            if slot.kind == Kind::Conda {
                bound.builds.insert(build_id(binding));
            }
        }
        let mut deps = Vec::new();
        for (locked, bound) in versions {
            let LockedVersion {
                kind,
                name,
                version: current,
                index,
            } = locked;
            // A package is direct wherever the manifest declares it, though cooldown lands only
            // what the top-level tables pin.
            let direct = manifest
                .as_ref()
                .is_some_and(|manifest| !manifest.declarations(kind, &name).is_empty());
            if scope == DepScope::Direct && !direct {
                continue;
            }
            deps.push(Dependency {
                package: PackageId::new(PIXI_ID, name, Some(registry_of(kind).to_owned()))
                    .with_index(index.as_deref()),
                // No advisory-database ecosystem maps conda channels (see `capabilities`), so no
                // package carries an advisory identity.
                advisory_identity: None,
                current_quality: (versions_of(Some(registry_of(kind))).classify_quality)(&current),
                graph_ceiling: bound.capped.then(|| Version::new(current.clone())),
                current: Version::new(current),
                direct,
                artifacts: bound.builds.into_iter().map(ArtifactId).collect(),
                graph_floor: None,
                declared_bound: None,
                members: Vec::new(),
                pinned: false,
                hold_edges: Vec::new(),
            });
        }
        Ok(deps)
    }

    async fn native_policy(&self, project: &Project) -> Result<Option<NativePolicyLayer>> {
        Ok(Manifest::read(&project.root)?.and_then(|manifest| manifest.native_policy()))
    }

    async fn verify_lock_current(&self, _project: &Project) -> Result<LockVerifyReport> {
        Ok(verify_current_unknown(LOCKFILE))
    }
}

#[async_trait]
impl ReleaseFetcher for PixiTool {
    async fn releases(
        &self,
        dep: &Dependency,
        _fetch: &FetchContext<'_>,
        _candidates: CandidateScope,
    ) -> Result<Vec<Release>> {
        let registry = dep.package.registry.as_deref();
        if registry == Some(CONDA) && !from_conda_forge(&dep.artifacts) {
            // The client reads conda-forge only, which may have another package of that name.
            return Ok(vec![locked_release(dep, locked_age(&dep.artifacts))]);
        }
        let listed = self
            .registry(dep)
            .releases(&dep.package, &dep.current)
            .await;
        let raw: Vec<RawRelease> = match listed {
            // Another index can have a private package, which PyPI does not know.
            Err(CoreError::NotFound(_)) if dep.package.index().is_some() => Vec::new(),
            listed => listed?,
        };
        let versions = versions_of(registry);
        let mut releases = build_registry_releases(dep.current.as_str(), raw, versions);
        if registry == Some(CONDA) {
            date_locked(&mut releases, dep, locked_age(&dep.artifacts));
        }
        Ok(releases)
    }

    async fn locked_release(&self, dep: &Dependency, _fetch: &FetchContext<'_>) -> Result<Release> {
        let published_at = if dep.package.registry.as_deref() == Some(CONDA) {
            locked_age(&dep.artifacts)
        } else {
            self.pypi
                .published_at(&dep.package, &dep.current, &[])
                .await?
        };
        Ok(locked_release(dep, published_at))
    }
}

#[async_trait]
impl ToolWrite for PixiTool {
    fn mutation_tool(&self) -> ToolId {
        PIXI_ID
    }

    fn lock_reporting(&self) -> cooldown_core::LockReporting {
        cooldown_core::LockReporting::Unpaired { lock: "pixi.lock" }
    }

    // A preview copies what an apply's scratch copy holds, so pixi locks the same project in
    // both, and fails where the apply would hold the batch for what no copy can reproduce.
    async fn external_resolve_roots(&self, project: &Project) -> Result<Vec<Utf8PathBuf>> {
        let Some(manifest) = Manifest::read(&project.root)? else {
            return Ok(Vec::new());
        };
        let root = canonical_path(&project.root)?;
        let links = land::find_links(&root, &manifest).map_err(CoreError::Config)?;
        let mut roots = land::inputs(&root, &manifest, &links)?;
        // A file root brings its directory along, so only an empty flat index needs its own.
        let empty: Vec<Utf8PathBuf> = links
            .into_iter()
            .filter(|link| {
                !roots
                    .iter()
                    .any(|file| file.parent() == Some(link.as_path()))
            })
            .collect();
        roots.extend(empty);
        Ok(roots)
    }

    async fn mutation_journal(
        &self,
        project: &Project,
        _plan: &Plan,
    ) -> Result<ProjectMutationJournal> {
        single_lock_journal(&project.root, Utf8Path::new(LOCKFILE))
    }

    async fn apply(&self, mutation: &PreparedMutation) -> Result<ApplyReport> {
        let (project, plan, journal) = mutation.parts_for(self)?;
        land::relock(
            &self.driver,
            project,
            plan,
            &mut journal.state_for(journal)?,
        )
        .await
    }

    async fn apply_with_observer(
        &self,
        mutation: &PreparedMutation,
        _observer: &dyn ApplyObserver,
    ) -> Result<ApplyAttempt> {
        let (project, plan, journal) = mutation.parts_for(self)?;
        // The apply starts from the prepared state and hands back that state, advanced only by its
        // own write, never a capture of the disk, so a lock someone else changed after preparing
        // is neither published over nor taken for cooldown's own, and a rollback refuses to
        // overwrite it.
        let mut owned = journal.state_for(journal)?;
        let report = land::relock(&self.driver, project, plan, &mut owned).await;
        mutation.finished_attempt(report, &owned)
    }

    async fn build(&self, project: &Project) -> Result<VerifyReport> {
        let args = ["install", "--locked", "--all"].map(ToString::to_string);
        self.driver
            .verify(&project.root, &args, "pixi install succeeded")
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A preview copies the files of each flat index, a directory only for one that holds none,
    /// and fails, as the apply holds, once a link sits in one.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_preview_copies_flat_indexes_and_refuses_a_link() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let http = SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default())?;
        let tool = PixiTool::from_http(http);
        let dir = tempfile::tempdir()?;
        let root = canonical_path(Utf8Path::from_path(dir.path()).ok_or_else(|| {
            CoreError::PathEncoding("the temporary directory is not UTF-8".to_owned())
        })?)?;
        for index in ["wheels", "empty"] {
            std::fs::create_dir_all(root.join(index))?;
        }
        std::fs::write(root.join("wheels").join("a-1-py3-none-any.whl"), "wheel")?;
        std::fs::write(
            root.join("pixi.toml"),
            indoc::indoc! {r#"
                [pypi-options]
                find-links = [{ path = "./wheels" }, { path = "./empty" }, { path = "." }]
            "#},
        )?;
        let project = Project::detected(root.clone(), PIXI_ID, root.join(LOCKFILE));

        let roots = tool.external_resolve_roots(&project).await?;

        assert!(roots.contains(&root.join("wheels").join("a-1-py3-none-any.whl")));
        assert!(roots.contains(&root.join("empty")));
        assert!(
            !roots.contains(&root) && !roots.contains(&root.join("wheels")),
            "{roots:?}"
        );

        std::os::unix::fs::symlink(
            root.join("wheels").join("a-1-py3-none-any.whl"),
            root.join("wheels").join("b-1-py3-none-any.whl"),
        )?;
        let refused = tool.external_resolve_roots(&project).await;
        assert!(
            matches!(&refused, Err(CoreError::Config(detail)) if detail.contains("holds the link")),
            "{refused:?}"
        );
        Ok(())
    }

    /// A conda package is as young as the newest build the graph read saw it locked at, and of
    /// unknown age once one of them records no time, rather than taking the age of the others.
    #[test]
    fn an_undated_build_leaves_the_age_unknown() -> std::result::Result<(), jiff::Error> {
        let binding = |identity: &str, uploaded: Option<Timestamp>| lock::Binding {
            version: "1.3.1".to_owned(),
            url: String::new(),
            identity: identity.to_owned(),
            source: String::new(),
            uploaded,
            capped: false,
        };
        let older = Timestamp::from_second(1_700_000_000)?;
        let newer = Timestamp::from_second(1_710_000_000)?;
        let observed = |builds: &[lock::Binding]| -> Vec<ArtifactId> {
            builds
                .iter()
                .map(|build| ArtifactId(build_id(build)))
                .collect()
        };

        let dated = observed(&[binding("a", Some(older)), binding("b", Some(newer))]);
        assert_eq!(locked_age(&dated), Some(newer));
        let undated = observed(&[binding("a", Some(newer)), binding("b", None)]);
        assert_eq!(locked_age(&undated), None);
        Ok(())
    }

    /// Only the lock tells a private package of another index from one that PyPI lost.
    #[tokio::test]
    async fn a_python_package_says_which_index_it_comes_from() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path())
            .ok_or_else(|| CoreError::PathEncoding("non-UTF-8 temporary directory".into()))?;
        std::fs::write(
            root.join(LOCKFILE),
            indoc::indoc! {"
                version: 7
                environments:
                  default:
                    packages:
                      linux-64:
                      - pypi: https://files.pythonhosted.org/packages/aa/idna-3.6-py3-none-any.whl
                      - pypi: https://quay.example/files/lantern-1.0-py3-none-any.whl
                      osx-64:
                      - pypi: https://quay.example/files/idna-3.6-py3-none-any.whl
                packages:
                - pypi: https://files.pythonhosted.org/packages/aa/idna-3.6-py3-none-any.whl
                  name: idna
                  version: '3.6'
                - pypi: https://quay.example/files/idna-3.6-py3-none-any.whl
                  name: idna
                  version: '3.6'
                  index: https://quay.example/simple
                - pypi: https://quay.example/files/lantern-1.0-py3-none-any.whl
                  name: lantern
                  version: '1.0'
                  index: https://quay.example/simple
            "},
        )?;
        let http = SharedHttp::new(
            root.join("cache"),
            cooldown_registry::HttpOptions::default(),
        )?;
        let tool = PixiTool::from_http(http);
        let project = Project::detected(root.to_owned(), PIXI_ID, root.join(LOCKFILE));

        let deps = tool.dependencies(&project, DepScope::Graph).await?;
        let indexes: Vec<_> = deps
            .iter()
            .map(|dep| (dep.package.name.as_str(), dep.package.index()))
            .collect();
        let quay = Some("https://quay.example/simple");
        assert_eq!(indexes, [("idna", None), ("idna", quay), ("lantern", quay)]);
        Ok(())
    }

    /// conda-forge says nothing about a package of the same name that another channel serves, not
    /// even on one platform only: the lock dates it, and nothing else is known of it.
    #[tokio::test]
    async fn conda_forge_answers_only_for_its_own_packages() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path())
            .ok_or_else(|| CoreError::PathEncoding("non-UTF-8 temporary directory".into()))?;
        std::fs::write(
            root.join(LOCKFILE),
            indoc::indoc! {"
                version: 7
                environments:
                  default:
                    packages:
                      linux-64:
                      - conda: https://conda.anaconda.org/conda-forge/linux-64/own-1.0-h0_0.conda
                      - conda: https://conda.anaconda.org/conda-forge/linux-64/both-1.0-h0_0.conda
                      - conda: https://conda.anaconda.org/other/linux-64/other-1.0-h0_0.conda
                      osx-64:
                      - conda: https://conda.anaconda.org/other/osx-64/both-1.0-h0_0.conda
                packages:
                - conda: https://conda.anaconda.org/conda-forge/linux-64/own-1.0-h0_0.conda
                  timestamp: 1700000000000
                - conda: https://conda.anaconda.org/conda-forge/linux-64/both-1.0-h0_0.conda
                  timestamp: 1700000000000
                - conda: https://conda.anaconda.org/other/linux-64/other-1.0-h0_0.conda
                  timestamp: 1700000000000
                - conda: https://conda.anaconda.org/other/osx-64/both-1.0-h0_0.conda
                  timestamp: 1700000000000
            "},
        )?;
        // conda-forge has a withdrawn 1.0 and a newer version of each name.
        let cache = root.join("cache");
        for name in ["own", "both", "other"] {
            cooldown_registry::cache::write_entry(
                cache.as_std_path(),
                &format!("https://api.anaconda.org/package/{CHANNEL}/{name}"),
                &cooldown_registry::CacheEntry {
                    fetched_at: Timestamp::now().to_string(),
                    etag: None,
                    status: 200,
                    body: serde_json::json!({ "files": [
                        { "version": "1.0", "labels": ["main", "broken"] },
                        { "version": "1.1", "labels": ["main"] },
                    ]})
                    .to_string(),
                    request_body: None,
                    last_modified: None,
                },
            )?;
        }
        let options = cooldown_registry::HttpOptions {
            offline: true,
            ..Default::default()
        };
        let tool = PixiTool::from_http(SharedHttp::new(cache, options)?);
        let project = Project::detected(root.to_owned(), PIXI_ID, root.join(LOCKFILE));
        let fetch = FetchContext {
            project: &project,
            artifacts: cooldown_core::ArtifactScope::Environment,
            batch: None,
        };

        let mut known = Vec::new();
        for dep in tool.dependencies(&project, DepScope::Graph).await? {
            let releases = tool
                .releases(&dep, &fetch, CandidateScope::AllowCrossMajor)
                .await?;
            for release in releases {
                let dated = release.published_at.is_some();
                known.push(format!(
                    "{} {} dated={dated} yanked={}",
                    dep.package.name, release.version, release.yanked
                ));
            }
        }
        assert_eq!(
            known,
            [
                "both 1.0 dated=true yanked=false",
                "other 1.0 dated=true yanked=false",
                "own 1.0 dated=true yanked=true",
                "own 1.1 dated=false yanked=false",
            ]
        );
        Ok(())
    }
}
