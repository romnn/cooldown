//! The generic PyPI-backed [`Tool`](cooldown_core::Tool) for non-uv
//! Python projects, parameterised by a [`PyLayout`] (pip or Poetry).
//! Both resolve from PyPI and share the PEP 440 version model —
//! reused wholesale from [`cooldown_uv`] — and differ only in
//! which files they read and how their CLI re-pins a dependency.

use crate::declaration;
use crate::{lock, requirements};
use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_adapter_util::{
    Driver, RegistryVersionClassifier, build_registry_releases, verify_current_unknown,
};
use cooldown_core::{
    ApplyAttempt, ApplyObserver, ApplyReport, CandidateScope, Capabilities, Change, CoreError,
    DepScope, Dependency, FetchContext, LockVerifyReport, NativePolicyLayer, PackageId,
    PackageRegistry, Plan, PreparedMutation, Project, ProjectMarker, ProjectMutationFile,
    ProjectMutationJournal, ProjectMutationState, RawRelease, Release, ReleaseFetcher,
    ReleaseOrder, ReleaseQuality, ResolveInputs, Result, SkipReason, Skipped, ToolId, ToolRead,
    ToolWrite, UnjudgedPackage, UpdateKind, VerifyReport, Version,
};
use cooldown_registry::SharedHttp;
use cooldown_uv::PyPi;
use cooldown_uv::pypi::PYPI;
use cooldown_uv::version;
use std::collections::HashMap;
use std::marker::PhantomData;

/// The per-tool knobs the generic adapter needs: identity, the files it reads, the driver binary,
/// and how to split resolved deps into direct/transitive.
pub trait PyLayout: Send + Sync + 'static {
    /// The tool's canonical [`ToolId`] (`pip` or `poetry`).
    const ID: ToolId;
    /// The file detected as the project marker and read for resolved versions.
    const LOCKFILE: &'static str;
    /// The manifest read for the direct-dependency set (the same file as the lock, for pip).
    const MANIFEST: &'static str;
    /// The driver binary, shelled out to for apply/build.
    const BIN: &'static str;
    /// Reads the resolved [`ResolvedDep`] set of `project`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Filesystem`] or [`CoreError::LockUnreadable`] for a file the layout
    /// cannot read.
    fn read(project: &Project) -> Result<Vec<ResolvedDep>>;

    /// The files of `project` an apply may write, relative to its root.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Filesystem`] when a file that names others cannot be read.
    fn written_files(project: &Project) -> Result<Vec<Utf8PathBuf>>;

    /// The driver args for the opt-in `--build` step.
    fn build_args() -> Vec<String>;

    /// Whether the layout's ambient configuration leaves its pins' PyPI origin claims intact —
    /// a veto joined onto every pin's [`ResolvedDep::pypi`]. The in-file evidence still decides
    /// the grant; this can only withhold it.
    fn ambient_origin_intact(project: &Project) -> bool;

    /// Whether the lock records each package's origin, as Poetry's does.
    ///
    /// Without such a record a pin comes from wherever pip's configuration sends it, which only
    /// the selected pip executable can state (`pip config list`): its site configuration lives at
    /// the *interpreter's* `sys.prefix`, a location no static walk can find behind a shim (mise,
    /// pyenv).
    const RECORDS_ORIGIN: bool;
}

/// One resolved distribution from a [`PyLayout`]'s lock + manifest.
pub struct ResolvedDep {
    /// The distribution name as recorded in the lock.
    pub name: String,
    /// The resolved (locked) version.
    pub version: String,
    /// Whether the manifest declares the distribution directly (vs. a transitive dependency).
    pub direct: bool,
    /// Whether the distribution's origin is provably PyPI (see [`lock::ResolvedPin::pypi`]).
    pub pypi: bool,
    /// Whether the author pinned the distribution to one version, which only they may move.
    pub pinned: bool,
    /// The declared constraint that holds until `--rewrite`, such as `<2` or `1.*`.
    pub declared_bound: Option<String>,
}

/// pip: a pinned `requirements.txt` is both the manifest and the version source, and every pinned
/// line is treated as direct (a flat requirements file records no graph).
pub struct Pip;
/// Poetry: the resolved graph is `poetry.lock`, and `pyproject.toml` supplies the direct set.
pub struct Poetry;

impl PyLayout for Pip {
    const ID: ToolId = ToolId("pip");
    const LOCKFILE: &'static str = "requirements.txt";
    const MANIFEST: &'static str = "requirements.txt";
    const BIN: &'static str = "pip";

    fn read(project: &Project) -> Result<Vec<ResolvedDep>> {
        Ok(requirements::required(&project.root.join(Self::LOCKFILE))?
            .iter()
            .flat_map(|(_, content)| lock::parse_requirements(content))
            .map(|pin| ResolvedDep {
                name: pin.name,
                version: pin.version,
                direct: true,
                pypi: pin.pypi,
                // Every requirement cooldown reads is an exact pin, and moving it is the upgrade.
                pinned: false,
                declared_bound: None,
            })
            .collect())
    }

    fn written_files(project: &Project) -> Result<Vec<Utf8PathBuf>> {
        requirements::in_project(&project.root, Self::LOCKFILE)
    }

    fn build_args() -> Vec<String> {
        vec!["install".into(), "-r".into(), "requirements.txt".into()]
    }

    /// pip's index options are install-wide and arrive from well past the requirements file
    /// itself: `-r`/`-c` includes, `PIP_*` variables, and every enumerable pip config location.
    fn ambient_origin_intact(project: &Project) -> bool {
        !crate::ambient::reroutes(&project.root.join(Self::LOCKFILE))
    }

    const RECORDS_ORIGIN: bool = false;
}

impl PyLayout for Poetry {
    const ID: ToolId = ToolId("poetry");
    const LOCKFILE: &'static str = "poetry.lock";
    const MANIFEST: &'static str = "pyproject.toml";
    const BIN: &'static str = "poetry";

    fn read(project: &Project) -> Result<Vec<ResolvedDep>> {
        let lock = std::fs::read_to_string(project.root.join(Self::LOCKFILE))?;
        let manifest = std::fs::read_to_string(&project.manifest).unwrap_or_default();
        let direct = lock::parse_poetry_direct(&manifest);
        let declarations = declaration::declarations(&manifest).unwrap_or_default();
        Ok(lock::parse_poetry_lock(&lock)?
            .into_iter()
            .map(|pin| {
                let name = lock::normalize(&pin.name);
                let constraints = || {
                    declarations
                        .iter()
                        .filter(|declaration| declaration.name == name)
                        .map(|declaration| declaration.constraint.as_str())
                };
                ResolvedDep {
                    direct: lock::is_direct(&direct, &pin.name),
                    pinned: constraints().any(declaration::is_exact),
                    declared_bound: declaration::bound(constraints()),
                    name: pin.name,
                    version: pin.version,
                    pypi: pin.pypi,
                }
            })
            .collect())
    }

    fn written_files(_project: &Project) -> Result<Vec<Utf8PathBuf>> {
        Ok(vec![Self::LOCKFILE.into(), Self::MANIFEST.into()])
    }

    fn build_args() -> Vec<String> {
        vec!["install".into()]
    }

    /// Poetry takes resolution sources from the manifest alone; declaring any
    /// `[[tool.poetry.source]]` withdraws the lock's per-package origin claims (see
    /// `crate::ambient::poetry_declares_sources`).
    fn ambient_origin_intact(project: &Project) -> bool {
        !crate::ambient::poetry_declares_sources(&project.manifest)
    }

    const RECORDS_ORIGIN: bool = true;
}

/// The PyPI-backed implementation of the
/// [`Tool`](cooldown_core::Tool) port, generic over a [`PyLayout`].
pub struct PyTool<L> {
    pypi: PyPi,
    driver: Driver,
    /// Whether the driver's effective configuration was confirmed clean, per project root — one
    /// `pip config list` per root per process, matching the port's memoization contract.
    effective_config_clean:
        tokio::sync::Mutex<std::collections::HashMap<camino::Utf8PathBuf, bool>>,
    _layout: PhantomData<fn() -> L>,
}

impl<L: PyLayout> PyTool<L> {
    /// Creates the adapter from a configured [`PyPi`] client.
    #[must_use]
    pub fn new(pypi: PyPi) -> Self {
        PyTool {
            pypi,
            driver: Driver::new(L::BIN),
            effective_config_clean: tokio::sync::Mutex::default(),
            _layout: PhantomData,
        }
    }

    /// Whether the driver binary confirms its effective configuration free of routing options,
    /// memoized per project root. A query that exits non-zero or produces output
    /// [`crate::ambient::effective_config_is_clean`] cannot vouch for is *not* clean: unknown
    /// routing must not pass as none.
    /// A machine without pip has no configuration to route by.
    async fn confirmed_clean(&self, root: &Utf8Path) -> bool {
        let mut cache = self.effective_config_clean.lock().await;
        if let Some(&clean) = cache.get(root) {
            return clean;
        }
        let args = vec!["config".to_string(), "list".to_string()];
        // pip prints an index URL as configured, with any password in it.
        let clean = match self.driver.confidential_stdout(root, &args).await {
            Ok(output) => crate::ambient::effective_config_is_clean(&output),
            Err(_) => is_absent(self.driver.program(), L::BIN),
        };
        cache.insert(root.to_owned(), clean);
        clean
    }

    /// Creates the adapter from a shared HTTP client, building the [`PyPi`] client.
    #[must_use]
    pub fn from_http(http: SharedHttp) -> Self {
        PyTool::new(PyPi::new(http))
    }
}

/// Whether `program` is the tool's default binary and is not installed.
///
/// One that `COOLDOWN_PIP` names but that is not there is a mistake, which says nothing about the
/// pip the user installs with.
fn is_absent(program: &str, default: &str) -> bool {
    program == default && cooldown_adapter_util::program_on_path(program).is_none()
}

fn classify_quality(v: &str) -> ReleaseQuality {
    if version::is_prerelease(v) {
        ReleaseQuality::Prerelease
    } else {
        ReleaseQuality::Stable
    }
}

fn build_releases(current: &str, raw: Vec<RawRelease>) -> Vec<Release> {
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
impl<L: PyLayout> ToolRead for PyTool<L> {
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
            L::LOCKFILE,
            if L::ID == Pip::ID {
                GraphCoverage::Inventory {
                    reason: "requirements pins omit dependency edges".into(),
                }
            } else {
                GraphCoverage::Resolved
            },
            &["setup.cfg", "setup.py"],
            &["pip.conf", "pip.ini", "poetry.toml"],
        );
        if L::ID == Pip::ID {
            evidence.inputs.extend(crate::ambient::evidence_inputs(
                &project.root.join(L::LOCKFILE),
            ));
            cooldown_uv::ambient::record_evidence(&mut evidence, &project.root)?;
        }
        evidence
            .limitations
            .push("executable build backends and setup.py may read additional inputs".into());
        cooldown_adapter_util::evidence::environment(
            &mut evidence,
            &crate::ambient::ENV_ROUTING_VARS,
        );
        cooldown_adapter_util::evidence::environment(
            &mut evidence,
            &["PIP_CONFIG_FILE", "POETRY_CONFIG_DIR", "VIRTUAL_ENV"],
        );
        Ok(evidence)
    }

    fn id(&self) -> ToolId {
        L::ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            has_pseudo: false,
            has_incompatible: false,
            has_dist_tags: false,
            can_sync: true,
            artifact_granular: false,
            advisory_ecosystem: Some("PyPI"),
            honors_generated_members: false,
        }
    }

    fn project_marker(&self) -> cooldown_core::ProjectMarker {
        ProjectMarker {
            marker: L::LOCKFILE,
            manifest: L::MANIFEST,
            alternate_manifests: &[],
            workspace_root: false,
        }
    }

    fn classify_update_kind(
        &self,
        _package: &PackageId,
        from: &str,
        to: &str,
    ) -> Option<UpdateKind> {
        version::classify_kind(from, to)
    }

    fn compare_versions(
        &self,
        _package: &PackageId,
        left: &str,
        right: &str,
    ) -> Option<std::cmp::Ordering> {
        Some(version::compare(left, right))
    }

    /// `check` refuses every `requirements.txt`, and `poetry check` a lock with such a package.
    async fn unjudged(&self, _project: &Project) -> Result<Vec<UnjudgedPackage>> {
        Ok(Vec::new())
    }

    async fn dependencies(&self, project: &Project, scope: DepScope) -> Result<Vec<Dependency>> {
        let resolved = L::read(project)?;
        let routing_intact = L::ambient_origin_intact(project)
            && (L::RECORDS_ORIGIN || self.confirmed_clean(&project.root).await);
        let mut deps = Vec::new();
        for resolved in resolved {
            if scope == DepScope::Direct && !resolved.direct {
                continue;
            }
            // A package that is not known to come from PyPI may be another index's package of the
            // same name, which PyPI's releases and dates say nothing about.
            let from_pypi = resolved.pypi && (L::RECORDS_ORIGIN || routing_intact);
            // An advisory loosens the window of a release still to be resolved, so its identity
            // rests on the configured routing too, whatever the lock records.
            // The lockfile may preserve the author's spelling (`Django`, `jupyter_server`);
            // OSV's `PyPI` ecosystem stores PEP 503-normalized names, and its documents'
            // `affected[]` entries only match the normalized form.
            let advisory_identity = (resolved.pypi && routing_intact)
                .then(|| cooldown_adapter_util::pep503_normalize(&resolved.name));
            deps.push(Dependency {
                package: PackageId::new(L::ID, resolved.name, from_pypi.then(|| PYPI.to_string())),
                advisory_identity,
                current: Version::new(resolved.version.clone()),
                current_quality: classify_quality(&resolved.version),
                direct: resolved.direct,
                artifacts: Vec::new(),
                graph_floor: None,
                graph_ceiling: None,
                declared_bound: resolved.declared_bound,
                members: Vec::new(),
                pinned: resolved.pinned,
                hold_edges: Vec::new(),
            });
        }
        Ok(deps)
    }

    async fn native_policy(&self, _project: &Project) -> Result<Option<NativePolicyLayer>> {
        Ok(None)
    }

    /// Poetry proves its lock with `poetry check --lock`.
    /// A `requirements.txt` has no native notion of being current, so it stays unknown.
    async fn verify_lock_current(&self, project: &Project) -> Result<LockVerifyReport> {
        if L::ID != Poetry::ID {
            return Ok(verify_current_unknown(L::LOCKFILE));
        }
        let scratch = Utf8PathBuf::from_path_buf(self.pypi.cache_dir().join("poetry-verify"))
            .map_err(|path| {
                CoreError::PathEncoding(format!(
                    "cache directory is not valid UTF-8: {}",
                    path.display()
                ))
            })?;
        crate::poetry_check::lock_current(&self.driver, &project.root, &scratch).await
    }
}

#[async_trait]
impl<L: PyLayout> ReleaseFetcher for PyTool<L> {
    async fn releases(
        &self,
        dep: &Dependency,
        _fetch: &FetchContext<'_>,
        _candidates: CandidateScope,
    ) -> Result<Vec<Release>> {
        if dep.package.registry.is_none() {
            return Ok(Vec::new());
        }
        let raw = self.pypi.releases(&dep.package, &dep.current).await?;
        Ok(build_releases(dep.current.as_str(), raw))
    }

    fn classify_for_project(&self, dep: &Dependency, _project: &Project, releases: &mut [Release]) {
        if let Some(requirement) = dep.declared_bound.as_deref() {
            for release in releases {
                release.beyond_declared_bound =
                    !declaration::admits(requirement, release.version.as_str());
            }
        }
    }

    async fn locked_release(&self, dep: &Dependency, _fetch: &FetchContext<'_>) -> Result<Release> {
        let time = if dep.package.registry.is_none() {
            None
        } else {
            self.pypi
                .published_at(&dep.package, &dep.current, &[])
                .await?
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
            published_at: time,
            yanked: false,
            quality: dep.current_quality,
        })
    }
}

#[async_trait]
impl<L: PyLayout> ToolWrite for PyTool<L> {
    fn mutation_tool(&self) -> ToolId {
        L::ID
    }

    fn lock_reporting(&self) -> cooldown_core::LockReporting {
        // A requirements file is the manifest itself: its pins are the planned edits, and no
        // resolved lock carries collateral moves.
        if L::MANIFEST == L::LOCKFILE {
            cooldown_core::LockReporting::NoLock
        } else {
            cooldown_core::LockReporting::Unpaired { lock: L::LOCKFILE }
        }
    }

    fn widens_declared_bounds(&self) -> bool {
        // `RewriteMode::Always` moves the declared constraint to each target before the relock.
        L::ID == Poetry::ID
    }

    fn resolve_inputs(&self) -> ResolveInputs {
        // `pip-compile`/`uv pip compile` EXECUTES a project's `setup.py` (and reads any version/readme
        // file it imports) to discover its dependencies, so the throwaway probe copy must carry `.py`
        // source. A purely `requirements.txt`/declarative project ignores the extra files.
        ResolveInputs {
            source_extensions: &["py"],
            ..ResolveInputs::DEFAULT
        }
    }

    async fn external_resolve_roots(&self, project: &Project) -> Result<Vec<Utf8PathBuf>> {
        if L::ID != Pip::ID {
            return Ok(Vec::new());
        }
        // The selective copy keeps `requirements.txt` by its name, and an included file can have
        // any name and lie outside the project too.
        // One that is missing here is missing for pip as well.
        let start = project.root.join(L::LOCKFILE);
        let included = requirements::tree([start.clone()])
            .into_iter()
            .filter(|file| file.path != start && file.content.is_ok())
            .map(|file| file.path);
        // uv's settings above the project decide where the pins come from.
        Ok(included
            .chain(cooldown_uv::ambient::routing_files_above(&project.root))
            .filter_map(|path| path.canonicalize_utf8().ok())
            .collect())
    }

    async fn mutation_journal(
        &self,
        project: &Project,
        _plan: &Plan,
    ) -> Result<ProjectMutationJournal> {
        let paths = L::written_files(project)?;
        ProjectMutationJournal::capture(&project.root, &paths)
    }

    async fn apply(&self, mutation: &PreparedMutation) -> Result<ApplyReport> {
        let (project, plan, journal) = mutation.parts_for(self)?;
        self.apply_from(project, plan, &mut journal.state_for(journal)?)
            .await
    }

    async fn apply_with_observer(
        &self,
        mutation: &PreparedMutation,
        _observer: &dyn ApplyObserver,
    ) -> Result<ApplyAttempt> {
        let (project, plan, journal) = mutation.parts_for(self)?;
        // The apply starts from the prepared state and hands back that state, advanced only by its
        // own manifest edits and the locks `poetry lock` wrote, never a capture of the disk.
        // A change someone else makes to any other file, or one a failed command leaves, is
        // never taken for cooldown's own, and a rollback refuses to overwrite it.
        // An edit to a file a command writes, made while that command runs, cannot be told apart
        // from the command's write.
        let mut state = journal.state_for(journal)?;
        let report = self.apply_from(project, plan, &mut state).await;
        mutation.finished_attempt(report, &state)
    }

    async fn build(&self, project: &Project) -> Result<VerifyReport> {
        self.driver
            .verify(&project.root, &L::build_args(), "install succeeded")
            .await
    }
}

impl<L: PyLayout> PyTool<L> {
    /// Lands `plan` in `project` from `state`, the prepared journal's state, which it leaves
    /// holding what the apply wrote on every exit.
    async fn apply_from(
        &self,
        project: &Project,
        plan: &Plan,
        state: &mut ProjectMutationState,
    ) -> Result<ApplyReport> {
        if L::ID == Pip::ID {
            return land_pins(project, plan, state);
        }
        self.land_poetry(project, plan, state).await
    }

    /// Lands `plan` in a Poetry project, moving each package to its planned version and keeping
    /// everything else its declarations say.
    ///
    /// Poetry resolves a range to a version of its own choice but keeps a locked one the range
    /// admits.
    /// So the declarations first name the planned versions alone, and once the lock holds those,
    /// each gets its author's constraint back and Poetry locks again.
    async fn land_poetry(
        &self,
        project: &Project,
        plan: &Plan,
        state: &mut ProjectMutationState,
    ) -> Result<ApplyReport> {
        let mut report = ApplyReport::default();
        let manifest = expected_text(project, state, Poetry::MANIFEST)?.to_string();
        let declarations = declaration::declarations(&manifest)?;
        let locked = locked_versions(expected_text(project, state, Poetry::LOCKFILE)?)?;

        let mut landing: Vec<&Change> = Vec::new();
        for change in &plan.changes {
            let name = lock::normalize(&change.package.name);
            let held = if !declarations.iter().any(|declared| declared.name == name) {
                "pyproject.toml declares no version of it, so there is no declaration to move"
            } else if locked.get(&name).is_some_and(|versions| versions.len() > 1) {
                "poetry.lock holds it several times for different environments, and its \
                 declarations do not say which one to move"
            } else {
                landing.push(change);
                continue;
            };
            report.skipped.push(Skipped {
                detail: Some(held.to_string()),
                ..not_eligible(change)
            });
        }
        if landing.is_empty() {
            return Ok(report);
        }
        self.require_keeping_lock(project).await?;

        let targets: HashMap<String, &str> = landing
            .iter()
            .map(|change| (lock::normalize(&change.package.name), change.to.as_str()))
            .collect();
        let pinned = declaration::rewrite(&manifest, &declarations, |declared| {
            let target = targets.get(&declared.name)?;
            Some(format!("=={target}"))
        });
        self.poetry_lock(project, state, &pinned).await?;
        let restored = declaration::rewrite(&manifest, &declarations, |declared| {
            let target = targets.get(&declared.name)?;
            declaration::raised(&declared.constraint, target, plan.rewrite)
        });
        let landed = locked_versions(&self.poetry_lock(project, state, &restored).await?)?;

        for change in landing {
            let name = lock::normalize(&change.package.name);
            if is_locked_at(&landed, &name, change.to.as_str()) {
                report.applied.push(change.clone());
            } else {
                report.skipped.push(Skipped {
                    reason: SkipReason::ResolverConflict,
                    ..not_eligible(change)
                });
            }
        }
        Ok(report)
    }

    /// Writes `manifest`, has Poetry lock it, and returns the lock Poetry wrote.
    async fn poetry_lock(
        &self,
        project: &Project,
        state: &mut ProjectMutationState,
        manifest: &str,
    ) -> Result<String> {
        state.write_owned(Utf8Path::new(Poetry::MANIFEST), manifest.as_bytes())?;
        let args = ["lock".to_string(), "--no-interaction".to_string()];
        state
            .run_native(
                &[Utf8Path::new(Poetry::LOCKFILE)],
                self.driver.run(&project.root, &args),
                Result::is_ok,
            )
            .await??;
        Ok(expected_text(project, state, Poetry::LOCKFILE)?.to_string())
    }

    /// Refuses a Poetry whose `poetry lock` moves every package it can, as it did before 2.0.
    async fn require_keeping_lock(&self, project: &Project) -> Result<()> {
        let printed = self
            .driver
            .stdout(&project.root, &["--version".to_string()])
            .await?;
        if crate::poetry_check::is_stable_since(&printed, FIRST_KEEPING_POETRY) {
            return Ok(());
        }
        Err(CoreError::System(format!(
            "moving a Poetry package needs a stable Poetry >= {FIRST_KEEPING_POETRY}, whose \
             `poetry lock` keeps the versions it does not have to move, and Poetry printed `{}`",
            printed.trim()
        )))
    }
}

/// The first Poetry whose `poetry lock` keeps the locked versions the declarations still admit.
const FIRST_KEEPING_POETRY: &str = "2.0";

/// The version of every entry of a `poetry.lock`, by normalized distribution name.
///
/// # Errors
///
/// Returns [`CoreError::LockUnreadable`] for a lock [`lock::parse_poetry_lock`] refuses.
fn locked_versions(content: &str) -> Result<HashMap<String, Vec<String>>> {
    let mut versions: HashMap<String, Vec<String>> = HashMap::new();
    for pin in lock::parse_poetry_lock(content)? {
        versions
            .entry(lock::normalize(&pin.name))
            .or_default()
            .push(pin.version);
    }
    Ok(versions)
}

/// Whether `locked` holds the package `name` at `target`.
fn is_locked_at(locked: &HashMap<String, Vec<String>>, name: &str, target: &str) -> bool {
    locked.get(name).is_some_and(|versions| {
        versions
            .iter()
            .any(|version| version::compare(version, target).is_eq())
    })
}

/// The text `state` expects at `path` in `project`.
///
/// # Errors
///
/// Returns [`CoreError::Filesystem`] when the file is absent, and [`CoreError::Parse`] when it is
/// not UTF-8.
fn expected_text<'a>(
    project: &Project,
    state: &'a ProjectMutationState,
    path: &str,
) -> Result<&'a str> {
    let path = Utf8Path::new(path);
    let Some(content) = state.file(path).and_then(ProjectMutationFile::contents) else {
        return Err(CoreError::Filesystem(format!(
            "{} does not exist",
            project.root.join(path)
        )));
    };
    std::str::from_utf8(content).map_err(|err| CoreError::Parse(format!("{path}: {err}")))
}

/// Moves the pins `plan` names in `project`'s requirements files through `state`, as cooldown's own
/// checked writes over the bytes `state` expects there.
///
/// A pin that no file of the project holds, or that is pinned by hash too, is not eligible.
fn land_pins(
    project: &Project,
    plan: &Plan,
    state: &mut ProjectMutationState,
) -> Result<ApplyReport> {
    let mut files = Vec::new();
    for path in state.files().iter().map(ProjectMutationFile::path) {
        let content = expected_text(project, state, path.as_str())?.to_string();
        files.push((path.to_owned(), content));
    }
    let any = |test: &dyn Fn(&str) -> bool| files.iter().any(|(_, content)| test(content));
    let (landing, held): (Vec<&Change>, Vec<&Change>) = plan.changes.iter().partition(|change| {
        any(&|content| lock::holds_pin(content, change))
            && !any(&lock::requires_hashes)
            && !any(&|content| lock::pins_by_hash(content, &change.package.name))
    });
    for (path, content) in &files {
        if let Some(moved) = lock::rewrite_requirement_pins(content, &landing) {
            state.write_owned(path, moved.as_bytes())?;
        }
    }
    Ok(ApplyReport {
        applied: landing.into_iter().cloned().collect(),
        skipped: held.into_iter().map(not_eligible).collect(),
        ..ApplyReport::default()
    })
}

fn not_eligible(change: &Change) -> Skipped {
    Skipped {
        change: change.clone(),
        reason: SkipReason::NotEligible,
        offending: Some(change.package.clone()),
        detail: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre;
    #[cfg(unix)]
    use indoc::formatdoc;
    use indoc::indoc;

    /// A finished apply with the mutation it applied.
    struct Finished {
        mutation: PreparedMutation,
        report: Result<ApplyReport>,
        postimage: ProjectMutationState,
    }

    /// The finished attempt of moving `httpx` from 0.27.0 to 0.28.1 with `tool` in `root`, after
    /// `meddle` ran on the prepared project.
    async fn apply_httpx<L: PyLayout>(
        tool: &PyTool<L>,
        root: &Utf8Path,
        meddle: impl FnOnce() -> std::io::Result<()>,
    ) -> eyre::Result<Finished> {
        /// An observer that ignores every notification.
        struct Silent;
        impl cooldown_core::ApplyObserver for Silent {}

        let project = Project::detected(root.to_owned(), L::ID, root.join(L::MANIFEST));
        let plan = Plan {
            changes: vec![Change {
                package: PackageId::new(L::ID, "httpx", Some(PYPI.to_string())),
                from: Version::new("0.27.0"),
                to: Version::new("0.28.1"),
                kind: UpdateKind::Minor,
                downgrade: false,
                direct: true,
                members: Vec::new(),
            }],
            ..Plan::default()
        };
        let mutation = PreparedMutation::prepare(tool, &project, &plan).await?;
        meddle()?;
        let attempt = tool.apply_with_observer(&mutation, &Silent).await?;
        let cooldown_core::ApplyAttemptOutcome::Finished { report, postimage } =
            attempt.into_outcome_for(&mutation)?
        else {
            eyre::bail!("expected a finished attempt");
        };
        Ok(Finished {
            mutation,
            report,
            postimage: *postimage,
        })
    }

    /// The bytes `state` expects at `path`.
    fn expected(state: &ProjectMutationState, path: &str) -> Option<Vec<u8>> {
        state
            .file(Utf8Path::new(path))
            .and_then(ProjectMutationFile::contents)
            .map(<[u8]>::to_vec)
    }

    /// pip's pin rewrite is cooldown's own write, so a rollback against the state the apply hands
    /// back puts the old pin back.
    #[tokio::test]
    async fn a_pip_pin_rewrite_is_owned_by_the_apply() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 path"))?;
        std::fs::write(root.join("requirements.txt"), "httpx==0.27.0\n")?;
        let cache = tempfile::tempdir()?;
        let tool = PyTool::<Pip>::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);

        let Finished {
            mutation,
            report,
            postimage,
        } = apply_httpx(&tool, root, || Ok(())).await?;

        assert_eq!(report?.applied.len(), 1);
        assert_eq!(
            expected(&postimage, "requirements.txt"),
            Some(b"httpx==0.28.1\n".to_vec())
        );
        mutation.journal().restore_if_unchanged(&postimage)?;
        assert_eq!(
            std::fs::read_to_string(root.join("requirements.txt"))?,
            "httpx==0.27.0\n"
        );
        Ok(())
    }

    /// Each pin moves in the file that holds it and by the version it starts from, so the target of
    /// one move is not taken for the start of the next.
    #[tokio::test]
    async fn each_pin_moves_in_the_file_that_holds_it() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 path"))?;
        std::fs::create_dir(root.join("requirements"))?;
        std::fs::write(
            root.join("requirements.txt"),
            indoc! {"
                -r requirements/base.txt
                -c limits.txt
                httpx==0.27.0 ; python_version < '3.9'
            "},
        )?;
        std::fs::write(
            root.join("requirements/base.txt"),
            indoc! {"
                httpx==0.28.1 ; python_version >= '3.9'
                idna==3.4
            "},
        )?;
        std::fs::write(root.join("limits.txt"), "idna==3.4\n")?;
        let cache = tempfile::tempdir()?;
        let tool = PyTool::<Pip>::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        let project = Project::detected(root.to_owned(), Pip::ID, root.join("requirements.txt"));
        let mut read: Vec<(String, String)> = Pip::read(&project)?
            .into_iter()
            .map(|dep| (dep.name, dep.version))
            .collect();
        read.sort();
        let pinned = [("httpx", "0.27.0"), ("httpx", "0.28.1"), ("idna", "3.4")];
        assert_eq!(
            read,
            pinned.map(|(name, version)| (name.into(), version.into()))
        );

        let change = |name: &str, from: &str, to: &str| Change {
            package: PackageId::new(Pip::ID, name, Some(PYPI.to_string())),
            from: Version::new(from),
            to: Version::new(to),
            kind: UpdateKind::Minor,
            downgrade: false,
            direct: true,
            members: Vec::new(),
        };
        let plan = Plan {
            changes: vec![
                change("httpx", "0.27.0", "0.28.1"),
                change("httpx", "0.28.1", "0.29.0"),
                change("idna", "3.4", "3.7"),
                change("idna", "3.5", "3.7"),
            ],
            ..Plan::default()
        };
        let mutation = PreparedMutation::prepare(&tool, &project, &plan).await?;
        let report = tool.apply(&mutation).await?;

        assert_eq!(report.applied, plan.changes[..3]);
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(
            std::fs::read_to_string(root.join("requirements.txt"))?,
            indoc! {"
                -r requirements/base.txt
                -c limits.txt
                httpx==0.28.1 ; python_version < '3.9'
            "}
        );
        assert_eq!(
            std::fs::read_to_string(root.join("requirements/base.txt"))?,
            indoc! {"
                httpx==0.29.0 ; python_version >= '3.9'
                idna==3.7
            "}
        );
        assert_eq!(
            std::fs::read_to_string(root.join("limits.txt"))?,
            "idna==3.4\n"
        );
        Ok(())
    }

    /// An option of one requirements file holds for the whole installation, so a pin without a hash
    /// stays where another file demands them.
    #[tokio::test]
    async fn a_file_that_demands_hashes_holds_the_pins_of_the_others() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 path"))?;
        std::fs::write(
            root.join("requirements.txt"),
            indoc! {"
                --require-hashes
                -r base.txt
            "},
        )?;
        std::fs::write(root.join("base.txt"), "httpx==0.27.0\n")?;
        let cache = tempfile::tempdir()?;
        let tool = PyTool::<Pip>::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);

        let Finished { report, .. } = apply_httpx(&tool, root, || Ok(())).await?;

        assert_eq!(report?.skipped.len(), 1);
        assert_eq!(
            std::fs::read_to_string(root.join("base.txt"))?,
            "httpx==0.27.0\n"
        );
        Ok(())
    }

    /// cooldown never writes through a symbolic link, wherever it leads.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_requirements_file_is_refused() -> eyre::Result<()> {
        for link in ["requirements.txt", "base.txt"] {
            let dir = tempfile::tempdir()?;
            let root =
                Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 path"))?;
            std::fs::write(root.join("requirements.txt"), "-r base.txt\n")?;
            std::fs::write(root.join("base.txt"), "httpx==0.27.0\n")?;
            std::fs::rename(root.join(link), root.join("real"))?;
            std::os::unix::fs::symlink("real", root.join(link))?;
            let cache = tempfile::tempdir()?;
            let tool = PyTool::<Pip>::from_http(SharedHttp::new(
                cache.path(),
                cooldown_registry::HttpOptions::default(),
            )?);

            let refused = apply_httpx(&tool, root, || Ok(())).await.err();

            let refused = refused.ok_or_else(|| eyre::eyre!("{link} was written through"))?;
            assert!(refused.to_string().contains(link), "{refused}");
        }
        Ok(())
    }

    /// A `..` behind a link leads elsewhere than its spelling, so neither the file pip reads nor
    /// the one of that spelling is written.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_file_included_through_a_link_and_back_is_refused() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let base = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 path"))?;
        let root = base.join("app");
        std::fs::create_dir_all(&root)?;
        std::fs::create_dir_all(base.join("shared/sub"))?;
        std::os::unix::fs::symlink("../shared/sub", root.join("linked"))?;
        std::fs::write(root.join("requirements.txt"), "-r linked/../base.txt\n")?;
        for file in [root.join("base.txt"), base.join("shared/base.txt")] {
            std::fs::write(file, "httpx==0.27.0\n")?;
        }
        let cache = tempfile::tempdir()?;
        let tool = PyTool::<Pip>::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);

        let refused = apply_httpx(&tool, &root, || Ok(())).await.err();

        let refused = refused.ok_or_else(|| eyre::eyre!("another file was written"))?;
        assert!(
            refused.to_string().contains("linked/../base.txt"),
            "{refused}"
        );
        for file in [root.join("base.txt"), base.join("shared/base.txt")] {
            assert_eq!(std::fs::read_to_string(file)?, "httpx==0.27.0\n");
        }
        Ok(())
    }

    /// pip refuses to install without an included file, so the pins it would hold are not
    /// silently left out.
    #[test]
    fn a_missing_included_file_is_an_error() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 path"))?;
        std::fs::write(root.join("requirements.txt"), "-r absent.txt\n")?;
        let project = Project::detected(root.to_owned(), Pip::ID, root.join("requirements.txt"));
        assert!(matches!(
            Pip::read(&project),
            Err(CoreError::Filesystem(message)) if message.contains("absent.txt")
        ));
        Ok(())
    }

    /// A `requirements.txt` already gone when the apply was prepared is an error, not a pin the
    /// apply skips as ineligible.
    #[tokio::test]
    async fn a_missing_requirements_file_is_an_error() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 path"))?;
        let cache = tempfile::tempdir()?;
        let tool = PyTool::<Pip>::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);

        let error = apply_httpx(&tool, root, || Ok(()))
            .await
            .err()
            .ok_or_else(|| eyre::eyre!("a missing file should fail"))?;

        std::assert_matches!(error.downcast_ref(), Some(CoreError::Filesystem(_)));
        Ok(())
    }

    /// A `requirements.txt` someone edits after the apply was prepared is never rewritten: the
    /// apply stops with a conflict, and a rollback against the state it hands back keeps the edit.
    #[tokio::test]
    async fn a_pip_pin_rewrite_never_lands_over_an_edit() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 path"))?;
        let requirements = root.join("requirements.txt");
        std::fs::write(&requirements, "httpx==0.27.0\n")?;
        let edited = indoc! {"
            httpx==0.27.0
            idna==3.7
        "};
        let cache = tempfile::tempdir()?;
        let tool = PyTool::<Pip>::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);

        let Finished {
            mutation,
            report,
            postimage,
        } = apply_httpx(&tool, root, || std::fs::write(&requirements, edited)).await?;

        std::assert_matches!(report, Err(CoreError::LockConflict(_)));
        std::assert_matches!(
            mutation.journal().restore_if_unchanged(&postimage),
            Err(CoreError::LockConflict(_))
        );
        assert_eq!(std::fs::read_to_string(&requirements)?, edited);
        Ok(())
    }

    /// A `poetry.lock` holding `httpx` at each of `versions`.
    #[cfg(unix)]
    fn httpx_lock(versions: &[&str]) -> String {
        versions
            .iter()
            .map(|version| {
                formatdoc! {r#"
                    [[package]]
                    name = "httpx"
                    version = "{version}"
                "#}
            })
            .collect()
    }

    /// A manifest declaring `httpx` as `constraint` with an extra and a comment beside it.
    #[cfg(unix)]
    fn httpx_manifest(constraint: &str) -> String {
        formatdoc! {r#"
            [tool.poetry.group.api.dependencies]
            httpx = {{ version = "{constraint}", extras = ["http2"] }}  # the client
        "#}
    }

    /// A Poetry tool whose `poetry lock` moves `httpx` to 0.28.1 for the exact pin of it, back to
    /// 0.27.0 for `^0.27`, and keeps the lock otherwise.
    /// It exits with the status the file `status` names, 0 when absent.
    #[cfg(unix)]
    fn scripted_poetry(root: &Utf8Path) -> eyre::Result<PyTool<Poetry>> {
        use std::os::unix::fs::PermissionsExt as _;

        std::fs::write(root.join("poetry.lock"), httpx_lock(&["0.27.0"]))?;
        std::fs::write(root.join("old.lock"), httpx_lock(&["0.27.0"]))?;
        std::fs::write(root.join("new.lock"), httpx_lock(&["0.28.1"]))?;
        let script = root.join("poetry-fake");
        std::fs::write(
            &script,
            indoc! {r#"
                #!/bin/sh
                [ "$1" = --version ] && echo "Poetry (version 2.5.1)" && exit 0
                [ "$1" = lock ] || exit 1
                grep -q '"==0.28.1"' pyproject.toml && cp new.lock poetry.lock
                grep -q '"^0.27"' pyproject.toml && cp old.lock poetry.lock
                exit "$(cat status 2>/dev/null || echo 0)"
            "#},
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let cache = tempfile::tempdir()?;
        let http = SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default())?;
        Ok(PyTool {
            driver: Driver::from_program(script.as_str()),
            ..PyTool::from_http(http)
        })
    }

    /// A move leaves a range that admits its target as the author wrote it, and otherwise moves
    /// the version in it, with everything else of the declaration kept.
    /// Both files are the apply's own writes, so a rollback puts the preimage back.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_poetry_move_keeps_the_declaration() -> eyre::Result<()> {
        for (declared, landed) in [(">=0.27", ">=0.27"), ("^0.27", "^0.28.1")] {
            let dir = tempfile::tempdir()?;
            let root =
                Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 path"))?;
            let tool = scripted_poetry(root)?;
            std::fs::write(root.join("pyproject.toml"), httpx_manifest(declared))?;

            let Finished {
                mutation,
                report,
                postimage,
            } = apply_httpx(&tool, root, || Ok(())).await?;

            assert_eq!(report?.applied.len(), 1, "{declared}");
            assert_eq!(
                std::fs::read_to_string(root.join("pyproject.toml"))?,
                httpx_manifest(landed)
            );
            assert_eq!(
                std::fs::read_to_string(root.join("poetry.lock"))?,
                httpx_lock(&["0.28.1"])
            );

            mutation.journal().restore_if_unchanged(&postimage)?;
            assert_eq!(
                std::fs::read_to_string(root.join("pyproject.toml"))?,
                httpx_manifest(declared)
            );
            assert_eq!(
                std::fs::read_to_string(root.join("poetry.lock"))?,
                httpx_lock(&["0.27.0"])
            );
        }
        Ok(())
    }

    /// Nothing says which declaration governs which of two locked versions, so neither moves.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_package_poetry_locks_twice_is_held() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 path"))?;
        let tool = scripted_poetry(root)?;
        std::fs::write(root.join("pyproject.toml"), httpx_manifest(">=0.27"))?;
        let lock = httpx_lock(&["0.26.0", "0.27.0"]);
        std::fs::write(root.join("poetry.lock"), &lock)?;

        let Finished { report, .. } = apply_httpx(&tool, root, || Ok(())).await?;

        let report = report?;
        assert!(report.applied.is_empty(), "{report:?}");
        assert_eq!(
            report.skipped.first().map(|skipped| skipped.reason),
            Some(SkipReason::NotEligible)
        );
        assert_eq!(std::fs::read_to_string(root.join("poetry.lock"))?, lock);
        Ok(())
    }

    /// A failed `poetry lock` cannot show who changed the lock while it ran, so a change it leaves
    /// is a conflict rather than the apply's own, and a rollback keeps it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_change_a_failed_poetry_lock_leaves_is_never_adopted() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 path"))?;
        let tool = scripted_poetry(root)?;
        std::fs::write(root.join("pyproject.toml"), httpx_manifest("^0.27"))?;
        std::fs::write(root.join("status"), "1")?;

        let Finished {
            mutation,
            report,
            postimage,
        } = apply_httpx(&tool, root, || Ok(())).await?;

        // The conflict keeps Poetry's own failure.
        std::assert_matches!(
            report,
            Err(CoreError::LockConflict(detail)) if detail.contains("the package manager failed")
        );
        assert_eq!(
            expected(&postimage, "poetry.lock"),
            Some(httpx_lock(&["0.27.0"]).into_bytes())
        );
        std::assert_matches!(
            mutation.journal().restore_if_unchanged(&postimage),
            Err(CoreError::LockConflict(_))
        );
        assert_eq!(
            std::fs::read_to_string(root.join("poetry.lock"))?,
            httpx_lock(&["0.28.1"])
        );
        Ok(())
    }

    #[test]
    fn advisory_ecosystem_matches_osv() {
        let cache = tempfile::tempdir().expect("cache");
        let http =
            SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default()).expect("http");
        assert_eq!(
            PyTool::<Pip>::from_http(http.clone())
                .capabilities()
                .advisory_ecosystem,
            Some("PyPI")
        );
        assert_eq!(
            PyTool::<Poetry>::from_http(http)
                .capabilities()
                .advisory_ecosystem,
            Some("PyPI")
        );
    }

    /// A lockfile spelling like `Django` or `jupyter_server` must query (and match) OSV's PEP
    /// 503-normalized `PyPI` names, or every advisory for the package is silently lost — and a
    /// requirements file that routes through a custom index proves no pin's origin, so none
    /// carries an identity at all.
    #[cfg(unix)]
    #[tokio::test]
    async fn advisory_identity_normalizes_per_pep503_and_needs_a_provable_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        let project = Project {
            root: root.clone(),
            kind: Pip::ID,
            manifest: root.join("requirements.txt"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let cache = tempfile::tempdir().expect("cache");
        let mut tool = PyTool::<Pip>::from_http(
            SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default()).expect("http"),
        );
        // A pip without configuration, whatever this machine's own one has.
        tool.driver = Driver::from_program(pip_config_script(&root, "exit 0").as_str());

        std::fs::write(
            root.join("requirements.txt"),
            indoc! {"
                Django==5.0.0
                jupyter_server==2.0.0
                ruamel.yaml.clib==0.2.0
            "},
        )
        .expect("write");
        let deps = tool
            .dependencies(&project, DepScope::Graph)
            .await
            .expect("deps");
        let identities: Vec<Option<&str>> = deps
            .iter()
            .map(|dep| dep.advisory_identity.as_deref())
            .collect();
        assert_eq!(
            identities,
            [
                Some("django"),
                Some("jupyter-server"),
                Some("ruamel-yaml-clib")
            ]
        );

        std::fs::write(
            root.join("requirements.txt"),
            indoc! {"
                --extra-index-url https://pypi.corp.example/simple
                Django==5.0.0
            "},
        )
        .expect("write");
        let deps = tool
            .dependencies(&project, DepScope::Graph)
            .await
            .expect("deps");
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].advisory_identity, None);

        // Index options are install-wide, so a directive in an `-r` include reroutes the pins
        // of the including file just as surely as one written inline.
        std::fs::write(
            root.join("requirements.txt"),
            indoc! {"
                Django==5.0.0
                -r extra.txt
            "},
        )
        .expect("write");
        std::fs::write(
            root.join("extra.txt"),
            indoc! {"
                --index-url https://pypi.corp.example/simple
                ms==1.0.0
            "},
        )
        .expect("write");
        let deps = tool
            .dependencies(&project, DepScope::Graph)
            .await
            .expect("deps");
        assert!(
            deps.iter().all(|dep| dep.advisory_identity.is_none()),
            "an included directive withholds every identity"
        );
    }

    #[cfg(unix)]
    fn pip_config_script(root: &Utf8Path, body: &str) -> Utf8PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let script = root.join("fake-pip.sh");
        std::fs::write(
            &script,
            indoc::formatdoc! {"
            #!/bin/sh
            {body}
        "},
        )
        .expect("write script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod script");
        script
    }

    /// The one pin of a project whose `requirements.txt` names no index, read with a pip that runs
    /// `script`, or with none.
    #[cfg(unix)]
    async fn only_pin(script: Option<&str>) -> eyre::Result<Dependency> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 path"))?;
        std::fs::write(root.join("requirements.txt"), "django==5.0.0\n")?;
        let cache = tempfile::tempdir()?;
        let mut tool = PyTool::<Pip>::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        let program = match script {
            Some(script) => pip_config_script(root, script),
            None => root.join("absent-pip"),
        };
        tool.driver = Driver::from_program(program.as_str());
        let project = Project::detected(root.to_owned(), Pip::ID, root.join("requirements.txt"));
        let mut deps = tool.dependencies(&project, DepScope::Graph).await?;
        deps.pop()
            .ok_or_else(|| eyre::eyre!("the pin was not read"))
    }

    /// Only the selected pip executable knows its *effective* configuration, which includes the
    /// interpreter-prefix site file no static walk can locate.
    /// A pin counts as PyPI's when that configuration is visibly clean, or when there is no pip to
    /// have one.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_pin_comes_from_pypi_only_under_a_clean_effective_pip_config() -> eyre::Result<()> {
        let pin = only_pin(Some(r#"echo "global.timeout='60'""#)).await?;
        assert_eq!(pin.package.registry.as_deref(), Some(PYPI));
        assert_eq!(pin.advisory_identity.as_deref(), Some("django"));

        // Another index, a query that fails, and a configured pip that is not there, whose routing
        // must not pass as none
        for unproven in [
            Some(r#"echo "global.index-url='https://pypi.corp.example/simple'""#),
            Some("exit 1"),
            None,
        ] {
            let pin = only_pin(unproven).await?;
            assert_eq!(pin.package.registry, None, "{unproven:?}");
            assert_eq!(pin.advisory_identity, None);
        }
        Ok(())
    }

    /// Only the default pip counts as not installed.
    #[test]
    fn a_configured_pip_that_is_missing_is_not_absent() {
        let missing = "cooldown-test-no-such-pip";
        assert!(is_absent(missing, missing));
        assert!(!is_absent("/nowhere/pip", missing));
        assert!(!is_absent("sh", "sh") || cfg!(windows));
    }

    /// A preview runs on a copy, which needs every file `requirements.txt` includes, whatever it is
    /// called and wherever it lies, and uv's index settings above the project.
    #[tokio::test]
    async fn a_preview_stages_every_included_file() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let base = Utf8Path::from_path(dir.path())
            .ok_or_else(|| eyre::eyre!("non-UTF-8 path"))?
            .canonicalize_utf8()?;
        let root = base.join("app");
        std::fs::create_dir_all(root.join("requirements"))?;
        std::fs::write(
            root.join("requirements.txt"),
            indoc! {"
                -r requirements/base.pip
                -r absent.txt
                -c ../limits.txt
            "},
        )?;
        std::fs::write(root.join("requirements/base.pip"), "idna==3.4\n")?;
        std::fs::write(base.join("limits.txt"), "idna==3.4\n")?;
        std::fs::write(
            base.join("uv.toml"),
            "index-url = 'https://pypi.corp.example/simple'\n",
        )?;
        let cache = tempfile::tempdir()?;
        let tool = PyTool::<Pip>::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        let project = Project::detected(root.clone(), Pip::ID, root.join("requirements.txt"));

        let mut staged = tool.external_resolve_roots(&project).await?;
        staged.sort();
        assert_eq!(
            staged,
            [
                root.join("requirements/base.pip"),
                base.join("limits.txt"),
                base.join("uv.toml"),
            ]
        );
        Ok(())
    }

    /// PyPI's release of the same name says nothing about a package of another index: such a
    /// package has no releases to move to and no known age, and PyPI is not asked for it.
    #[tokio::test]
    async fn a_package_of_another_index_is_not_judged_by_pypi() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 path"))?;
        std::fs::write(
            root.join("poetry.lock"),
            indoc! {r#"
                [[package]]
                name = "acme-utils"
                version = "2.0.0"

                [package.source]
                type = "legacy"
                url = "https://pypi.corp.example/simple"
                reference = "corp"

                [[package]]
                name = "idna"
                version = "3.7"
            "#},
        )?;
        std::fs::write(
            root.join("pyproject.toml"),
            indoc! {r#"
                [tool.poetry.dependencies]
                acme-utils = { version = "^2", source = "corp" }

                [[tool.poetry.source]]
                name = "corp"
                url = "https://pypi.corp.example/simple"
                priority = "explicit"
            "#},
        )?;
        let project = Project::detected(root.to_owned(), Poetry::ID, root.join("pyproject.toml"));
        let cache = tempfile::tempdir()?;
        // Offline with an empty cache, so asking PyPI fails.
        let tool = PyTool::<Poetry>::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions {
                offline: true,
                ..cooldown_registry::HttpOptions::default()
            },
        )?);

        let deps = tool.dependencies(&project, DepScope::Graph).await?;
        let [corporate, public] = deps.as_slice() else {
            eyre::bail!("expected two packages, got {deps:?}");
        };
        let fetch = FetchContext {
            project: &project,
            artifacts: cooldown_core::ArtifactScope::Environment,
            batch: None,
        };

        assert!(
            tool.releases(corporate, &fetch, CandidateScope::CurrentMajorOnly)
                .await?
                .is_empty()
        );
        let locked = tool.locked_release(corporate, &fetch).await?;
        assert_eq!(locked.published_at, None);

        // The package PyPI served is still looked up there
        assert_eq!(public.package.registry.as_deref(), Some(PYPI));
        assert!(tool.locked_release(public, &fetch).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn pip_apply_rewrites_requirements_without_invoking_pip_install() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        std::fs::write(
            root.join("requirements.txt"),
            indoc! {"
                requests==2.28.0
                flask==2.2.0
            "},
        )?;
        let project = Project {
            root: root.clone(),
            kind: Pip::ID,
            manifest: root.join("requirements.txt"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let cache = tempfile::tempdir()?;
        let tool = PyTool::<Pip>::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        let change = Change {
            package: PackageId::new(Pip::ID, "requests", Some(PYPI.to_string())),
            from: Version::new("2.28.0"),
            to: Version::new("2.31.0"),
            kind: cooldown_core::UpdateKind::Minor,
            downgrade: false,
            direct: true,
            members: Vec::new(),
        };
        let plan = Plan {
            changes: vec![change],
            rewrite: cooldown_core::RewriteMode::Auto,
            ..Plan::default()
        };

        let mutation = PreparedMutation::prepare(&tool, &project, &plan).await?;
        let report = tool.apply(&mutation).await?;

        assert_eq!(report.applied.len(), 1);
        assert!(report.skipped.is_empty());
        let rewritten = std::fs::read_to_string(root.join("requirements.txt"))?;
        assert!(rewritten.contains("requests==2.31.0"));
        Ok(())
    }

    /// Every package the manifest declares is direct, whether in a Poetry group, the legacy
    /// development table, an extra, or a PEP 735 dependency group, while one only the lock holds
    /// is transitive.
    #[tokio::test]
    async fn poetry_reads_every_declared_package_as_direct() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        std::fs::write(
            root.join("poetry.lock"),
            indoc! {r#"
                package = [
                    { name = "six", version = "1.0.0" },
                    { name = "pytest", version = "1.0.0" },
                    { name = "black", version = "1.0.0" },
                    { name = "rich", version = "1.0.0" },
                    { name = "ruff", version = "1.0.0" },
                    { name = "urllib3", version = "1.0.0" },
                ]
            "#},
        )?;
        std::fs::write(
            root.join("pyproject.toml"),
            indoc! {r#"
                [project]
                name = "demo"
                dependencies = ["six==1.0.0"]

                [project.optional-dependencies]
                pretty = ["rich>=1"]

                [dependency-groups]
                lint = ["ruff", { include-group = "test" }]

                [tool.poetry.group.test.dependencies]
                pytest = "^1"

                [tool.poetry.dev-dependencies]
                black = "^1"
            "#},
        )?;
        let project = Project {
            root: root.clone(),
            kind: Poetry::ID,
            manifest: root.join("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let cache = tempfile::tempdir()?;
        let tool = PyTool::<Poetry>::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);

        let direct = tool.dependencies(&project, DepScope::Direct).await?;
        let mut names: Vec<&str> = direct.iter().map(|dep| dep.package.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["black", "pytest", "rich", "ruff", "six"]);
        Ok(())
    }

    #[tokio::test]
    async fn poetry_splits_direct_from_transitive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        std::fs::write(
            root.join("poetry.lock"),
            indoc! {r#"
                [[package]]
                name = "requests"
                version = "2.28.0"

                [[package]]
                name = "urllib3"
                version = "1.26.0"
            "#},
        )
        .expect("lock");
        std::fs::write(
            root.join("pyproject.toml"),
            indoc! {r#"
                [tool.poetry.dependencies]
                python = "^3.10"
                requests = "^2.28"
            "#},
        )
        .expect("manifest");
        let project = Project {
            root: root.clone(),
            kind: Poetry::ID,
            manifest: root.join("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let cache = tempfile::tempdir().expect("cache");
        let tool = PyTool::<Poetry>::from_http(
            SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default()).expect("http"),
        );

        let direct = tool
            .dependencies(&project, DepScope::Direct)
            .await
            .expect("direct");
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].package.name, "requests");
        assert_eq!(direct[0].package.registry.as_deref(), Some(PYPI));

        let graph = tool
            .dependencies(&project, DepScope::Graph)
            .await
            .expect("graph");
        assert_eq!(graph.len(), 2);
    }
}
