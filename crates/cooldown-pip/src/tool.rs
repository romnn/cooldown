//! The generic PyPI-backed [`Tool`](cooldown_core::Tool) for non-uv
//! Python projects, parameterised by a [`PyLayout`] (pip or Poetry).
//! Both resolve from PyPI and share the PEP 440 version model —
//! reused wholesale from [`cooldown_uv`] — and differ only in
//! which files they read and how their CLI re-pins a dependency.

use crate::{lock, requirements};
use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_adapter_util::{
    Driver, RegistryVersionClassifier, build_registry_releases, skipped_on_apply_error,
    verify_current_unknown,
};
use cooldown_core::{
    ApplyAttempt, ApplyObserver, ApplyReport, CandidateScope, Capabilities, Change, CoreError,
    DepScope, Dependency, FetchContext, LockVerifyReport, NativePolicyLayer, PackageId,
    PackageRegistry, Plan, PreparedMutation, Project, ProjectMarker, ProjectMutationFile,
    ProjectMutationJournal, ProjectMutationState, RawRelease, Release, ReleaseFetcher,
    ReleaseOrder, ReleaseQuality, ResolveInputs, Result, SkipReason, Skipped, ToolId, ToolRead,
    ToolWrite, UpdateKind, VerifyReport, Version,
};
use cooldown_registry::SharedHttp;
use cooldown_uv::PyPi;
use cooldown_uv::pypi::PYPI;
use cooldown_uv::version;
use std::marker::PhantomData;

/// The per-tool knobs the generic adapter needs: identity, the files it reads, the driver binary,
/// how to split resolved deps into direct/transitive, and how to re-pin one.
pub trait PyLayout: Send + Sync + 'static {
    /// The tool's canonical [`ToolId`] (`pip` or `poetry`).
    const ID: ToolId;
    /// The file detected as the project marker and read for resolved versions.
    const LOCKFILE: &'static str;
    /// The manifest read for the direct-dependency set (the same file as the lock, for pip).
    const MANIFEST: &'static str;
    /// The driver binary, shelled out to for apply/build.
    const BIN: &'static str;
    /// Whether the apply installs into the active virtualenv as it pins (`poetry add` does;
    /// pip's apply only rewrites `requirements.txt`).
    const INSTALLS: bool;

    /// Parses the lock + manifest into the resolved [`ResolvedDep`] set.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::LockUnreadable`] for a lock the layout cannot read.
    fn parse(lock: &str, manifest: &str) -> Result<Vec<ResolvedDep>>;

    /// The driver args that re-pin `name` to `version`.
    fn upgrade_args(name: &str, version: &str) -> Vec<String>;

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
    const INSTALLS: bool = false;

    fn parse(lock: &str, _manifest: &str) -> Result<Vec<ResolvedDep>> {
        Ok(lock::parse_requirements(lock)
            .into_iter()
            .map(|pin| ResolvedDep {
                name: pin.name,
                version: pin.version,
                direct: true,
                pypi: pin.pypi,
            })
            .collect())
    }

    fn upgrade_args(name: &str, version: &str) -> Vec<String> {
        vec!["install".into(), format!("{name}=={version}")]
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
    const INSTALLS: bool = true;

    fn parse(lock: &str, manifest: &str) -> Result<Vec<ResolvedDep>> {
        let direct = lock::parse_poetry_direct(manifest);
        Ok(lock::parse_poetry_lock(lock)?
            .into_iter()
            .map(|pin| {
                let is_direct = lock::is_direct(&direct, &pin.name);
                ResolvedDep {
                    name: pin.name,
                    version: pin.version,
                    direct: is_direct,
                    pypi: pin.pypi,
                }
            })
            .collect())
    }

    fn upgrade_args(name: &str, version: &str) -> Vec<String> {
        vec!["add".into(), format!("{name}@{version}")]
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
            &[
                "pip.conf",
                "pip.ini",
                "poetry.toml",
                "setup.cfg",
                "setup.py",
            ],
        );
        cooldown_adapter_util::evidence::ancestors(&mut evidence, &project.root, &[]);
        if L::ID == Pip::ID {
            evidence.inputs.extend(
                crate::ambient::evidence_paths(&project.root.join(L::LOCKFILE))
                    .into_iter()
                    .map(|path| cooldown_core::trace::EvidenceInput {
                        path,
                        role: cooldown_core::trace::InputRole::ResolverInput,
                    }),
            );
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

    fn classify_update_kind(&self, from: &str, to: &str) -> Option<UpdateKind> {
        version::classify_kind(from, to)
    }

    async fn dependencies(&self, project: &Project, scope: DepScope) -> Result<Vec<Dependency>> {
        let lock = std::fs::read_to_string(project.root.join(L::LOCKFILE))?;
        let manifest = std::fs::read_to_string(&project.manifest).unwrap_or_default();
        let routing_intact = L::ambient_origin_intact(project)
            && (L::RECORDS_ORIGIN || self.confirmed_clean(&project.root).await);
        let mut deps = Vec::new();
        for resolved in L::parse(&lock, &manifest)? {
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
                declared_bound: None,
                members: Vec::new(),
                pinned: false,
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

    fn mutation_installs(&self) -> bool {
        L::INSTALLS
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

    fn external_resolve_roots(&self, project: &Project) -> Result<Vec<Utf8PathBuf>> {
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
        let mut paths = vec![Utf8Path::new(L::LOCKFILE)];
        if L::MANIFEST != L::LOCKFILE {
            paths.push(Utf8Path::new(L::MANIFEST));
        }
        ProjectMutationJournal::capture(&project.root, paths)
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
        // own requirement rewrites and what `poetry add` wrote to the manifest and the lock, never
        // a capture of the disk.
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
        let mut report = ApplyReport::default();
        if L::ID == Pip::ID {
            for change in &plan.changes {
                if rewrite_pip_requirement(project, state, change)? {
                    report.applied.push(change.clone());
                } else {
                    report.skipped.push(not_eligible(change));
                }
            }
            return Ok(report);
        }

        // `poetry add` writes to the main dependencies, so a package declared only in a group or
        // an extra, or not at all, would land there beside the declaration that governs it.
        let main = lock::parse_poetry_main(&std::fs::read_to_string(&project.manifest)?);
        for change in &plan.changes {
            if !lock::is_direct(&main, &change.package.name) {
                report.skipped.push(Skipped {
                    detail: Some(
                        "not a main dependency, and `poetry add` would add it to the main \
                         dependencies"
                            .to_string(),
                    ),
                    ..not_eligible(change)
                });
                continue;
            }
            let args = L::upgrade_args(&change.package.name, change.to.as_str());
            // `poetry add` writes the manifest and the lock, and nothing else cooldown tracks.
            let added = state
                .run_native(
                    &[Utf8Path::new(L::LOCKFILE), Utf8Path::new(L::MANIFEST)],
                    self.driver.run(&project.root, &args),
                    Result::is_ok,
                )
                .await?;
            match added {
                Ok(()) => report.applied.push(change.clone()),
                Err(e) => report.skipped.push(skipped_on_apply_error(change, e)?),
            }
        }
        Ok(report)
    }
}

/// Rewrites `change`'s pin in `project`'s `requirements.txt` through `state`, as cooldown's own
/// checked write over the bytes `state` expects there, and returns whether the file held a pin to
/// rewrite.
///
/// # Errors
///
/// Returns [`CoreError::Filesystem`] when the file was missing when the apply was prepared.
fn rewrite_pip_requirement(
    project: &Project,
    state: &mut ProjectMutationState,
    change: &Change,
) -> Result<bool> {
    let path = Utf8Path::new(Pip::LOCKFILE);
    let Some(content) = state.file(path).and_then(ProjectMutationFile::contents) else {
        return Err(CoreError::Filesystem(format!(
            "{} does not exist",
            project.root.join(path)
        )));
    };
    let content =
        std::str::from_utf8(content).map_err(|err| CoreError::Parse(format!("{path}: {err}")))?;
    let Some(rewritten) =
        lock::rewrite_requirement_pin(content, &change.package.name, change.to.as_str())
    else {
        return Ok(false);
    };
    state.write_owned(path, rewritten.as_bytes())?;
    Ok(true)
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

        let Finished { report, .. } = apply_httpx(&tool, root, || Ok(())).await?;

        std::assert_matches!(report, Err(CoreError::Filesystem(_)));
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

    #[cfg(unix)]
    const POETRY_MANIFEST: &str = indoc! {r#"
        [tool.poetry.dependencies]
        httpx = "^0.27"
    "#};

    /// A Poetry tool whose `poetry` is a script that copies `added.toml` and `added.lock` over the
    /// manifest and the lock, then exits with the status `status` names, 0 when absent.
    #[cfg(unix)]
    fn scripted_poetry(root: &Utf8Path) -> eyre::Result<PyTool<Poetry>> {
        use std::os::unix::fs::PermissionsExt as _;

        std::fs::write(root.join("pyproject.toml"), POETRY_MANIFEST)?;
        std::fs::write(root.join("poetry.lock"), "httpx 0.27.0\n")?;
        std::fs::write(
            root.join("added.toml"),
            POETRY_MANIFEST.replace("^0.27", "0.28.1"),
        )?;
        std::fs::write(root.join("added.lock"), "httpx 0.28.1\n")?;
        let script = root.join("poetry-fake");
        std::fs::write(
            &script,
            indoc! {r#"
                #!/bin/sh
                [ "$1" = add ] || exit 1
                cp added.toml pyproject.toml
                cp added.lock poetry.lock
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

    /// What a successful `poetry add` wrote to the manifest and the lock is the apply's own, so a
    /// rollback against the state the apply hands back puts the preimage back.
    #[cfg(unix)]
    #[tokio::test]
    async fn what_poetry_add_wrote_is_owned_by_the_apply() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 path"))?;
        let tool = scripted_poetry(root)?;

        let Finished {
            mutation,
            report,
            postimage,
        } = apply_httpx(&tool, root, || Ok(())).await?;

        assert_eq!(report?.applied.len(), 1);
        assert_eq!(
            expected(&postimage, "poetry.lock"),
            Some(b"httpx 0.28.1\n".to_vec())
        );
        mutation.journal().restore_if_unchanged(&postimage)?;
        assert_eq!(
            std::fs::read_to_string(root.join("pyproject.toml"))?,
            POETRY_MANIFEST
        );
        assert_eq!(
            std::fs::read_to_string(root.join("poetry.lock"))?,
            "httpx 0.27.0\n"
        );
        Ok(())
    }

    /// A failed `poetry add` cannot show who changed the manifest while it ran, so a change it
    /// leaves is a conflict rather than the apply's own, and a rollback keeps it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_change_a_failed_poetry_add_leaves_is_never_adopted() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 path"))?;
        let tool = scripted_poetry(root)?;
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
            expected(&postimage, "pyproject.toml"),
            Some(POETRY_MANIFEST.as_bytes().to_vec())
        );
        std::assert_matches!(
            mutation.journal().restore_if_unchanged(&postimage),
            Err(CoreError::LockConflict(_))
        );
        assert_eq!(
            std::fs::read_to_string(root.join("pyproject.toml"))?,
            POETRY_MANIFEST.replace("^0.27", "0.28.1")
        );
        Ok(())
    }

    /// Only poetry's apply installs: `poetry add` syncs the virtualenv, while pip's apply
    /// rewrites `requirements.txt` and leaves installing to `--build`.
    #[test]
    fn only_the_poetry_apply_installs() {
        let cache = tempfile::tempdir().expect("cache");
        let http =
            SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default()).expect("http");

        assert!(!PyTool::<Pip>::from_http(http.clone()).mutation_installs());
        assert!(PyTool::<Poetry>::from_http(http).mutation_installs());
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
    #[test]
    fn a_preview_stages_every_included_file() -> eyre::Result<()> {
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

        let mut staged = tool.external_resolve_roots(&project)?;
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

    /// `poetry add` writes to the main dependencies, so the apply runs it only for a main
    /// dependency and holds a package declared only in a group as not eligible, without running
    /// Poetry for it.
    #[cfg(unix)]
    #[tokio::test]
    async fn poetry_apply_never_adds_a_group_only_package() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        let outside = tempfile::tempdir()?;
        let outside = Utf8PathBuf::from_path_buf(outside.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        std::fs::write(
            root.join("poetry.lock"),
            indoc! {r#"
                package = [
                    { name = "six", version = "1.16.0" },
                    { name = "pytest", version = "7.4.0" },
                ]
            "#},
        )?;
        std::fs::write(
            root.join("pyproject.toml"),
            indoc! {r#"
                [project]
                name = "demo"
                dependencies = ["six==1.16.0"]

                [tool.poetry.group.test.dependencies]
                pytest = "7.4.0"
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
        // A Poetry stand-in that records every invocation outside the project
        let log = outside.join("invocations.log");
        let script = pip_config_script(&outside, &format!(r#"echo "$@" >> '{log}'"#));
        let cache = tempfile::tempdir()?;
        let mut tool = PyTool::<Poetry>::from_http(SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        tool.driver = Driver::from_program(script.as_str());
        let change = |name: &str, from: &str, to: &str| Change {
            package: PackageId::new(Poetry::ID, name, Some(PYPI.to_string())),
            from: Version::new(from),
            to: Version::new(to),
            kind: cooldown_core::UpdateKind::Patch,
            downgrade: false,
            direct: true,
            members: Vec::new(),
        };
        let plan = Plan {
            changes: vec![
                change("pytest", "7.4.0", "7.4.4"),
                change("six", "1.16.0", "1.17.0"),
            ],
            rewrite: cooldown_core::RewriteMode::Auto,
            ..Plan::default()
        };

        let mutation = PreparedMutation::prepare(&tool, &project, &plan).await?;
        let report = tool.apply(&mutation).await?;

        // The main dependency is added, and the group-only package is held without Poetry
        let applied: Vec<&str> = report
            .applied
            .iter()
            .map(|change| change.package.name.as_str())
            .collect();
        assert_eq!(applied, ["six"]);
        assert_eq!(report.skipped.len(), 1, "{:?}", report.skipped);
        let held = &report.skipped[0];
        assert_eq!(held.change.package.name, "pytest");
        assert_eq!(held.reason, SkipReason::NotEligible);
        assert_eq!(std::fs::read_to_string(&log)?, "add six@1.17.0\n");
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
