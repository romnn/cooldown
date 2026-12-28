//! The Python/uv [`Tool`](cooldown_core::Tool): detection, the resolved graph +
//! per-file upload times from `uv.lock`, `PyPI` as the publish-time fallback,
//! native `[tool.uv]` cooldown config, and `uv`-driven resolution/apply.
//! The core owns the verdict; uv only resolves/applies a window.

use crate::artifact::{candidate_published_at, published_at_for_artifacts};
use crate::constraints::LocalConstraints;
use crate::cutoff::{self, PackageCutoff, cutoff_at, package_cutoffs};
use crate::lock::{Package, UvLock};
use crate::manifest;
use crate::native::{parse_native, uv_table};
use crate::pypi::{PYPI, PyPi};
use crate::uvcmd::{Uv, pins};
use crate::{simple, version};
use async_trait::async_trait;
use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use cooldown_adapter_util::{
    RegistryVersionClassifier, build_registry_releases, verify_current_report,
};
use cooldown_core::{
    ApplyAttempt, ApplyObserver, ApplyReport, ArtifactScope, Capabilities, Change, CoreError,
    DepScope, Dependency, Diagnostic, DiagnosticKind, FetchContext, FileImages, LockComparison,
    LockReporting, LockVerifyReport, MemberRef, NativePolicyLayer, PackageId, PackageRegistry,
    Plan, PreparedMutation, Project, ProjectMarker, ProjectMutationFile, ProjectMutationJournal,
    ProjectMutationState, RawRelease, Release, ReleaseFetcher, ReleaseOrder, ReleaseQuality,
    ResolveInputs, ResolvedPolicy, Result, RewriteMode, SkipReason, Skipped, SyncReport, SyncScope,
    ToolId, ToolRead, ToolWrite, UnjudgedPackage, UpdateKind, VerifyReport, Version,
};
use cooldown_registry::SharedHttp;
use jiff::Timestamp;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;

/// The [`ToolId`] for the Python/uv adapter (`"uv"`).
pub const UV_ID: ToolId = ToolId("uv");

/// The Python/uv implementation of the [`Tool`](cooldown_core::Tool) port.
///
/// It detects `uv.lock` projects, reads the resolved graph and per-file upload
/// times from the lock (falling back to [`PyPi`] for the publish instant), parses
/// `[tool.uv]` cooldown config as a native policy layer, and drives the `uv` CLI
/// to re-resolve and apply a chosen window. The verdict itself is the core's;
/// uv only resolves and applies.
pub struct UvTool {
    http: SharedHttp,
    pypi: PyPi,
    uv: Uv,
    /// The packages that PyPI does not have as locked and whose index does not tell enough, each
    /// with what is missing.
    index_gaps: parking_lot::Mutex<BTreeSet<(String, String)>>,
}

impl UvTool {
    /// The registry and every uv command share the run's network policy.
    #[must_use]
    pub fn from_http(http: SharedHttp) -> Self {
        Self {
            uv: Uv::new(http.options().offline),
            pypi: PyPi::new(http.clone()),
            http,
            index_gaps: parking_lot::Mutex::default(),
        }
    }

    /// The releases of a package that uv locked from `index`, given the answer of PyPI.
    ///
    /// PyPI answers for every release that it has, whichever index serves it.
    /// Only the index knows another one, such as a CPU build or a private package.
    async fn index_releases(
        &self,
        index: &str,
        dep: &Dependency,
        pypi: Result<Vec<RawRelease>>,
    ) -> Result<Vec<RawRelease>> {
        let current = dep.current.as_str();
        let locked =
            |release: &RawRelease| version::same_version(release.version.as_str(), current);
        let pypi = match pypi {
            Ok(releases) if releases.iter().any(locked) => return Ok(releases),
            Err(CoreError::NotFound(_)) => None,
            pypi => Some(pypi?),
        };
        let name = &dep.package.name;
        let err = match simple::releases(&self.http, index, name, &dep.current, &[]).await {
            Ok(listed) => {
                if listed.iter().any(|release| {
                    release.published_at.is_none()
                        && version::compare(release.version.as_str(), current).is_ge()
                }) {
                    self.index_gap(dep, UNDATED);
                }
                return Ok(listed);
            }
            // Nothing but the index knows a private package, so its outage is no answer.
            Err(err) if pypi.is_none() && err.is_transient() => return Err(err),
            Err(err) => err,
        };
        self.index_gap(dep, &unread(&err));
        Ok(pypi.unwrap_or_default())
    }

    /// The date that `index` gives the locked `artifacts` of `dep`.
    async fn index_date(
        &self,
        index: &str,
        dep: &Dependency,
        artifacts: &[cooldown_core::ArtifactId],
    ) -> Option<Timestamp> {
        let name = &dep.package.name;
        let listed = simple::releases(&self.http, index, name, &dep.current, artifacts)
            .await
            .inspect_err(|err| self.index_gap(dep, &unread(err)))
            .ok()?;
        let date = listed
            .iter()
            .find(|release| version::same_version(release.version.as_str(), dep.current.as_str()))
            .and_then(|release| published_at_for_artifacts(&release.artifacts, artifacts));
        if date.is_none() {
            self.index_gap(dep, UNDATED);
        }
        date
    }

    fn index_gap(&self, dep: &Dependency, gap: &str) {
        let gap = cooldown_core::redact::url_secrets(gap);
        let name = dep.package.name.clone();
        self.index_gaps.lock().insert((name, gap));
    }
}

/// What an index leaves out that serves its files without upload dates.
const UNDATED: &str = "its index gives cooldown no upload dates";

fn unread(err: &CoreError) -> String {
    format!("cooldown cannot read its index ({err})")
}

fn classify_quality(v: &str) -> ReleaseQuality {
    if version::is_prerelease(v) {
        ReleaseQuality::Prerelease
    } else {
        ReleaseQuality::Stable
    }
}

/// Builds the sorted, deduplicated [`Release`] list the core consumes.
///
/// Unparsable versions are dropped, the rest are sorted by [`version::compare`]
/// and deduplicated, then each is stamped with its update kind relative to
/// `current`, its quality, and an opaque [`ReleaseOrder`] token: the big-endian
/// index, so byte-lexicographic order matches PEP 440 order. The index is widened
/// with [`u32::try_from`] and saturated at [`u32::MAX`], which a real release count
/// can never reach.
#[must_use]
pub fn build_releases(
    current: &str,
    raw: Vec<RawRelease>,
    dep: &Dependency,
    fetch: &FetchContext<'_>,
) -> Vec<Release> {
    let raw: Vec<RawRelease> = raw
        .into_iter()
        .map(|mut release| {
            if matches!(fetch.artifacts, ArtifactScope::Environment) {
                release.published_at = candidate_published_at(&release.artifacts, &dep.artifacts);
            }
            release
        })
        .collect();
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

fn read_lock(project: &Project) -> Result<UvLock> {
    let content = std::fs::read_to_string(project.root.join("uv.lock"))?;
    UvLock::parse(&content)
}

/// Use the journal's bytes both before the trial and after each successful uv write.
fn mutation_lock(state: &ProjectMutationState) -> Result<UvLock> {
    let bytes = state
        .file(Utf8Path::new("uv.lock"))
        .and_then(ProjectMutationFile::contents)
        .ok_or_else(|| CoreError::LockUnreadable("uv.lock is missing".into()))?;
    UvLock::parse(
        std::str::from_utf8(bytes)
            .map_err(|err| CoreError::LockUnreadable(format!("uv.lock: {err}")))?,
    )
}

/// The lock of the project `fetch` reads, parsed once per batch, or `None` when it cannot be read.
fn batch_lock(fetch: &FetchContext<'_>) -> Option<Arc<UvLock>> {
    let read = || read_lock(fetch.project).ok().map(Arc::new);
    match fetch.batch {
        Some(batch) => {
            let path = fetch.project.root.join("uv.lock");
            Option::clone(&*batch.entry(path.as_str(), read)?)
        }
        None => read(),
    }
}

/// The project itself as the single declaring member, for attributing a manifest-only requirement
/// (a build backend) in reports and for `--package`/exclude scoping. Prefers the lock's recorded
/// project-root package name, falling back to the manifest's `[project].name`; an unnameable project
/// yields no member (the dependency is still reported, just without a "used by").
fn project_member(project: &Project, lock: &UvLock) -> Result<Vec<MemberRef>> {
    let name = match lock
        .packages
        .iter()
        .find(|pkg| {
            pkg.source
                .as_ref()
                .is_some_and(crate::lock::Source::is_project_root)
        })
        .map(|pkg| pkg.name.clone())
    {
        Some(name) => Some(name),
        None => project_name(&project.manifest)?,
    };
    Ok(name
        .map(|name| {
            vec![MemberRef {
                name,
                path: ".".to_string(),
            }]
        })
        .unwrap_or_default())
}

/// Whether the manifest routes resolution through a custom index or location (`[[tool.uv.index]]`,
/// `tool.uv.index-url`/`extra-index-url`/`find-links`/`no-index`).
fn manifest_declares_custom_index(manifest: &Utf8Path) -> Result<bool> {
    Ok(uv_table(manifest)?
        .as_ref()
        .is_some_and(crate::ambient::declares_index_keys))
}

/// The `[project].name` declared in a `pyproject.toml`, or `None` when absent.
fn project_name(manifest: &Utf8Path) -> Result<Option<String>> {
    let Some(value) =
        cooldown_toml_util::read_toml_file::<toml::Value>(manifest, "pyproject.toml")?
    else {
        return Ok(None);
    };
    Ok(value
        .get("project")
        .and_then(|project| project.get("name"))
        .and_then(toml::Value::as_str)
        .map(ToString::to_string))
}

#[async_trait]
impl ToolRead for UvTool {
    fn version_command(&self) -> Option<cooldown_core::trace::ToolVersionCommand> {
        Some(cooldown_core::trace::ToolVersionCommand {
            program: self.uv.bin.clone(),
            arguments: vec!["--version".into()],
        })
    }

    fn evidence(&self, project: &Project) -> Result<cooldown_core::trace::Evidence> {
        use cooldown_core::trace::GraphCoverage;
        let mut evidence = cooldown_adapter_util::evidence::native(
            project,
            "uv.lock",
            GraphCoverage::Resolved,
            &[],
            &["uv.toml", ".python-version"],
        );
        for path in cooldown_adapter_util::evidence::candidates(
            &project.root,
            &["pyproject.toml", "uv.toml", ".python-version"],
        )? {
            let role = match path.file_name() {
                Some("pyproject.toml") => cooldown_core::trace::InputRole::Manifest,
                _ => cooldown_core::trace::InputRole::Configuration,
            };
            evidence
                .inputs
                .push(cooldown_core::trace::EvidenceInput { path, role });
        }
        if let Ok(lock) = read_lock(project) {
            for package in &lock.packages {
                if let Some(source) = &package.source {
                    for relative in [&source.editable, &source.directory, &source.path]
                        .into_iter()
                        .flatten()
                    {
                        let path = project.root.join(relative);
                        let path = if path.is_dir() {
                            path.join("pyproject.toml")
                        } else {
                            path
                        };
                        evidence.inputs.push(cooldown_core::trace::EvidenceInput {
                            path,
                            role: cooldown_core::trace::InputRole::ResolverInput,
                        });
                    }
                }
            }
        }
        evidence
            .limitations
            .push("dynamic Python build backends may read additional source files".into());
        cooldown_adapter_util::evidence::environment(
            &mut evidence,
            &[
                "UV_CONFIG_FILE",
                "XDG_CONFIG_DIRS",
                "APPDATA",
                "PROGRAMDATA",
                "UV_EXCLUDE_NEWER",
                "UV_NO_CONFIG",
                "UV_PYTHON",
            ],
        );
        crate::ambient::record_evidence(&mut evidence, &project.root)?;
        Ok(evidence)
    }

    fn id(&self) -> ToolId {
        UV_ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            has_pseudo: false,
            has_incompatible: false,
            has_dist_tags: false,
            can_sync: true,
            artifact_granular: true,
            advisory_ecosystem: Some("PyPI"),
            honors_generated_members: false,
        }
    }

    fn project_marker(&self) -> cooldown_core::ProjectMarker {
        // Each `uv.lock` marks an independent project. A uv *workspace* keeps a single lock at its
        // root and its members carry only a `pyproject.toml` (no nested lock), so a `uv.lock` found
        // below another is never a workspace member — it is a separate project that resolves on its
        // own and must be synced/checked in its own right. Hence `workspace_root: false`: nested
        // locks are not collapsed into the topmost one.
        ProjectMarker {
            marker: "uv.lock",
            manifest: "pyproject.toml",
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

    async fn unjudged(&self, project: &Project) -> Result<Vec<UnjudgedPackage>> {
        Ok(read_lock(project)?.unjudged())
    }

    async fn dependencies(&self, project: &Project, scope: DepScope) -> Result<Vec<Dependency>> {
        let lock = read_lock(project)?;
        let direct: std::collections::HashSet<String> = lock.direct_names().into_iter().collect();
        let floors = lock.graph_floors();
        let ceilings = lock.graph_ceilings();
        let declared_bounds = lock.declared_bounds();
        let exact_pins: std::collections::HashSet<String> = lock
            .manifests()
            .iter()
            .flat_map(|manifest| crate::native::exact_pinned_names(&project.root.join(manifest)))
            .collect();
        let local = LocalConstraints::read(&project.manifest)?;
        // A uv project is a single package, so it is the source for every dependency it declares.
        let project_member = project_member(project, &lock)?;
        // The manifest's own `[tool.uv]` index keys are as much a reroute as a `uv.toml`: the
        // lock's per-package URLs predate whatever was added there, and the resolve a shortened
        // window triggers honors the manifest.
        let index_rerouted = crate::ambient::reroutes(&project.root)
            || manifest_declares_custom_index(&project.manifest)?;

        let mut deps = Vec::new();
        for pkg in &lock.packages {
            let Some(source) = &pkg.source else { continue };
            if source.is_root() || !source.is_registry() {
                continue; // skip the root project and non-registry (path/git) packages
            }
            let Some(version) = &pkg.version else {
                continue;
            };
            let is_direct = direct.contains(&pkg.name);
            if scope == DepScope::Direct && !is_direct {
                continue;
            }
            // The project's own exact pin surfaces as `pinned` (held, with a repin target shown); the
            // ceiling is reserved for caps imposed by *other* requirers, so it is only set when the
            // dependency is not already pinned (mirroring the cargo adapter).
            // An override replaces every declared requirement on the package, the project's own
            // included, so none of them pins, caps, or bounds it.
            let overridden = local.overrides(&pkg.name);
            let pinned = !overridden && exact_pins.contains(&pkg.name);
            // A requirer's `==` pin caps this package only when it is *active*: some pinned version
            // must equal the version uv resolved here. A marker-gated or otherwise inactive pin
            // resolves to a different version and imposes no real bound, so it is ignored. The
            // resolved version is recorded as the ceiling so it is the canonical form that matches a
            // fetched release (the raw specifier may not be PEP 440-normalized).
            let graph_ceiling = (!pinned && !overridden)
                .then(|| ceilings.get(&pkg.name))
                .flatten()
                .filter(|pins| {
                    pins.iter()
                        .any(|pin| crate::version::compare(pin, version).is_eq())
                })
                .map(|_| Version::new(version.clone()));
            // The lock records which index served each package. Only the canonical PyPI index
            // proves membership in OSV's `PyPI` ecosystem; any other URL (private registry,
            // mirror, proxy) may shadow a public name, so the package carries no advisory
            // identity. Index configuration (`[tool.uv]` in the manifest or an ancestor
            // `pyproject.toml`, project/ancestor/user/system `uv.toml`, `UV_*` variables)
            // vetoes on top: adopting a shortened window means a future resolve, and that
            // resolve honors routing the lock predates.
            // `uv.lock` names are normalized already in practice, but PEP 503 normalization is
            // idempotent and OSV's `PyPI` documents only match that form.
            let advisory_identity = source
                .registry
                .as_deref()
                .filter(|url| crate::pypi::is_pypi_index(url))
                .filter(|_| !index_rerouted)
                .map(|_| cooldown_adapter_util::pep503_normalize(&pkg.name));
            deps.push(Dependency {
                package: pkg.registry_id(),
                advisory_identity,
                current: Version::new(version.clone()),
                current_quality: classify_quality(version),
                direct: is_direct,
                artifacts: pkg.artifact_ids(),
                graph_floor: floors.get(&pkg.name).map(|v| Version::new(v.clone())),
                graph_ceiling,
                declared_bound: if is_direct && !overridden {
                    declared_bounds.get(&pkg.name).cloned()
                } else {
                    None
                },
                members: if is_direct {
                    project_member.clone()
                } else {
                    Vec::new()
                },
                pinned,
                hold_edges: Vec::new(),
            });
        }
        Ok(deps)
    }

    async fn manifest_constraints(&self, project: &Project) -> Result<Vec<Dependency>> {
        let build_requires = crate::build_requires::build_requires(&project.manifest)?;
        if build_requires.is_empty() {
            return Ok(Vec::new());
        }
        // A build backend that is also a normal locked dependency is already reported by
        // `dependencies`; skip it here so it surfaces once, through the lock-driven path.
        let lock = read_lock(project)?;
        let locked: std::collections::HashSet<String> = lock
            .packages
            .iter()
            .map(|pkg| crate::native::normalize_name(&pkg.name))
            .collect();
        let members = project_member(project, &lock)?;
        // A build requirement has no lock entry recording which index served it, so its origin
        // is the project's configured default: PyPI, unless the manifest — or any ambient
        // config surface (project/ancestor/user/system `uv.toml`, ancestor `pyproject.toml`
        // `[tool.uv]` tables, `UV_*` variables) — routes resolution
        // through a custom index; then no build requirement's origin is provable and none
        // carries an advisory identity. The lock-backed path above stays the per-package
        // authority.
        let custom_index = manifest_declares_custom_index(&project.manifest)?
            || crate::ambient::reroutes(&project.root);
        let deps = build_requires
            .into_iter()
            .filter(|req| !locked.contains(&req.name))
            .map(|req| {
                let crate::build_requires::BuildRequire {
                    name,
                    floor,
                    pinned,
                    bound,
                } = req;
                let advisory_identity =
                    (!custom_index).then(|| cooldown_adapter_util::pep503_normalize(&name));
                Dependency {
                    package: PackageId::new(UV_ID, name, Some(PYPI.to_string())),
                    advisory_identity,
                    current_quality: classify_quality(&floor),
                    current: Version::new(floor),
                    direct: true,
                    // The build backend has no `uv.lock` entry, so there are no locked artifacts and
                    // no graph-imposed floor/ceiling: the requirement floor is the only anchor.
                    artifacts: Vec::new(),
                    graph_floor: None,
                    graph_ceiling: None,
                    declared_bound: bound,
                    members: members.clone(),
                    pinned,
                    hold_edges: Vec::new(),
                }
            })
            .collect();
        Ok(deps)
    }

    async fn native_policy(&self, project: &Project) -> Result<Option<NativePolicyLayer>> {
        parse_native(&project.manifest)
    }

    async fn verify_lock_current(&self, project: &Project) -> Result<LockVerifyReport> {
        // Name the project because the TTY omits the diagnostic's path.
        Ok(verify_current_report(
            self.uv.verify_check(&project.root).await?,
            "uv.lock is current",
            &format!("uv.lock is stale in {}; run `uv lock`", project.root),
        ))
    }
}

#[async_trait]
impl ReleaseFetcher for UvTool {
    fn release_warnings(&self) -> Vec<Diagnostic> {
        let warning = |(name, gap): &(String, String)| {
            let message = format!("updates can be missing, since {gap}");
            Diagnostic::new(DiagnosticKind::UnknownAge, message)
                .with_tool(UV_ID.as_str())
                .with_package(name)
        };
        self.index_gaps.lock().iter().map(warning).collect()
    }

    async fn releases(
        &self,
        dep: &Dependency,
        fetch: &FetchContext<'_>,
        _candidates: cooldown_core::CandidateScope,
    ) -> Result<Vec<Release>> {
        let pypi = self.pypi.releases(&dep.package, &dep.current).await;
        let raw = match dep.package.index() {
            Some(index) => self.index_releases(index, dep, pypi).await?,
            None => pypi?,
        };
        Ok(build_releases(dep.current.as_str(), raw, dep, fetch))
    }

    fn classify_for_project(&self, dep: &Dependency, _project: &Project, releases: &mut [Release]) {
        if let Some(requirement) = dep.declared_bound.as_deref() {
            for release in releases {
                release.beyond_declared_bound =
                    !version::version_in_range(requirement, release.version.as_str());
            }
        }
    }

    fn releases_are_project_scoped(&self) -> bool {
        // uv is artifact-granular: `releases`/`locked_release` derive publish instants from the
        // project's own locked artifacts (`dep.artifacts`, and this project's `uv.lock`), so the
        // answer differs per project. The cache must key by project, not share across uv projects.
        true
    }

    async fn locked_release(&self, dep: &Dependency, fetch: &FetchContext<'_>) -> Result<Release> {
        let selected: &[_] = match fetch.artifacts {
            ArtifactScope::Environment => &dep.artifacts,
            ArtifactScope::All => &[],
        };
        // Prefer the lock's recorded per-file upload time; fall back to PyPI, then to the index.
        let mut time = batch_lock(fetch).and_then(|lock| {
            lock.find(&dep.package, dep.current.as_str())
                .and_then(|package| package.published_at_for_artifacts(selected))
        });
        if time.is_none() {
            let pypi = &self.pypi;
            time = pypi
                .published_at(&dep.package, &dep.current, selected)
                .await?;
        }
        if time.is_none()
            && let Some(index) = dep.package.index()
        {
            time = self.index_date(index, dep, selected).await;
        }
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

/// The resolved registry-package versions of a lock, keyed by package and index — the snapshot `apply`
/// diffs before/after the whole-graph re-resolve to report *every* net version change (the upgrades,
/// the downgrades the resolve forced for consistency, and the candidates left held below their
/// newest-within-window). Only registry packages carry a comparable version; the root and path/git
/// sources are skipped.
fn locked_versions(lock: &UvLock) -> std::collections::HashMap<PackageId, String> {
    lock.packages
        .iter()
        .filter_map(|pkg| Some((pkg.registry_id(), pkg.registry_version()?.to_owned())))
        .collect()
}

/// The highest version that the copies of each package of `changes` may end on, by their index.
///
/// Naming a package frees all its copies, and uv applies a bound to every fork that it covers.
/// So a bound has to admit the versions that `lock` holds and no change moves, beside the targets.
/// All indexes share one bound if the markers cannot tell their copies apart, as under extras that
/// conflict.
/// A bound also admits the local builds of its version, which an ordered one cannot name.
fn upgrade_bounds(lock: &UvLock, changes: &[Change]) -> Vec<String> {
    let mut args = Vec::new();
    let names: BTreeSet<_> = changes.iter().map(|change| &change.package.name).collect();
    for name in names {
        let changes = changes.iter().filter(|change| change.package.name == *name);
        let copies = lock.packages.iter().filter(|package| package.name == *name);
        let mut seen = HashSet::new();
        let distinct = copies.clone().all(|copy| {
            let markers = &copy.resolution_markers;
            !markers.is_empty() && markers.iter().all(|marker| seen.insert(marker))
        });
        let moves = |copy: &Package, version: &str| {
            let mut changes = changes.clone();
            changes.any(|change| {
                change.package.index() == copy.alternate_index() && change.from.as_str() == version
            })
        };
        let kept = copies.clone().filter_map(|copy| {
            let version = copy.version.as_deref()?;
            (!moves(copy, version)).then_some((copy.alternate_index(), version))
        });
        let targets = changes
            .clone()
            .map(|change| (change.package.index(), change.to.as_str()));
        let mut bounds = BTreeMap::new();
        for (index, version) in kept.chain(targets) {
            let bound = bounds.entry(index.filter(|_| distinct)).or_insert(version);
            if version::compare(version, bound).is_gt() {
                *bound = version;
            }
        }
        for (&group, bound) in &bounds {
            let public = bound.split_once('+').map_or(*bound, |(public, _)| public);
            let bound = format!("{name}<={public}");
            if bounds.len() == 1 {
                args.extend(["-P".into(), bound]);
                continue;
            }
            for copy in copies
                .clone()
                .filter(|copy| copy.alternate_index() == group)
            {
                for marker in &copy.resolution_markers {
                    args.extend(["-P".into(), format!("{bound}; {marker}")]);
                }
            }
        }
    }
    args
}

/// The resolve that tries a plan.
struct Trial {
    args: Vec<String>,
    /// The packages whose cutoff is off, because uv would find no release of them under one.
    undated: BTreeSet<String>,
}

impl Trial {
    fn new(project: &Project, lock: &UvLock, plan: &Plan) -> Self {
        let mut args = upgrade_bounds(lock, &plan.changes);
        let mut cutoffs = cutoff::of_trial(project, plan);
        let mut undated = BTreeSet::new();
        for (name, copies) in lock.undated() {
            let exempt = match cutoffs.get(name) {
                Some(cutoff) => *cutoff == PackageCutoff::Disabled,
                None => project.exclude_newer.is_none(),
            };
            if exempt {
                continue;
            }
            // Without a cutoff, uv 0.9 would take the newest release of an unplanned package.
            if !plan
                .changes
                .iter()
                .any(|change| change.package.name == name)
            {
                let Some(pins) = pins(lock, &copies) else {
                    continue;
                };
                args.extend(pins);
            }
            cutoffs.insert(name.to_string(), PackageCutoff::Disabled);
            undated.insert(name.to_string());
        }
        args.extend(cutoff::args(project, &cutoffs));
        Self { args, undated }
    }

    /// Refuses a release without upload times that uv chose itself because the trial had switched
    /// its cutoff off.
    fn verify(&self, before: &UvLock, plan: &Plan, selected: &UvLock) -> Result<()> {
        for package in &selected.packages {
            let Some(version) = package.registry_version() else {
                continue;
            };
            let id = package.registry_id();
            let chosen = !(self.undated.contains(&package.name) && package.undated())
                || before.find(&id, version).is_some()
                || plan.changes.iter().any(|change| {
                    change.package == id && version::same_version(change.to.as_str(), version)
                });
            if !chosen {
                return Err(CoreError::UnacceptableResolve(format!(
                    "uv chose {} {version}, which has no upload date",
                    package.name
                )));
            }
        }
        Ok(())
    }
}

/// A net version change `apply` derived from the before/after lock diff for a package the plan did not
/// itself name — collateral movement the whole-graph re-resolve forced. Reported so no package's
/// version change is ever silent: a forced downgrade of a non-candidate (e.g. `typer` regressing
/// because `huggingface-hub` rose) surfaces as its own report row.
fn collateral_change(name: &PackageId, from: &str, to: &str) -> Change {
    let from_version = Version::new(from.to_string());
    let to_version = Version::new(to.to_string());
    let downgrade = version::compare(to, from).is_lt();
    Change {
        package: name.clone(),
        from: from_version,
        to: to_version,
        // A collateral move is always transitive consistency churn, not a directly-declared bump, and
        // its update kind is informational only; `Minor` is the neutral label the renderer shows.
        kind: cooldown_core::UpdateKind::Minor,
        downgrade,
        direct: false,
        members: Vec::new(),
    }
}

/// The net version changes of the before/after lock diff that `applied` does not already report,
/// as sorted collateral rows.
///
/// A held candidate can still move off its baseline. Exclude only the exact moves already
/// reported, comparing versions semantically so an equivalent spelling never double-reports.
fn collateral_changes(
    before: &std::collections::HashMap<PackageId, String>,
    after: &std::collections::HashMap<PackageId, String>,
    applied: &[Change],
) -> Vec<Change> {
    let reported = |name: &PackageId, from: &str, to: &str| {
        applied.iter().any(|change| {
            &change.package == name
                && version::compare(change.from.as_str(), from).is_eq()
                && version::compare(change.to.as_str(), to).is_eq()
        })
    };
    let mut changes: Vec<Change> = before
        .iter()
        .filter_map(|(name, from)| {
            let to = after.get(name)?;
            (version::compare(from, to).is_ne() && !reported(name, from, to))
                .then(|| collateral_change(name, from, to))
        })
        .collect();
    changes.sort_by(|a, b| a.package.name.cmp(&b.package.name));
    changes
}

impl UvTool {
    /// Chooses versions under cooldown's window and locks them under uv's own settings,
    /// honoring [`RewriteMode`] for their declared requirements.
    ///
    /// Widening runs only for the planned candidates whose declared `pyproject` requirement would
    /// otherwise cap them below their target: `Always` widens every candidate up front; `Auto`
    /// widens only those the resolve left short of their target because of their *own* declared cap
    /// (a candidate held by *another* package's requirement is a real conflict the full-lock diff
    /// then reports, not a missing widen).
    ///
    /// Neither widening touches a candidate the project's own `[tool.uv]` declarations hold: an
    /// override makes uv ignore the declared requirement, and a constraint excluding the target
    /// turns a raised floor into an unsatisfiable resolve. The resolve then holds such a candidate,
    /// and the held row names the declaration.
    async fn whole_graph_resolve(
        &self,
        project: &Project,
        plan: &Plan,
        before: &UvLock,
        state: &mut ProjectMutationState,
    ) -> Result<UvLock> {
        let trial = Trial::new(project, before, plan);
        let upgrade = plan.changes.iter().any(|change| !change.downgrade);
        let local = LocalConstraints::read(&project.manifest)?;
        let widenable = |change: &Change| {
            !local.overrides(&change.package.name)
                && local
                    .excluding(&change.package.name, change.to.as_str())
                    .is_none()
        };
        // A shared requirement must admit the lowest target, whichever copy uv resolves first.
        let mut floors = BTreeMap::new();
        for change in plan.changes.iter().filter(|change| widenable(change)) {
            let floor = floors.entry(&change.package.name).or_insert(change);
            if version::compare(change.to.as_str(), floor.to.as_str()).is_lt() {
                *floor = change;
            }
        }
        if matches!(plan.rewrite, RewriteMode::Always) {
            for floor in floors.values() {
                widen_declarations(project, state, floor)?;
            }
        }
        let resolve = || self.uv.lock_resolve(&project.root, &trial.args);
        let mut selected = Self::lock_once(state, resolve()).await?;

        if upgrade && matches!(plan.rewrite, RewriteMode::Auto) {
            // Widen only the candidates uv could not raise to their target because their own declared
            // requirement caps them, then re-resolve. A candidate still short after a no-op widen round
            // is blocked by another package (a real conflict), so widening stops and the diff reports it.
            for _ in 0..plan.changes.len() {
                let after = locked_versions(&selected);
                let mut widened_any = false;
                for change in plan.changes.iter().filter(|change| widenable(change)) {
                    let reached = after.get(&change.package).is_some_and(|current| {
                        version::compare(current, change.to.as_str()).is_ge()
                    });
                    if !reached && let Some(floor) = floors.remove(&change.package.name) {
                        widened_any |= widen_declarations(project, state, floor)?;
                    }
                }
                if !widened_any {
                    break;
                }
                selected = Self::lock_once(state, resolve()).await?;
            }
        }

        trial.verify(before, plan, &selected)?;
        let settled =
            Self::lock_once(state, self.uv.lock_selected(&project.root, &selected)).await?;
        crate::moves::require_same_releases(&selected, &settled)?;
        if !self.uv.verify_check(&project.root).await? {
            return Err(CoreError::UnacceptableResolve(
                "uv lock --check rejected the selected versions under the project's own settings"
                    .into(),
            ));
        }
        Ok(settled)
    }

    /// The held row of a candidate the resolve left short of its target: the project's own
    /// constraint that excludes the target, or the package whose requirement caps it, with the
    /// requirement and the release that lifts it when they can be read.
    /// When nothing attributes the hold the row names the candidate itself and keeps the generic
    /// graph-ceiling message.
    async fn held_row(
        &self,
        lock: &UvLock,
        project: &Project,
        local: &LocalConstraints,
        change: &Change,
    ) -> Skipped {
        let held = change.package.name.as_str();
        let target = change.to.as_str();
        let unattributed = Skipped {
            change: change.clone(),
            reason: SkipReason::GraphCeilingHeld,
            offending: Some(change.package.clone()),
            detail: None,
        };
        let Some(ceiling) = crate::ceiling::attribute(lock, held, target, local, &self.pypi).await
        else {
            return unattributed;
        };
        let lift = crate::ceiling::lift(lock, &ceiling, held, target, &self.pypi).await;
        // The lifting release is the blocker's, so it is dated against the blocker's own cutoff.
        let detail = ceiling.detail(
            held,
            lift.as_ref(),
            cutoff::for_package(project, &ceiling.blocker).as_deref(),
            jiff::Timestamp::now(),
        );
        Skipped {
            reason: ceiling.skip_reason(change.downgrade),
            offending: Some(PackageId::new(
                UV_ID,
                ceiling.blocker,
                Some(PYPI.to_string()),
            )),
            detail: Some(detail),
            ..unattributed
        }
    }

    /// Runs one `uv lock` in the project, which writes `uv.lock` alone, so the lock it leaves is
    /// the only change `state` takes for the apply's own.
    async fn lock_once(
        state: &mut ProjectMutationState,
        command: impl Future<Output = Result<()>>,
    ) -> Result<UvLock> {
        state
            .run_native(&[Utf8Path::new("uv.lock")], command, Result::is_ok)
            .await??;
        mutation_lock(state)
    }

    /// Lands `plan` in `project` from `state`, the prepared `journal`'s state, which it leaves
    /// holding what the apply wrote on every exit: its own `pyproject.toml` rewrites and the
    /// `uv.lock` each `uv lock` wrote.
    async fn apply_from(
        &self,
        project: &Project,
        plan: &Plan,
        state: &mut ProjectMutationState,
    ) -> Result<ApplyReport> {
        let mut report = ApplyReport::default();
        if plan.changes.is_empty() {
            return Ok(report);
        }

        // Partition the plan. A build-backend requirement (`[build-system].requires`) has no `uv.lock`
        // entry, so it is adopted by raising its requirement floor in `pyproject.toml` directly
        // (mirroring Dependabot) — never by a lock move. Everything else goes through the whole-graph
        // lock resolve below. A name that is both a build requirement and a locked package is treated
        // as the locked dependency (matching `manifest_constraints`, which omits it).
        let build_names = crate::build_requires::build_require_names(&project.manifest)?;
        let lock = mutation_lock(state)?;
        let locked_now: std::collections::HashSet<String> = lock
            .packages
            .iter()
            .map(|pkg| crate::native::normalize_name(&pkg.name))
            .collect();
        let is_build_change = |change: &Change| {
            let name = crate::native::normalize_name(&change.package.name);
            build_names.contains(&name) && !locked_now.contains(&name)
        };

        // Adopt each build-backend floor by rewriting its requirement; that rewrite is the whole change
        // (there is no lock to move). A successful raise is `applied`; a no-op floor (already current,
        // or carrying no rewritable specifier) is a benign skip rather than a silent drop.
        for change in plan.changes.iter().filter(|change| is_build_change(change)) {
            if widen_manifest(
                project,
                state,
                Utf8Path::new("pyproject.toml"),
                |manifest| {
                    manifest::widen_build_requirement(
                        manifest,
                        &change.package.name,
                        change.to.as_str(),
                    )
                },
            )? {
                report.applied.push(change.clone());
            } else {
                report.skipped.push(Skipped {
                    change: change.clone(),
                    reason: SkipReason::NotEligible,
                    offending: None,
                    detail: None,
                });
            }
        }

        let lock_changes: Vec<Change> = plan
            .changes
            .iter()
            .filter(|change| !is_build_change(change))
            .cloned()
            .collect();
        if lock_changes.is_empty() {
            // Only build-backend floors moved; there is no lock graph to re-resolve.
            return Ok(report);
        }
        let lock_plan = Plan {
            changes: lock_changes,
            ..plan.clone()
        };

        let before = locked_versions(&lock);
        // A refusal of either resolve reaches the caller, which restores the journal
        // and isolates the candidates uv could not lock.
        let after_lock = self
            .whole_graph_resolve(project, &lock_plan, &lock, state)
            .await?;
        let after = locked_versions(&after_lock);
        let local = LocalConstraints::read(&project.manifest)?;

        for change in &lock_plan.changes {
            if after_lock
                .find(&change.package, change.to.as_str())
                .is_some()
            {
                report.applied.push(change.clone());
            } else {
                // uv could not place this candidate at its target without breaking the lock:
                // the project's own constraint or another package's requirement won.
                // The row names the one that holds it, so it reads "held: pyproject.toml
                // [tool.uv] constraint-dependencies declares …" or "held: conflicts with <pkg>
                // <version>, which requires <requirement>"; absent any attribution it names the
                // candidate itself (the unattributed graph-ceiling message).
                report
                    .skipped
                    .push(self.held_row(&after_lock, project, &local, change).await);
            }
        }

        // The hard requirement: no net version change to *any* package may be omitted. Every moved
        // package the applied rows above do not already report is surfaced as its own collateral
        // applied row: a transitive forced backward to keep the lock consistent, a transitive
        // matured down by `fix`, or a *held* candidate the resolve still floated off its baseline
        // (whose skip row alone would hide that real move).
        let collateral = collateral_changes(&before, &after, &report.applied);
        report.applied.extend(collateral);
        Ok(report)
    }
}

/// Widens every requirement on `change`'s package that excludes its target, in the project's own
/// manifest and in those of its workspace members, and returns whether anything changed.
fn widen_declarations(
    project: &Project,
    state: &mut ProjectMutationState,
    change: &Change,
) -> Result<bool> {
    let manifests: Vec<Utf8PathBuf> = state
        .files()
        .iter()
        .map(|file| file.path().to_owned())
        .filter(|path| path.file_name() == Some("pyproject.toml"))
        .collect();
    let mut widened = false;
    for manifest in manifests {
        widened |= widen_manifest(project, state, &manifest, |manifest| {
            manifest::widen_dependency_constraint(
                manifest,
                &change.package.name,
                change.to.as_str(),
            )
        })?;
    }
    Ok(widened)
}

/// Rewrites the manifest at `path` in `project` with `widen` through `state`, as cooldown's own checked
/// write over the bytes `state` expects there, and returns whether anything changed.
///
/// An absent manifest has nothing to widen.
fn widen_manifest(
    project: &Project,
    state: &mut ProjectMutationState,
    path: &Utf8Path,
    widen: impl FnOnce(&str) -> std::result::Result<Option<String>, toml_edit::TomlError>,
) -> Result<bool> {
    let Some(contents) = state.file(path).and_then(ProjectMutationFile::contents) else {
        return Ok(false);
    };
    let text = std::str::from_utf8(contents)
        .map_err(|err| CoreError::Config(format!("{}: {err}", project.root.join(path))))?;
    let widened = widen(text).map_err(|err| {
        CoreError::Config(format!("{}: invalid TOML: {err}", project.root.join(path)))
    })?;
    let Some(widened) = widened else {
        return Ok(false);
    };
    state.write_owned(path, widened.as_bytes())?;
    Ok(true)
}

/// Directory names the generic preview copy prunes from its selective tree walk.
///
/// Mirrors `SKIP_DIRS` in the application's `project_copy` module: the adapter needs the list to
/// tell which in-tree directory sources the copy would drop, but it cannot import the binary
/// crate that owns the walk. A unit test beside `SKIP_DIRS` pins the two lists equal so they
/// cannot drift apart silently.
pub const PREVIEW_PRUNED_DIRS: &[&str] = &[
    ".venv",
    ".git",
    ".jj",
    ".hg",
    ".svn",
    "__pycache__",
    "node_modules",
    "vendor",
    "testdata",
];

/// Whether the selective preview copy would drop an in-tree directory at `rel`
/// (project-relative): some path component is a pruned directory name, or the path sits under a
/// top-level dot directory (which the walk descends only for explicit config path-prefixes no
/// Python source ever occupies). Erring toward staging is safe — a root the walk would also
/// reproduce is merely copied twice into the same position.
fn preview_copy_prunes(rel: &Utf8Path) -> bool {
    let under_dot_dir = rel
        .components()
        .next()
        .is_some_and(|component| component.as_str().starts_with('.'));
    under_dot_dir
        || rel
            .components()
            .any(|component| PREVIEW_PRUNED_DIRS.contains(&component.as_str()))
}

#[async_trait]
impl ToolWrite for UvTool {
    fn mutation_tool(&self) -> ToolId {
        UV_ID
    }

    fn lock_reporting(&self) -> LockReporting {
        LockReporting::Paired { lock: "uv.lock" }
    }

    fn compare_lock(
        &self,
        _project: &Project,
        before: &FileImages,
        after: &FileImages,
    ) -> Result<LockComparison> {
        // The lock alone records every member, requirement and package each binds, so the
        // manifest captured beside it is evidence for nothing here.
        let lock = Utf8Path::new("uv.lock");
        let (Some(before), Some(after)) = (before.get(lock), after.get(lock)) else {
            return Ok(LockComparison::default());
        };
        // A lock captured absent records no package.
        let parse = |bytes: &Option<Vec<u8>>| match bytes {
            Some(bytes) => std::str::from_utf8(bytes)
                .map_err(|err| CoreError::LockUnreadable(format!("uv.lock: {err}")))
                .and_then(UvLock::parse),
            None => Ok(UvLock::default()),
        };
        crate::moves::compare(&parse(before)?, &parse(after)?)
    }

    /// Only a release from the canonical PyPI index carries an advisory identity, so a namesake
    /// from another index does not count; versions compare under PEP 440, so `1.0` is `1.0.0`.
    fn locks_advisory_release(
        &self,
        image: &FileImages,
        name: &str,
        version: &Version,
    ) -> Option<bool> {
        let bytes = image.get(Utf8Path::new("uv.lock"))?.as_deref()?;
        let lock = UvLock::parse(std::str::from_utf8(bytes).ok()?).ok()?;
        Some(locks_pypi_release(&lock, name, version.as_str()))
    }

    fn supports_transitive_advance(&self) -> bool {
        // `uv lock --upgrade-package name==version` re-pins any locked package, declared or not.
        true
    }

    fn widens_declared_bounds(&self) -> bool {
        // `RewriteMode::Always` widens each candidate's `pyproject.toml` requirement before the
        // resolve.
        true
    }

    async fn external_resolve_roots(&self, project: &Project) -> Result<Vec<Utf8PathBuf>> {
        // `uv lock` regenerates metadata for every local source in the lock — editable installs,
        // directory dependencies, and local archives (`path` sources, a wheel/sdist file) — via
        // the PEP 517 backend or the archive itself. A source outside the project root must
        // therefore be staged into a preview copy at its relative position, or the copy's resolve
        // fails with "Distribution not found" at a path that only exists in the real tree. A
        // `path` archive contributes its file path; the copy stages single-file roots directly.
        // An *in-tree* archive file is surfaced too: the selective preview copy keeps only
        // resolver inputs, and a `.whl`/`.tar.gz` basename matches none of them, so without
        // explicit staging the copy loses the very file the resolver reads. An in-tree
        // *directory* source is surfaced only when the selective copy would drop it — when its
        // project-relative path passes through a pruned directory (`vendor/`, `testdata/`, a
        // top-level dot-dir); anywhere else the copy already reproduces its manifests and
        // sources in place. Best-effort: an unreadable lock or a stale entry pointing at a
        // removed source contributes nothing.
        let Ok(lock) = read_lock(project) else {
            return Ok(Vec::new());
        };
        let Ok(project_root) = std::fs::canonicalize(project.root.as_std_path()) else {
            return Ok(Vec::new());
        };
        let mut roots = std::collections::BTreeSet::new();
        // A plain manifest can end uv's workspace search even when it supplies no settings.
        // Give uv the ancestor files as found. The walk already copies regular project files.
        for dir in project.root.ancestors() {
            for path in [dir.join("uv.toml"), dir.join("pyproject.toml")] {
                if (dir != project.root || path.is_symlink())
                    && path.is_file()
                    && std::fs::File::open(&path).is_ok()
                {
                    roots.insert(path);
                }
            }
        }
        for package in &lock.packages {
            let Some(source) = &package.source else {
                continue;
            };
            for rel in [
                &source.editable,
                &source.directory,
                &source.r#virtual,
                &source.path,
            ] {
                let Some(rel) = rel.as_deref().filter(|rel| !rel.is_empty() && *rel != ".") else {
                    continue;
                };
                let Ok(abs) = std::fs::canonicalize(project.root.join(rel).as_std_path()) else {
                    continue;
                };
                let Ok(abs) = Utf8PathBuf::from_path_buf(abs) else {
                    continue;
                };
                let staged = match abs.strip_prefix(&project_root) {
                    // An out-of-tree source is always staged: the copy has no other way to see it.
                    Err(_) => true,
                    Ok(in_tree) => abs.is_file() || preview_copy_prunes(in_tree),
                };
                if staged {
                    roots.insert(abs);
                }
            }
        }
        Ok(roots.into_iter().collect())
    }

    fn resolve_inputs(&self) -> ResolveInputs {
        // `uv lock` builds local/workspace-member metadata via the PEP 517 backend for a `dynamic`
        // version or `readme`/`license = {file = ...}`, which reads `.py` source (e.g. `_version.py`).
        // The throwaway probe copy must include it; a static-version project ignores the extra files.
        ResolveInputs {
            source_extensions: &["py"],
            ..ResolveInputs::DEFAULT
        }
    }

    async fn mutation_journal(
        &self,
        project: &Project,
        _plan: &Plan,
    ) -> Result<ProjectMutationJournal> {
        // Capture the lock and the manifests: `apply` re-locks (uv.lock) and, when the target falls
        // outside a declared requirement, rewrites it in the manifest that declares it. Capturing a
        // manifest unconditionally is harmless — restore runs only on rollback.
        // Without a readable lock no member is known, and nothing is planned either.
        let manifests = read_lock(project).unwrap_or_default().manifests();
        // A member outside the project's directory is not the project's alone to edit.
        let inside = manifests.into_iter().filter(|manifest| {
            let mut components = manifest.components();
            components.all(|component| matches!(component, Utf8Component::Normal(_)))
        });
        ProjectMutationJournal::capture(
            &project.root,
            std::iter::once(Utf8PathBuf::from("uv.lock")).chain(inside),
        )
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
        // own manifest writes and the lock `uv lock` wrote, never a capture of the disk.
        // A change someone else makes to any other file, or one a failed command leaves, is
        // never taken for cooldown's own, and a rollback refuses to overwrite it.
        // An edit to a file a command writes, made while that command runs, cannot be told apart
        // from the command's write.
        let mut state = journal.state_for(journal)?;
        let report = self.apply_from(project, plan, &mut state).await;
        mutation.finished_attempt(report, &state)
    }

    async fn build(&self, project: &Project) -> Result<VerifyReport> {
        self.uv.sync(&project.root).await
    }

    // uv's native cooldown config is synced repo-scoped (`SyncScope::Repo`), not per-project, so
    // `write_native` stays the default `Unsupported` and the sync writes a single repo-root `uv.toml`
    // via `write_repo_native`.
    // A project's own `[tool.uv]` table is not a sync target because the native reader takes it as
    // policy: a value sync wrote there would feed back as an input, and a written
    // `exclude-newer-package` `false` would become a native `allow` that outlives the cooldown.toml
    // rule it came from.
    // Creating such a table or a per-project `uv.toml` would also shadow the repo `uv.toml` and with
    // it any index or source settings the project inherits.
    // uv reads only the nearest config file, so a project that has its own `[tool.uv]` table ignores
    // the repo `uv.toml` when it settles and checks the lock.

    fn sync_scope(&self) -> SyncScope {
        SyncScope::Repo
    }

    fn native_package_windows(&self) -> bool {
        true
    }

    /// Every package is a `pypi` package to cooldown's policy, whichever index serves it.
    fn policy_registry(&self) -> Option<&'static str> {
        Some(PYPI)
    }

    /// `uv.lock` names a package in PEP 503 normal form: lowercase ASCII letters, digits and `-`.
    fn package_name_char(&self) -> fn(char) -> bool {
        |character| character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
    }

    async fn write_repo_native(
        &self,
        repo_root: &Utf8Path,
        policy: &ResolvedPolicy,
        dry_run: bool,
    ) -> Result<SyncReport> {
        write_uv_toml(repo_root, policy, &UvEnvironment::current(), dry_run)
    }
}

/// The variables that decide whether bare uv applies the `uv.toml` `sync` writes, captured so
/// tests can supply their own.
#[derive(Debug, Default)]
struct UvEnvironment {
    /// `UV_EXCLUDE_NEWER`, which replaces the default cutoff of every config file.
    exclude_newer: Option<String>,
    /// `UV_NO_CONFIG`, which turns config file discovery off when true.
    no_config: Option<String>,
    /// `UV_CONFIG_FILE`, which reads the file it names instead of the discovered ones.
    config_file: Option<String>,
}

impl UvEnvironment {
    /// Captures the environment of the running process.
    fn current() -> Self {
        Self {
            exclude_newer: std::env::var("UV_EXCLUDE_NEWER").ok(),
            no_config: std::env::var("UV_NO_CONFIG").ok(),
            config_file: std::env::var("UV_CONFIG_FILE").ok(),
        }
    }

    /// The warnings for variables that keep bare uv from applying the `synced` uv.toml, whose
    /// default cutoff is `default`, judged at `now`.
    fn warnings(
        &self,
        synced: &Utf8Path,
        default: Option<&str>,
        now: Timestamp,
    ) -> Vec<Diagnostic> {
        let mut warnings = Vec::new();
        if let (Some(value), Some(default)) = (&self.exclude_newer, default) {
            warnings.extend(exclude_newer_warning(value, default, now));
        }
        // uv reads an explicit config file first and considers `UV_NO_CONFIG` only without one.
        if let Some(file) = &self.config_file {
            // uv resolves a relative path against its own working directory, which
            // `UV_WORKING_DIR` or the directory uv runs in decides, so only an absolute path can
            // be shown to name the synced file.
            if !Path::new(file).is_absolute() {
                warnings.push(Diagnostic::new(
                    DiagnosticKind::Config,
                    format!(
                        "UV_CONFIG_FILE = {file:?} is resolved against uv's working directory, so \
                         bare uv runs in this environment may read another file than the uv.toml \
                         sync writes at the repo root"
                    ),
                ));
            } else if !names_file(Path::new(file), synced) {
                warnings.push(Diagnostic::new(
                    DiagnosticKind::Config,
                    format!(
                        "UV_CONFIG_FILE = {file:?} has bare uv runs in this environment read that \
                         file instead of the uv.toml sync writes, so they ignore the cooldown \
                         settings there"
                    ),
                ));
            }
        } else if let Some(value) = &self.no_config
            // uv reads the variable as a clap boolean.
            && ["y", "yes", "t", "true", "on", "1"]
                .iter()
                .any(|truthy| value.eq_ignore_ascii_case(truthy))
        {
            warnings.push(Diagnostic::new(
                DiagnosticKind::Config,
                format!(
                    "UV_NO_CONFIG = {value:?} turns off config discovery, so bare uv runs in this \
                     environment ignore the cooldown settings sync writes to uv.toml"
                ),
            ));
        }
        warnings
    }
}

/// The warning for a `UV_EXCLUDE_NEWER` `value` that replaces the `written` default cutoff,
/// judged at `now`.
///
/// Where both read as a relative span or an RFC 3339 instant, the warning says which way the
/// cutoff moves.
/// Anything else, such as a bare date that uv reads in local time, earns a warning that claims
/// no direction.
fn exclude_newer_warning(value: &str, written: &str, now: Timestamp) -> Option<Diagnostic> {
    let (kind, effect) = match (cutoff_at(value, now), cutoff_at(written, now)) {
        (Some(replaced), Some(synced)) if replaced == synced => return None,
        (Some(replaced), Some(synced)) if replaced > synced => (
            DiagnosticKind::Config,
            " with a later cutoff, so bare uv runs in this environment admit releases younger \
             than the cooldown",
        ),
        (Some(_), Some(_)) => (
            DiagnosticKind::StricterNative,
            " with an earlier cutoff, so bare uv runs in this environment hold back releases \
             cooldown admits",
        ),
        _ => (DiagnosticKind::Config, ""),
    };
    Some(Diagnostic::new(
        kind,
        format!(
            "UV_EXCLUDE_NEWER = {value:?} replaces the exclude-newer = {written:?} sync writes to \
             uv.toml{effect}"
        ),
    ))
}

/// Whether the absolute config `file` that `UV_CONFIG_FILE` names is the `synced` uv.toml.
///
/// Canonical paths see through links, and a file that does not exist yet, as before the first
/// sync writes it, compares as spelled.
fn names_file(file: &Path, synced: &Utf8Path) -> bool {
    match (file.canonicalize(), synced.canonicalize()) {
        (Ok(file), Ok(synced)) => file == synced,
        _ => file == synced.as_std_path(),
    }
}

/// Writes `policy` into the repo root's `uv.toml`, as [`ToolWrite::write_repo_native`] does,
/// warning about the variables in `env` that keep bare uv from applying it.
fn write_uv_toml(
    repo_root: &Utf8Path,
    policy: &ResolvedPolicy,
    env: &UvEnvironment,
    dry_run: bool,
) -> Result<SyncReport> {
    let path = repo_root.join("uv.toml");
    // A `uv.toml` is a flat config file, so the keys are the top-level `exclude-newer` and
    // `exclude-newer-package` — not the `[tool.uv]`-nested form a `pyproject.toml` uses.
    // A `Latest`/zero default excludes nothing, so there is no default cutoff to write; the
    // per-package table is still owned, since a stricter package window needs it all the same.
    let default = policy
        .default_window
        .as_ref()
        .and_then(cooldown_core::window_exclude_newer);
    let package_table = exclude_newer_package_table(&policy.package_windows);
    // A policy that leaves both keys unset gives bare uv nothing to skip.
    let warnings = if default.is_some() || package_table.is_some() {
        env.warnings(&path, default.as_deref(), Timestamp::now())
    } else {
        Vec::new()
    };
    let mut written = match &default {
        Some(value) => {
            cooldown_toml_util::set_toml_string(&path, &["exclude-newer"], value, dry_run)?
        }
        None => false,
    };
    written |= cooldown_toml_util::set_toml_value(
        &path,
        &["exclude-newer-package"],
        package_table,
        dry_run,
    )?;
    if written {
        Ok(SyncReport::Written { path, warnings })
    } else {
        Ok(SyncReport::Unchanged { path, warnings })
    }
}

/// The `exclude-newer-package` inline table for `windows`, or `None` when no package needs an
/// entry, so the key is removed rather than left empty.
///
/// cooldown owns the key outright: the table is rebuilt from the policy on every sync, so an entry
/// whose `cooldown.toml` rule was removed disappears again.
fn exclude_newer_package_table(
    windows: &std::collections::BTreeMap<String, cooldown_core::WindowSpec>,
) -> Option<toml_edit::Value> {
    let cutoffs = package_cutoffs(windows);
    if cutoffs.is_empty() {
        return None;
    }
    let mut table = toml_edit::InlineTable::new();
    for (package, cutoff) in cutoffs {
        table.insert(&package, cutoff.to_toml());
    }
    table.fmt();
    Some(table.into())
}

/// Whether `lock` locks `name` at `version` from the canonical PyPI index.
fn locks_pypi_release(lock: &UvLock, name: &str, version: &str) -> bool {
    let id = PackageId::new(
        UV_ID,
        cooldown_adapter_util::pep503_normalize(name),
        Some(PYPI.to_owned()),
    );
    lock.find(&id, version).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8PathBuf;
    use color_eyre::eyre;
    use cooldown_adapter_util::skipped_on_apply_error;
    use cooldown_core::{ArtifactId, Change, CoreError, FetchContext, RawArtifact, RawRelease};
    use indoc::{formatdoc, indoc, writedoc};
    use jiff::Timestamp;

    /// A uv project whose `uv` is a script that writes `uv.lock` from `locked.toml` and then runs
    /// `meddle.sh` when the test wrote one, standing for someone else editing the project while
    /// uv runs.
    /// The n-th `uv lock`, counting from 1, fails without writing anything when the test wrote a
    /// `lock.<n>.fails`.
    #[cfg(unix)]
    struct ScriptedUv {
        #[expect(dead_code, reason = "dropping the guard deletes the project directory")]
        directory: tempfile::TempDir,
        project: Project,
        tool: UvTool,
    }

    #[cfg(unix)]
    const STARTING_LOCK: &str = indoc! {r#"
        version = 1
        revision = 3

        [[package]]
        name = "httpx"
        version = "0.27.0"
        source = { registry = "https://pypi.org/simple" }
    "#};

    /// A project manifest that declares nothing but the project.
    const DEMO_PROJECT: &str = indoc! {r#"
        [project]
        name = "demo"
        version = "0.1.0"
    "#};

    #[cfg(unix)]
    const MANIFEST: &str = indoc! {r#"
        [project]
        name = "demo"
        version = "0.1.0"
        dependencies = ["httpx>=0.27,<0.28"]
    "#};

    #[cfg(unix)]
    fn scripted_uv() -> eyre::Result<ScriptedUv> {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf())
            .map_err(|path| eyre::eyre!("non-UTF-8 path {}", path.display()))?;
        std::fs::write(root.join("pyproject.toml"), MANIFEST)?;
        std::fs::write(root.join("uv.lock"), STARTING_LOCK)?;
        std::fs::write(
            root.join("locked.toml"),
            STARTING_LOCK.replace("0.27.0", "0.28.1"),
        )?;
        let script = root.join("uv");
        std::fs::write(
            &script,
            indoc! {r#"
                #!/bin/sh
                [ "$1" = lock ] || exit 1
                if [ "$2" = --check ]; then
                    [ -f stale ] || exit 0
                    echo "The lockfile needs to be updated" >&2
                    exit 1
                fi
                run=$(( $(cat locks.count 2>/dev/null || echo 0) + 1 ))
                echo "$run" > locks.count
                echo "$*" >> commands.log
                [ ! -f "lock.$run.fails" ] || exit 1
                cp locked.toml uv.lock
                [ ! -f meddle.sh ] || . ./meddle.sh
            "#},
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let cache = tempfile::tempdir()?;
        let options = cooldown_registry::HttpOptions {
            offline: true,
            ..Default::default()
        };
        let http = SharedHttp::new(cache.path(), options)?;
        let mut tool = UvTool::from_http(http);
        tool.uv = Uv::new(false);
        tool.uv.bin = script.to_string();
        let project = Project::detected(root.clone(), UV_ID, root.join("pyproject.toml"));
        Ok(ScriptedUv {
            directory,
            project,
            tool,
        })
    }

    /// A finished apply with the mutation it applied.
    #[cfg(unix)]
    struct Finished {
        mutation: PreparedMutation,
        report: Result<ApplyReport>,
        postimage: ProjectMutationState,
    }

    /// The finished attempt of applying a move of `httpx` to 0.28.1 under `rewrite`.
    #[cfg(unix)]
    async fn apply_httpx(scripted: &ScriptedUv, rewrite: RewriteMode) -> eyre::Result<Finished> {
        /// An observer that ignores every notification.
        struct Silent;
        impl cooldown_core::ApplyObserver for Silent {}

        let plan = Plan {
            changes: vec![change("httpx", "0.27.0", "0.28.1")],
            rewrite,
            ..Plan::default()
        };
        let mutation = PreparedMutation::prepare(&scripted.tool, &scripted.project, &plan).await?;
        let attempt = scripted
            .tool
            .apply_with_observer(&mutation, &Silent)
            .await?;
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

    /// Every planned change is a target of `uv lock`, a downgrade too, and nothing else may move:
    /// `--upgrade` would move every package of the project.
    #[cfg(unix)]
    #[tokio::test]
    async fn uv_is_asked_to_move_only_the_planned_packages() -> eyre::Result<()> {
        for (to, downgrade) in [("0.28.1", false), ("0.26.0", true)] {
            let mut scripted = scripted_uv()?;
            scripted.project.exclude_newer = Some("7 days".into());
            let root = &scripted.project.root;
            std::fs::write(
                root.join("locked.toml"),
                STARTING_LOCK.replace("0.27.0", to),
            )?;
            let target = Change {
                downgrade,
                ..change("httpx", "0.27.0", to)
            };
            let plan = Plan {
                evaluated_at: Some("2024-06-08T00:00:00Z".parse()?),
                target_cutoffs: vec![cooldown_core::TargetCutoff {
                    package: target.package.clone(),
                    from: target.from.clone(),
                    to: target.to.clone(),
                    cutoff: Some("2024-06-01T00:00:00Z".parse()?),
                }],
                changes: vec![target],
                ..Plan::default()
            };

            let mutation =
                PreparedMutation::prepare(&scripted.tool, &scripted.project, &plan).await?;
            scripted.tool.apply(&mutation).await?;

            assert_eq!(
                std::fs::read_to_string(root.join("commands.log"))?,
                formatdoc! {"
                    lock -P httpx<={to} --exclude-newer 7 days
                    lock -P httpx==={to}
                "}
            );
        }
        Ok(())
    }

    /// Serves PyPI and another index, and answers 404 for every page that is not in `pages`.
    fn serve(pages: Vec<(&'static str, &'static str)>) -> eyre::Result<String> {
        use std::io::{BufRead as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let base = format!("http://{}", listener.local_addr()?);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let request = std::io::BufReader::new(&stream)
                    .lines()
                    .map_while(Result::ok);
                let head: Vec<_> = request.take_while(|line| !line.is_empty()).collect();
                let path = head.first().and_then(|line| line.split(' ').nth(1));
                let page = pages.iter().find(|(page, _)| Some(*page) == path);
                let (status, body) = match (page, path) {
                    (Some((_, body)), _) => ("200 OK", *body),
                    (None, Some(path)) if path.starts_with("/refused/") => ("401 Unauthorized", ""),
                    (None, Some(path)) if path.starts_with("/down/") => ("400 Bad Request", ""),
                    _ => ("404 Not Found", ""),
                };
                let length = body.len();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}"
                );
            }
        });
        Ok(base)
    }

    #[tokio::test]
    async fn only_a_release_that_pypi_does_not_have_is_read_from_its_index() -> eyre::Result<()> {
        let base = serve(vec![
            (
                "/pypi/ferry/json",
                r#"{"releases":{"1.0":[{"filename":"ferry-1.0.zip","upload_time_iso_8601":"2026-01-01T00:00:00Z"}]}}"#,
            ),
            (
                "/simple/ferry/",
                r#"{"files":[
                    {"filename":"ferry-1.0+cpu.zip","upload-time":"2026-01-02T00:00:00Z"},
                    {"filename":"ferry-1.1+cpu.zip","upload-time":"2026-01-03T00:00:00Z"}
                ]}"#,
            ),
            (
                "/pypi/ferry/1.0/json",
                r#"{"urls":[{"filename":"ferry-1.0.zip","upload_time_iso_8601":"2026-01-01T00:00:00Z"}]}"#,
            ),
            (
                "/simple/own/",
                r#"{"files":[
                    {"filename":"own-0.9.zip","upload-time":"2026-01-02T00:00:00Z"},
                    {"filename":"own-1.0.zip"}
                ]}"#,
            ),
            ("/login/ferry/", "<html>Please sign in</html>"),
            ("/login/own/", "<html>Please sign in</html>"),
        ])?;
        let ask = async |index: &str, name, locked| -> eyre::Result<_> {
            let cache = tempfile::tempdir()?;
            let http = SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default())?;
            let mut tool = UvTool::from_http(http);
            tool.pypi.base.clone_from(&base);
            let index = format!("{base}/{index}");
            let dep = Dependency {
                package: PackageId::new(UV_ID, name, None).with_index(Some(&index)),
                advisory_identity: None,
                current: Version::new(locked),
                current_quality: ReleaseQuality::Stable,
                direct: true,
                artifacts: Vec::new(),
                graph_floor: None,
                graph_ceiling: None,
                declared_bound: None,
                members: Vec::new(),
                pinned: false,
                hold_edges: Vec::new(),
            };
            let root = Utf8PathBuf::try_from(cache.path().to_path_buf())?;
            let project = Project::detected(root.clone(), UV_ID, root.join("pyproject.toml"));
            let fetch = FetchContext {
                project: &project,
                artifacts: ArtifactScope::All,
                batch: None,
            };
            let candidates = cooldown_core::CandidateScope::AllowCrossMajor;
            let versions = tool
                .releases(&dep, &fetch, candidates)
                .await
                .map(|releases| {
                    let versions = releases.iter().map(|release| release.version.to_string());
                    versions.collect::<Vec<_>>()
                });
            let warned = !tool.release_warnings().is_empty();
            tool.index_gaps.lock().clear();
            let dated = tool
                .locked_release(&dep, &fetch)
                .await?
                .published_at
                .is_some();
            // An unknown age is never silent either.
            assert_eq!(dated, tool.release_warnings().is_empty());
            Ok((versions, dated, warned))
        };

        // PyPI has the locked release, so the index is not asked, whatever it would say.
        for index in ["simple", "login"] {
            let (versions, dated, warned) = ask(index, "ferry", "1.0").await?;
            assert_eq!(versions?, ["1.0"]);
            assert!(dated && !warned);
        }
        // PyPI has no CPU build.
        let (versions, dated, warned) = ask("simple", "ferry", "1.0+cpu").await?;
        assert_eq!(versions?, ["1.0+cpu", "1.1+cpu"]);
        assert!(dated && !warned);
        // The index cannot be read, so PyPI's answer stands and the package is named.
        let (versions, dated, warned) = ask("login", "ferry", "1.0+cpu").await?;
        assert_eq!(versions?, ["1.0"]);
        assert!(!dated && warned);
        // PyPI does not know the package, and its index dates only an old release.
        let (versions, dated, warned) = ask("simple", "own", "1.0").await?;
        assert_eq!(versions?, ["0.9", "1.0"]);
        assert!(!dated && warned);
        // Nobody tells cooldown the releases of a private package behind a login.
        for index in ["login", "refused"] {
            let (versions, dated, warned) = ask(index, "own", "1.0").await?;
            assert_eq!(versions?, Vec::<String>::new());
            assert!(!dated && warned);
        }
        // An index that is down says nothing about them.
        let (versions, ..) = ask("down", "own", "1.0").await?;
        std::assert_matches!(versions, Err(CoreError::Transient(_)));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_overshoot_needs_no_widening_and_does_not_count_as_the_target() -> eyre::Result<()> {
        let scripted = scripted_uv()?;
        let root = &scripted.project.root;
        let manifest = MANIFEST.replace(",<0.28", "");
        std::fs::write(&scripted.project.manifest, &manifest)?;
        std::fs::write(
            root.join("locked.toml"),
            STARTING_LOCK.replace("0.27.0", "0.29.0"),
        )?;
        let attempt = apply_httpx(&scripted, RewriteMode::Auto).await?;
        assert_eq!(
            std::fs::read_to_string(&scripted.project.manifest)?,
            manifest
        );
        assert_eq!(attempt.report?.skipped.len(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_shared_requirement_admits_both_planned_builds() -> eyre::Result<()> {
        let scripted = scripted_uv()?;
        let root = &scripted.project.root;
        let lock = |cpu, public| {
            formatdoc! {r#"
                version = 1
                [[package]]
                name = "httpx"
                version = "{cpu}"
                source = {{ registry = "https://wheels.example/simple" }}
                [[package]]
                name = "httpx"
                version = "{public}"
                source = {{ registry = "https://pypi.org/simple" }}
            "#}
        };
        std::fs::write(root.join("uv.lock"), lock("0.27.0+cpu", "0.27.0"))?;
        std::fs::write(root.join("locked.toml"), lock("0.28.0+cpu", "0.29.0"))?;
        let mut cpu = change("httpx", "0.27.0+cpu", "0.28.0+cpu");
        cpu.package = cpu
            .package
            .with_index(Some("https://wheels.example/simple"));
        let plan = Plan {
            changes: vec![cpu, change("httpx", "0.27.0", "0.29.0")],
            rewrite: RewriteMode::Always,
            ..Plan::default()
        };
        let mutation = PreparedMutation::prepare(&scripted.tool, &scripted.project, &plan).await?;
        scripted.tool.apply(&mutation).await?;
        assert_eq!(
            std::fs::read_to_string(&scripted.project.manifest)?,
            MANIFEST.replace(">=0.27,<0.28", ">=0.28.0")
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_partial_or_shared_marker_cannot_pin_either_copy() -> eyre::Result<()> {
        let scripted = scripted_uv()?;
        let root = &scripted.project.root;
        let mut selected = UvLock::parse(STARTING_LOCK)?;
        let marker = "python_full_version < '3.11'".to_string();
        let other = "python_full_version >= '3.11'".to_string();
        selected.resolution.forks = vec![marker.clone(), other.clone()];
        let mut second = selected.packages[0].clone();
        second.version = Some("0.28.1".into());
        selected.packages[0].resolution_markers.push(marker.clone());
        selected.packages.push(second);
        for markers in [vec![], vec![marker], vec![other]] {
            selected.packages[1].resolution_markers = markers;
            scripted.tool.uv.lock_selected(root, &selected).await?;
        }
        assert_eq!(
            std::fs::read_to_string(root.join("commands.log"))?,
            indoc! {"
            lock
            lock
            lock -P httpx===0.27.0; python_full_version < '3.11' -P httpx===0.28.1; python_full_version >= '3.11'
        "}
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_changed_release_or_a_stale_final_lock_rolls_back_both_files() -> eyre::Result<()> {
        for (file, contents, reason) in [
            (
                "meddle.sh",
                r#"if [ "$run" = 2 ]; then sed 's/0.28.1/0.28.0/' locked.toml > uv.lock; fi"#,
                "changed the selected releases",
            ),
            ("stale", "", "uv lock --check rejected"),
        ] {
            let scripted = scripted_uv()?;
            let root = &scripted.project.root;
            std::fs::write(root.join(file), contents)?;
            let Finished {
                mutation,
                report,
                postimage,
            } = apply_httpx(&scripted, RewriteMode::Always).await?;
            assert!(
                matches!(report, Err(CoreError::UnacceptableResolve(ref detail)) if detail.contains(reason)),
                "{report:?}"
            );
            assert_ne!(
                std::fs::read_to_string(root.join("pyproject.toml"))?,
                MANIFEST
            );
            assert_ne!(
                std::fs::read_to_string(root.join("uv.lock"))?,
                STARTING_LOCK
            );
            mutation.journal().restore_if_unchanged(&postimage)?;
            assert_eq!(
                std::fs::read_to_string(root.join("pyproject.toml"))?,
                MANIFEST
            );
            assert_eq!(
                std::fs::read_to_string(root.join("uv.lock"))?,
                STARTING_LOCK
            );
        }
        Ok(())
    }

    const UNDATED_LOCK: &str = indoc! {r#"
        version = 1
        revision = 3
        resolution-markers = ["sys_platform == 'linux'", "sys_platform != 'linux'"]
        [[package]]
        name = "dated"
        version = "1"
        source = { registry = "https://pypi.org/simple" }
        wheels = [
            { url = "https://x/dated-1-py3-none-any.whl", upload-time = "2024-01-01T00:00:00Z" },
            { url = "https://x/dated-1-py2-none-any.whl" },
        ]
        [[package]]
        name = "ferry"
        version = "1"
        source = { registry = "https://quay.example/simple" }
        resolution-markers = ["sys_platform == 'linux'"]
        wheels = [{ url = "https://x/ferry-1-py3-none-any.whl" }]
        [[package]]
        name = "ferry"
        version = "2"
        source = { registry = "https://quay.example/simple" }
        resolution-markers = ["sys_platform != 'linux'"]
        wheels = [{ url = "https://x/ferry-2-py3-none-any.whl" }]
        [[package]]
        name = "forked"
        version = "1"
        source = { registry = "https://quay.example/simple" }
        wheels = [{ url = "https://x/forked-1-py3-none-any.whl" }]
        [[package]]
        name = "forked"
        version = "2"
        source = { registry = "https://quay.example/simple" }
        wheels = [{ url = "https://x/forked-2-py3-none-any.whl" }]
        [[package]]
        name = "folder"
        version = "1"
        source = { registry = "../wheels" }
        wheels = [{ path = "folder-1-py3-none-any.whl" }]
        [[package]]
        name = "lantern"
        version = "1"
        source = { registry = "https://quay.example/simple" }
        sdist = { url = "https://x/lantern-1.tar.gz" }
    "#};

    fn undated_trial_plan() -> Plan {
        let mut target = change("lantern", "1", "3");
        target.package = target
            .package
            .with_index(Some("https://quay.example/simple"));
        Plan {
            changes: vec![target],
            ..Plan::default()
        }
    }

    fn undated_trial(cutoff: Option<&str>, lock: &str, plan: &Plan) -> eyre::Result<Trial> {
        let mut project = Project::detected(".".into(), UV_ID, "pyproject.toml".into());
        project.exclude_newer = cutoff.map(str::to_owned);
        Ok(Trial::new(&project, &UvLock::parse(lock)?, plan))
    }

    /// A package without upload times resolves without a cutoff: up to the target if the plan moves
    /// it, and otherwise at exactly the locked version of each copy.
    #[test]
    fn a_package_without_upload_times_is_bounded_instead_of_cut_off() -> eyre::Result<()> {
        let mut plan = undated_trial_plan();

        // Nothing tells the copies of `forked` apart, so no pin could replace its cutoff.
        let dated = undated_trial(Some("7 days"), UNDATED_LOCK, &plan)?;
        assert_eq!(
            dated.undated.iter().collect::<Vec<_>>(),
            ["ferry", "lantern"]
        );
        assert_eq!(
            dated.args,
            [
                "-P",
                "lantern<=3",
                "-P",
                "ferry===1; sys_platform == 'linux'",
                "-P",
                "ferry===2; sys_platform != 'linux'",
                "--exclude-newer",
                "7 days",
                "--exclude-newer-package",
                "ferry=false",
                "--exclude-newer-package",
                "lantern=false",
            ]
        );

        // The policy itself switched this cutoff off.
        plan.target_cutoffs = vec![cooldown_core::TargetCutoff {
            package: plan.changes[0].package.clone(),
            from: plan.changes[0].from.clone(),
            to: plan.changes[0].to.clone(),
            cutoff: None,
        }];
        plan.evaluated_at = Some(Timestamp::UNIX_EPOCH);
        let exempt = undated_trial(Some("7 days"), UNDATED_LOCK, &plan)?;
        assert_eq!(exempt.undated.iter().collect::<Vec<_>>(), ["ferry"]);
        assert_eq!(exempt.args, dated.args);

        // An older lock can miss upload times, and without a cutoff nothing is missing.
        let older = UNDATED_LOCK.replace("revision = 3", "revision = 2");
        assert!(
            undated_trial(Some("7 days"), &older, &plan)?
                .undated
                .is_empty()
        );
        assert!(undated_trial(None, UNDATED_LOCK, &plan)?.undated.is_empty());
        Ok(())
    }

    /// uv may land the target of a package whose cutoff the trial switched off, and nothing else that
    /// the lock did not have.
    #[test]
    fn a_trial_takes_no_undated_release_that_uv_chose() -> eyre::Result<()> {
        let plan = undated_trial_plan();
        let trial = undated_trial(Some("7 days"), UNDATED_LOCK, &plan)?;
        let before = UvLock::parse(UNDATED_LOCK)?;
        let after = |version: &str| {
            let locked = "name = \"lantern\"\nversion = \"1\"";
            let moved = format!("name = \"lantern\"\nversion = \"{version}\"");
            UvLock::parse(&UNDATED_LOCK.replace(locked, &moved))
        };
        for (version, accepted) in [("1", true), ("3", true), ("2", false), ("1+quay", false)] {
            let verdict = trial.verify(&before, &plan, &after(version)?);
            assert_eq!(verdict.is_ok(), accepted, "{version}: {verdict:?}");
        }
        // A date lets the graph check judge the release.
        let mut after = after("2")?;
        for package in &mut after.packages {
            for file in package.sdist.iter_mut().chain(&mut package.wheels) {
                file.upload_time = Some("2024-01-01T00:00:00Z".into());
            }
        }
        trial.verify(&before, &plan, &after)?;
        Ok(())
    }

    #[test]
    fn copies_from_two_indexes_have_a_bound_each() -> eyre::Result<()> {
        let mut lock = UvLock::parse(indoc! {r#"
            version = 1
            [[package]]
            name = "ferry"
            version = "1+cpu"
            source = { registry = "https://wheels.example/simple" }
            resolution-markers = ["sys_platform == 'linux'"]
            [[package]]
            name = "ferry"
            version = "1"
            source = { registry = "https://pypi.org/simple" }
            resolution-markers = ["sys_platform != 'linux'"]
        "#})?;
        let mut cpu = change("ferry", "1+cpu", "2+cpu");
        cpu.package = lock.packages[0].registry_id();
        let other = change("ferry", "1", "3");
        let bounds = |changes: &[Change]| upgrade_bounds(&lock, changes);
        assert_eq!(
            bounds(&[cpu.clone(), other.clone()]),
            [
                "-P",
                "ferry<=3; sys_platform != 'linux'",
                "-P",
                "ferry<=2; sys_platform == 'linux'",
            ]
        );
        // The copy that stays has a bound too, since uv frees both.
        assert_eq!(
            bounds(std::slice::from_ref(&cpu)),
            [
                "-P",
                "ferry<=1; sys_platform != 'linux'",
                "-P",
                "ferry<=2; sys_platform == 'linux'",
            ]
        );
        // Copies under conflicting extras can have the same marker.
        lock.packages[1].resolution_markers = lock.packages[0].resolution_markers.clone();
        assert_eq!(
            upgrade_bounds(&lock, std::slice::from_ref(&other)),
            ["-P", "ferry<=3"]
        );
        lock.packages[0].version = Some("2+cpu".to_owned());
        assert!(lock.find(&cpu.package, "2+cpu").is_some());
        assert!(lock.find(&other.package, "2+cpu").is_none());
        assert_eq!(locked_versions(&lock).len(), 2);
        Ok(())
    }

    /// uv has one bound for all forks of a package, so a fork that moves leaves room for the one
    /// that stays, and a fork that moves down does not.
    #[test]
    fn one_bound_admits_every_fork_of_a_package() -> eyre::Result<()> {
        let lock = UvLock::parse(indoc! {r#"
            version = 1

            [[package]]
            name = "numpy"
            version = "1.26.3"

            [[package]]
            name = "numpy"
            version = "2.2.3"
        "#})?;
        let lower = change("numpy", "1.26.3", "1.26.4");
        assert_eq!(
            upgrade_bounds(&lock, std::slice::from_ref(&lower)),
            ["-P", "numpy<=2.2.3"]
        );
        let raised = [lower.clone(), change("numpy", "2.2.3", "2.3.0")];
        assert_eq!(upgrade_bounds(&lock, &raised), ["-P", "numpy<=2.3.0"]);
        let lowered = [lower, change("numpy", "2.2.3", "2.1.0")];
        assert_eq!(upgrade_bounds(&lock, &lowered), ["-P", "numpy<=2.1.0"]);
        Ok(())
    }

    /// The widened `pyproject.toml` and the lock `uv lock` wrote are the apply's own: the state it
    /// hands back expects both, so a rollback against it puts the preimage back.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_apply_owns_its_widen_and_the_lock_uv_wrote() -> eyre::Result<()> {
        let scripted = scripted_uv()?;
        let root = &scripted.project.root;

        let Finished {
            mutation,
            report,
            postimage,
        } = apply_httpx(&scripted, RewriteMode::Always).await?;

        report?;
        let expected = |path: &str| {
            postimage
                .file(Utf8Path::new(path))
                .and_then(ProjectMutationFile::contents)
                .map(<[u8]>::to_vec)
        };
        let widened = MANIFEST.replace("httpx>=0.27,<0.28", "httpx>=0.28.1");
        assert_eq!(expected("pyproject.toml"), Some(widened.into_bytes()));
        assert_eq!(
            expected("uv.lock"),
            Some(STARTING_LOCK.replace("0.27.0", "0.28.1").into_bytes())
        );
        mutation.journal().restore_if_unchanged(&postimage)?;
        assert_eq!(
            std::fs::read_to_string(root.join("pyproject.toml"))?,
            MANIFEST
        );
        assert_eq!(
            std::fs::read_to_string(root.join("uv.lock"))?,
            STARTING_LOCK
        );
        Ok(())
    }

    /// A relock that fails cleanly after an accepted first lock leaves the state holding that
    /// lock and the widen between them, so a rollback takes both back as cooldown's own.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_clean_relock_failure_keeps_the_first_lock_owned() -> eyre::Result<()> {
        let scripted = scripted_uv()?;
        let root = &scripted.project.root;
        // The first lock stays under the declared cap, so the apply widens and relocks, and
        // the relock fails.
        let capped = STARTING_LOCK.replace("0.27.0", "0.27.2");
        std::fs::write(root.join("locked.toml"), &capped)?;
        std::fs::write(root.join("lock.2.fails"), "")?;

        let Finished {
            mutation,
            report,
            postimage,
        } = apply_httpx(&scripted, RewriteMode::Auto).await?;

        std::assert_matches!(report, Err(CoreError::Tool { .. }));
        assert_eq!(std::fs::read_to_string(root.join("locks.count"))?, "2\n");
        let expected = |path: &str| {
            postimage
                .file(Utf8Path::new(path))
                .and_then(ProjectMutationFile::contents)
                .map(<[u8]>::to_vec)
        };
        assert_eq!(expected("uv.lock"), Some(capped.into_bytes()));
        let widened = MANIFEST.replace("httpx>=0.27,<0.28", "httpx>=0.28.1");
        assert_eq!(expected("pyproject.toml"), Some(widened.into_bytes()));
        mutation.journal().restore_if_unchanged(&postimage)?;
        assert_eq!(
            std::fs::read_to_string(root.join("pyproject.toml"))?,
            MANIFEST
        );
        assert_eq!(
            std::fs::read_to_string(root.join("uv.lock"))?,
            STARTING_LOCK
        );
        Ok(())
    }

    /// `uv lock` writes `uv.lock` alone, so a `pyproject.toml` someone edits while it runs stops
    /// the apply with a conflict, and a rollback against the state it hands back refuses to write
    /// over the edit.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_manifest_edit_during_uv_lock_is_never_adopted_by_the_apply() -> eyre::Result<()> {
        let scripted = scripted_uv()?;
        let root = &scripted.project.root;
        std::fs::write(
            root.join("meddle.sh"),
            "printf '# edited elsewhere\\n' >> pyproject.toml\n",
        )?;

        let Finished {
            mutation,
            report,
            postimage,
        } = apply_httpx(&scripted, RewriteMode::Auto).await?;

        std::assert_matches!(report, Err(CoreError::LockConflict(_)));
        std::assert_matches!(
            mutation.journal().restore_if_unchanged(&postimage),
            Err(CoreError::LockConflict(_))
        );
        assert_eq!(
            std::fs::read_to_string(root.join("pyproject.toml"))?,
            format!("{MANIFEST}# edited elsewhere\n")
        );
        Ok(())
    }

    /// Only the canonical PyPI index's release of a name counts, so a namesake from a private
    /// index at the same version cannot stand in for it, and versions match under PEP 440.
    #[test]
    fn a_pypi_release_is_locked_only_from_the_pypi_index() -> eyre::Result<()> {
        let lock = |index: &str, version: &str| {
            UvLock::parse(&formatdoc! {r#"
                version = 1
                revision = 3

                [[package]]
                name = "requests"
                version = "{version}"
                source = {{ registry = "{index}" }}
            "#})
        };
        let (public, private) = (
            "https://pypi.org/simple",
            "https://pypi.corp.example/simple",
        );

        // The public release, spelled alike or as PEP 440 equal
        assert!(locks_pypi_release(&lock(public, "2.0")?, "Requests", "2.0"));
        assert!(locks_pypi_release(
            &lock(public, "2.0")?,
            "requests",
            "2.0.0"
        ));

        // A private namesake, or another version
        assert!(!locks_pypi_release(
            &lock(private, "2.0")?,
            "requests",
            "2.0"
        ));
        assert!(!locks_pypi_release(
            &lock(public, "2.1")?,
            "requests",
            "2.0"
        ));
        Ok(())
    }

    #[test]
    fn advisory_ecosystem_matches_osv() {
        let cache = tempfile::tempdir().expect("cache");
        let tool = UvTool::from_http(
            SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default()).expect("http"),
        );
        assert_eq!(tool.capabilities().advisory_ecosystem, Some("PyPI"));
    }

    fn lock_with(packages: &[(&str, &str)]) -> UvLock {
        use std::fmt::Write as _;
        let mut content = String::from(indoc! {"
            version = 1
            revision = 3
        "});
        for (name, version) in packages {
            writedoc! {content, r#"

                [[package]]
                name = "{name}"
                version = "{version}"
                source = {{ registry = "https://pypi.org/simple" }}
            "#}
            .expect("writing to a String never fails");
        }
        UvLock::parse(&content).expect("lock parses")
    }

    fn change(name: &str, from: &str, to: &str) -> Change {
        Change {
            package: PackageId::new(UV_ID, name.to_string(), Some(PYPI.to_string())),
            from: Version::new(from.to_string()),
            to: Version::new(to.to_string()),
            kind: cooldown_core::UpdateKind::Minor,
            downgrade: false,
            direct: true,
            members: Vec::new(),
        }
    }

    /// A workspace can have a member outside its directory, whose manifest is left alone.
    #[tokio::test]
    async fn a_member_outside_the_project_is_not_captured() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().join("project"))
            .map_err(|path| eyre::eyre!("non-UTF-8 path {}", path.display()))?;
        std::fs::create_dir(&root)?;
        std::fs::write(root.join("pyproject.toml"), DEMO_PROJECT)?;
        std::fs::write(
            root.join("uv.lock"),
            indoc! {r#"
                version = 1

                [manifest]
                members = ["sibling"]

                [[package]]
                name = "sibling"
                version = "0.1.0"
                source = { virtual = "../sibling" }
            "#},
        )?;
        let cache = tempfile::tempdir()?;
        let http = cooldown_registry::HttpOptions::default();
        let tool = UvTool::from_http(cooldown_registry::SharedHttp::new(cache.path(), http)?);
        let project = Project::detected(root.clone(), UV_ID, root.join("pyproject.toml"));

        let journal = tool.mutation_journal(&project, &Plan::default()).await?;
        let files = journal.files().iter().map(ProjectMutationFile::path);
        assert_eq!(files.collect::<Vec<_>>(), ["uv.lock", "pyproject.toml"]);
        Ok(())
    }

    /// A lock is parsed once for all packages of a batch, since parsing it for each would cost the
    /// square of their number.
    #[tokio::test]
    async fn the_fetches_of_one_batch_share_one_read_of_the_lock() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("non-UTF-8 path {}", path.display()))?;
        std::fs::write(root.join("pyproject.toml"), DEMO_PROJECT)?;
        std::fs::write(
            root.join("uv.lock"),
            indoc! {r#"
                version = 1
                revision = 3

                [[package]]
                name = "idna"
                version = "3.4"
                source = { registry = "https://pypi.org/simple" }
                wheels = [{ url = "https://x/idna-3.4-py3-none-any.whl", upload-time = "2022-09-14T00:00:00Z" }]

                [[package]]
                name = "six"
                version = "1.16.0"
                source = { registry = "https://pypi.org/simple" }
                wheels = [{ url = "https://x/six-1.16.0-py3-none-any.whl", upload-time = "2021-05-05T00:00:00Z" }]
            "#},
        )?;
        let cache = tempfile::tempdir()?;
        let tool = UvTool::from_http(cooldown_registry::SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        let project = Project::detected(root.clone(), UV_ID, root.join("pyproject.toml"));
        let deps = tool.dependencies(&project, DepScope::Graph).await?;
        let [idna, six] = deps.as_slice() else {
            eyre::bail!("expected two packages, got {deps:?}");
        };
        let batch = cooldown_core::FetchBatch::default();
        let fetch = FetchContext {
            project: &project,
            artifacts: ArtifactScope::Environment,
            batch: Some(&batch),
        };

        let dated = |release: Release| release.published_at.map(|time| time.to_string());
        let first = tool.locked_release(idna, &fetch).await?;
        assert_eq!(dated(first).as_deref(), Some("2022-09-14T00:00:00Z"));
        std::fs::remove_file(root.join("uv.lock"))?;
        let second = tool.locked_release(six, &fetch).await?;
        assert_eq!(dated(second).as_deref(), Some("2021-05-05T00:00:00Z"));
        Ok(())
    }

    #[test]
    fn collateral_change_surfaces_a_forced_non_candidate_downgrade() {
        // Raising `huggingface-hub` forces `typer` from 0.26.7 down to 0.25.1 as a consistency move.
        // No applied row reports `typer`, so the diff must surface it as its own collateral row — the
        // silent, unreported drift earlier per-candidate designs allowed.
        let before = locked_versions(&lock_with(&[
            ("huggingface-hub", "1.16.1"),
            ("typer", "0.26.7"),
        ]));
        let after = locked_versions(&lock_with(&[
            ("huggingface-hub", "1.18.0"),
            ("typer", "0.25.1"),
        ]));
        let applied = [change("huggingface-hub", "1.16.1", "1.18.0")];
        let collateral = collateral_changes(&before, &after, &applied);
        assert_eq!(collateral.len(), 1);
        let typer = &collateral[0];
        assert_eq!(typer.package.name, "typer");
        assert_eq!(typer.from.as_str(), "0.26.7");
        assert_eq!(typer.to.as_str(), "0.25.1");
        assert!(
            typer.downgrade,
            "a forced regression is reported as a downgrade"
        );
    }

    #[test]
    fn collateral_change_excludes_applied_and_unchanged_packages() {
        // `a`'s move is already told by its applied row (no duplicate), `b` is unchanged (no row at
        // all), and `c` is an unplanned forward move (a real collateral change). Only `c` is surfaced.
        let before = locked_versions(&lock_with(&[
            ("a", "2.0.0"),
            ("b", "2.0.0"),
            ("c", "1.0.0"),
        ]));
        let after = locked_versions(&lock_with(&[
            ("a", "1.0.0"),
            ("b", "2.0.0"),
            ("c", "1.5.0"),
        ]));
        let applied = [change("a", "2.0.0", "1.0.0")];
        let collateral = collateral_changes(&before, &after, &applied);
        assert_eq!(collateral.len(), 1);
        assert_eq!(collateral[0].package.name, "c");
        assert!(!collateral[0].downgrade);
    }

    #[test]
    fn collateral_changes_surface_a_held_candidates_real_movement() {
        // A held planned candidate has no applied row, yet the resolve still floated it off its
        // baseline. That net move must surface as a collateral row beside the held skip instead of
        // being silently dropped behind the planned name.
        let before = locked_versions(&lock_with(&[("referencing", "0.36.1")]));
        let after = locked_versions(&lock_with(&[("referencing", "0.36.4")]));
        let collateral = collateral_changes(&before, &after, &[]);
        assert_eq!(collateral.len(), 1);
        assert_eq!(collateral[0].package.name, "referencing");
        assert_eq!(collateral[0].from.as_str(), "0.36.1");
        assert_eq!(collateral[0].to.as_str(), "0.36.4");

        // The same movement surfaces when the applied row claims a *different* landing spot (a
        // directionally-"reached" overshoot the executor re-verifies into a skip): only the row
        // matching the real move suppresses the collateral duplicate.
        let overshoot = [change("referencing", "0.36.1", "0.36.2")];
        assert_eq!(collateral_changes(&before, &after, &overshoot).len(), 1);
        let exact = [change("referencing", "0.36.1", "0.36.4")];
        assert_eq!(collateral_changes(&before, &after, &exact), []);
    }

    #[test]
    fn apply_spawn_failure_is_not_downgraded_to_skip() {
        let change = Change {
            package: PackageId::new(UV_ID, "requests", Some(PYPI.to_string())),
            from: Version::new("2.34.1"),
            to: Version::new("2.34.2"),
            kind: cooldown_core::UpdateKind::Patch,
            downgrade: false,
            direct: true,
            members: Vec::new(),
        };
        let err = CoreError::ToolSpawn {
            tool: "uv".into(),
            detail: "spawn failed".into(),
        };

        let result = skipped_on_apply_error(&change, err);
        std::assert_matches!(result, Err(CoreError::ToolSpawn { .. }));
    }

    /// A release is found under the version's own spelling, so a floor such as `>=61` is known and
    /// can rise.
    #[test]
    fn a_release_takes_the_spelling_of_the_equal_current_version() {
        let project = Project::detected("app".into(), UV_ID, "app/pyproject.toml".into());
        let dep = Dependency {
            package: PackageId::new(UV_ID, "setuptools", Some(PYPI.to_string())),
            advisory_identity: None,
            current: Version::new("61"),
            current_quality: ReleaseQuality::Stable,
            direct: true,
            artifacts: Vec::new(),
            graph_floor: None,
            graph_ceiling: None,
            declared_bound: None,
            members: Vec::new(),
            pinned: false,
            hold_edges: Vec::new(),
        };
        let fetch = FetchContext {
            project: &project,
            artifacts: ArtifactScope::All,
            batch: None,
        };
        let raw = ["60.10.0", "61.0.0", "61.1"].map(|version| RawRelease {
            version: Version::new(version),
            published_at: None,
            yanked: false,
            artifacts: Vec::new(),
        });
        let releases = build_releases("61", raw.to_vec(), &dep, &fetch);
        let versions: Vec<&str> = releases
            .iter()
            .map(|release| release.version.as_str())
            .collect();
        assert_eq!(versions, ["60.10.0", "61", "61.1"]);
    }

    #[test]
    fn build_releases_respects_environment_artifact_scope() {
        let project = Project {
            root: Utf8PathBuf::from("."),
            kind: UV_ID,
            manifest: Utf8PathBuf::from("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let dep = Dependency {
            package: PackageId::new(UV_ID, "requests", Some(PYPI.to_string())),
            advisory_identity: Some("requests".to_string()),
            current: Version::new("2.32.0"),
            current_quality: ReleaseQuality::Stable,
            direct: true,
            artifacts: vec![ArtifactId("wheel:py3-none-any".into())],
            graph_floor: None,
            graph_ceiling: None,
            declared_bound: None,
            members: Vec::new(),
            pinned: false,
            hold_edges: Vec::new(),
        };
        let raw = vec![RawRelease {
            version: Version::new("2.32.1"),
            published_at: Some("2026-06-05T00:00:00Z".parse::<Timestamp>().unwrap()),
            yanked: false,
            artifacts: vec![
                RawArtifact {
                    id: ArtifactId("wheel:py3-none-any".into()),
                    published_at: Some("2026-06-01T00:00:00Z".parse::<Timestamp>().unwrap()),
                    markers: Vec::new(),
                },
                RawArtifact {
                    id: ArtifactId("sdist".into()),
                    published_at: Some("2026-06-05T00:00:00Z".parse::<Timestamp>().unwrap()),
                    markers: Vec::new(),
                },
            ],
        }];

        let env_fetch = FetchContext {
            project: &project,
            artifacts: ArtifactScope::Environment,
            batch: None,
        };
        let all_fetch = FetchContext {
            project: &project,
            artifacts: ArtifactScope::All,
            batch: None,
        };

        let env_releases = build_releases(dep.current.as_str(), raw.clone(), &dep, &env_fetch);
        let all_releases = build_releases(dep.current.as_str(), raw, &dep, &all_fetch);

        assert_eq!(
            env_releases[0].published_at.unwrap().to_string(),
            "2026-06-01T00:00:00Z"
        );
        assert_eq!(
            all_releases[0].published_at.unwrap().to_string(),
            "2026-06-05T00:00:00Z"
        );
    }

    /// Regression for pymupdf 2.0, which raised its stable-ABI floor from cp310 to cp311.
    ///
    /// The lock at 1.28.2 records only `cp310-abi3-*` wheels, so no candidate wheel matches a
    /// locked identity.
    /// Every candidate must still be dated from its own files instead of coming out undated, which
    /// would report it as `unknown_age` and keep `upgrade` from ever adopting it.
    #[test]
    fn build_releases_dates_candidates_whose_wheel_tags_changed() {
        let lock = UvLock::parse(indoc! {r#"
            [[package]]
            name = "pymupdf"
            version = "1.28.2"
            source = { registry = "https://pypi.org/simple" }
            sdist = { url = "https://x/pymupdf-1.28.2.tar.gz", upload-time = "2026-06-01T00:00:00Z" }
            wheels = [
                { url = "https://x/pymupdf-1.28.2-cp310-abi3-manylinux_2_28_x86_64.whl", upload-time = "2026-06-01T00:00:00Z" },
                { url = "https://x/pymupdf-1.28.2-cp310-abi3-macosx_11_0_arm64.whl", upload-time = "2026-06-01T00:00:00Z" },
                { url = "https://x/pymupdf-1.28.2-cp310-abi3-win_amd64.whl", upload-time = "2026-06-01T00:00:00Z" },
            ]
        "#})
        .unwrap();
        let project = Project {
            root: Utf8PathBuf::from("."),
            kind: UV_ID,
            manifest: Utf8PathBuf::from("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let dep = Dependency {
            package: PackageId::new(UV_ID, "pymupdf", Some(PYPI.to_string())),
            advisory_identity: Some("pymupdf".to_string()),
            current: Version::new("1.28.2"),
            current_quality: ReleaseQuality::Stable,
            direct: true,
            artifacts: lock
                .find(&PackageId::new(UV_ID, "pymupdf", None), "1.28.2")
                .unwrap()
                .artifact_ids(),
            graph_floor: None,
            graph_ceiling: None,
            declared_bound: None,
            members: Vec::new(),
            pinned: false,
            hold_edges: Vec::new(),
        };
        let candidate = |version: &str, uploaded: &str| {
            let files = [
                format!("pymupdf-{version}-cp311-abi3-manylinux_2_28_x86_64.whl"),
                format!("pymupdf-{version}-cp311-abi3-macosx_11_0_arm64.whl"),
                format!("pymupdf-{version}-cp311-abi3-win_amd64.whl"),
                format!("pymupdf-{version}.tar.gz"),
            ];
            RawRelease {
                version: Version::new(version),
                published_at: None,
                yanked: false,
                artifacts: files
                    .iter()
                    .map(|filename| RawArtifact {
                        id: crate::artifact::artifact_id_from_filename(filename),
                        published_at: Some(uploaded.parse::<Timestamp>().unwrap()),
                        markers: Vec::new(),
                    })
                    .collect(),
            }
        };
        let raw = vec![
            candidate("2.0", "2026-10-19T00:00:00Z"),
            candidate("2.1", "2026-11-02T00:00:00Z"),
        ];
        let fetch = FetchContext {
            project: &project,
            artifacts: ArtifactScope::Environment,
            batch: None,
        };

        let releases = build_releases(dep.current.as_str(), raw, &dep, &fetch);

        // Both candidates carry their own upload times, which the cooldown window then judges.
        assert_eq!(
            releases
                .iter()
                .map(|release| (
                    release.version.as_str(),
                    release.published_at.map(|time| time.to_string())
                ))
                .collect::<Vec<_>>(),
            vec![
                ("2.0", Some("2026-10-19T00:00:00Z".to_string())),
                ("2.1", Some("2026-11-02T00:00:00Z".to_string())),
            ]
        );
    }

    #[tokio::test]
    async fn dependencies_attribute_only_direct_declarations_to_project_member() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
        let manifest = root.join("pyproject.toml");
        std::fs::write(&manifest, DEMO_PROJECT).expect("write manifest");
        let lock = indoc! {r#"
            version = 1
            revision = 3

            [[package]]
            name = "demo"
            version = "0.1.0"
            source = { virtual = "." }
            dependencies = [{ name = "requests" }]

            [[package]]
            name = "requests"
            version = "2.34.2"
            source = { registry = "https://pypi.org/simple" }
            dependencies = [{ name = "idna" }]

            [[package]]
            name = "idna"
            version = "3.10"
            source = { registry = "https://pypi.org/simple" }
        "#};
        std::fs::write(root.join("uv.lock"), lock).expect("write lock");
        let cache_dir = tempfile::tempdir().expect("cache tempdir");
        let tool = UvTool::from_http(
            cooldown_registry::SharedHttp::new(
                cache_dir.path(),
                cooldown_registry::HttpOptions::default(),
            )
            .expect("http"),
        );
        let project = Project {
            root: root.clone(),
            kind: UV_ID,
            manifest,
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let graph = tool
            .dependencies(&project, DepScope::Graph)
            .await
            .expect("deps");
        let direct = graph
            .iter()
            .find(|dep| dep.package.name == "requests")
            .expect("direct dep");
        assert_eq!(
            direct
                .members
                .iter()
                .map(|member| (member.name.as_str(), member.path.as_str()))
                .collect::<Vec<_>>(),
            vec![("demo", ".")]
        );

        let transitive = graph
            .iter()
            .find(|dep| dep.package.name == "idna")
            .expect("transitive dep");
        assert!(!transitive.direct);
        assert!(
            transitive.members.is_empty(),
            "transitive dependencies are not declared by the project member"
        );
    }

    /// uv replaces every declared requirement on an overridden package, so the project's own
    /// exact pin, its explicit upper bound, and a workspace requirer's exact pin no longer hold
    /// it; a marker-gated override replaces them as well.
    #[tokio::test]
    async fn an_override_vetoes_the_declared_pins_and_bounds_it_replaces() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
        let manifest = root.join("pyproject.toml");
        std::fs::write(
            &manifest,
            indoc! {r#"
                [project]
                name = "demo"
                version = "0.1.0"
                dependencies = ["idna==3.10", "certifi<2025", "charset-normalizer==3.4.1", "lib"]

                [tool.uv]
                override-dependencies = [
                    "idna>=3.7",
                    "certifi>=2024; python_version < '3.11'",
                    "urllib3>=2",
                ]
            "#},
        )
        .expect("write manifest");
        let lock = indoc! {r#"
            version = 1
            revision = 3

            [[package]]
            name = "demo"
            version = "0.1.0"
            source = { virtual = "." }
            dependencies = [
                { name = "certifi" },
                { name = "charset-normalizer" },
                { name = "idna" },
                { name = "lib" },
            ]

            [package.metadata]
            requires-dist = [
                { name = "certifi", specifier = "<2025" },
                { name = "charset-normalizer", specifier = "==3.4.1" },
                { name = "idna", specifier = "==3.10" },
                { name = "lib", editable = "libs/lib" },
            ]

            [[package]]
            name = "lib"
            version = "0.1.0"
            source = { editable = "libs/lib" }
            dependencies = [{ name = "urllib3" }]

            [package.metadata]
            requires-dist = [{ name = "urllib3", specifier = "==2.2.3" }]

            [[package]]
            name = "certifi"
            version = "2024.8.30"
            source = { registry = "https://pypi.org/simple" }

            [[package]]
            name = "charset-normalizer"
            version = "3.4.1"
            source = { registry = "https://pypi.org/simple" }

            [[package]]
            name = "idna"
            version = "3.10"
            source = { registry = "https://pypi.org/simple" }

            [[package]]
            name = "urllib3"
            version = "2.2.3"
            source = { registry = "https://pypi.org/simple" }
        "#};
        std::fs::write(root.join("uv.lock"), lock).expect("write lock");
        let project = Project {
            root: root.clone(),
            kind: UV_ID,
            manifest,
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let graph = uv_tool()
            .dependencies(&project, DepScope::Graph)
            .await
            .expect("deps");
        let dep = |name: &str| {
            graph
                .iter()
                .find(|dep| dep.package.name == name)
                .unwrap_or_else(|| panic!("{name} is in the graph"))
        };
        // The overridden exact pin, upper bound, and requirer pin are all gone.
        assert!(!dep("idna").pinned);
        assert_eq!(dep("certifi").declared_bound, None);
        assert_eq!(dep("urllib3").graph_ceiling, None);
        // The pin nothing overrides still holds.
        assert!(dep("charset-normalizer").pinned);
    }

    /// A private-index package sharing a public PyPI package's name must not inherit the public
    /// package's advisories (or their shortened security windows): only a pin the lock proves
    /// came from pypi.org carries an advisory identity.
    #[tokio::test]
    async fn advisory_identity_requires_the_canonical_pypi_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
        let manifest = root.join("pyproject.toml");
        std::fs::write(&manifest, DEMO_PROJECT).expect("write manifest");
        let lock = indoc! {r#"
            version = 1
            revision = 3

            [[package]]
            name = "Requests"
            version = "2.34.2"
            source = { registry = "https://pypi.org/simple/" }

            [[package]]
            name = "internal-utils"
            version = "2.0.0"
            source = { registry = "https://pypi.corp.example/simple" }
        "#};
        std::fs::write(root.join("uv.lock"), lock).expect("write lock");
        let cache_dir = tempfile::tempdir().expect("cache tempdir");
        let tool = UvTool::from_http(
            cooldown_registry::SharedHttp::new(
                cache_dir.path(),
                cooldown_registry::HttpOptions::default(),
            )
            .expect("http"),
        );
        let project = Project {
            root: root.clone(),
            kind: UV_ID,
            manifest,
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let graph = tool
            .dependencies(&project, DepScope::Graph)
            .await
            .expect("deps");
        let identity = |name: &str| {
            graph
                .iter()
                .find(|dep| dep.package.name == name)
                .expect("dep")
                .advisory_identity
                .clone()
        };
        assert_eq!(
            identity("Requests").as_deref(),
            Some("requests"),
            "canonical index (trailing slash tolerated), PEP 503-normalized identity"
        );
        assert_eq!(
            identity("internal-utils"),
            None,
            "a private index proves nothing about the public namesake"
        );

        // The manifest's own `[tool.uv]` index keys veto even the lock-proven pins: the lock's
        // URLs predate the manifest change, and the resolve a shortened window triggers honors
        // the manifest.
        std::fs::write(
            &project.manifest,
            indoc! {r#"
                [project]
                name = "demo"
                version = "0.1.0"

                [tool.uv]
                index-url = "https://pypi.corp.example/simple"
            "#},
        )
        .expect("write manifest");
        let graph = tool
            .dependencies(&project, DepScope::Graph)
            .await
            .expect("deps");
        assert!(
            graph.iter().all(|dep| dep.advisory_identity.is_none()),
            "a manifest index override withholds every identity"
        );
        std::fs::write(&project.manifest, DEMO_PROJECT).expect("restore manifest");

        // A project `uv.toml` routing resolution through another index vetoes the same way.
        std::fs::write(
            root.join("uv.toml"),
            "index-url = \"https://pypi.corp.example/simple\"\n",
        )
        .expect("write uv.toml");
        let graph = tool
            .dependencies(&project, DepScope::Graph)
            .await
            .expect("deps");
        assert!(
            graph.iter().all(|dep| dep.advisory_identity.is_none()),
            "ambient index routing withholds every identity"
        );
    }

    /// uv discovers `uv.toml` in the nearest parent directory too, so an ancestor's index
    /// routing governs a project that has none of its own — and must veto its identities.
    #[tokio::test]
    async fn an_ancestor_uv_toml_index_override_withholds_identity() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outer = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
        std::fs::write(
            outer.join("uv.toml"),
            "index-url = \"https://pypi.corp.example/simple\"\n",
        )
        .expect("write ancestor uv.toml");
        let root = outer.join("proj");
        std::fs::create_dir(&root).expect("mkdir");
        let manifest = root.join("pyproject.toml");
        std::fs::write(&manifest, DEMO_PROJECT).expect("write manifest");
        std::fs::write(
            root.join("uv.lock"),
            indoc! {r#"
                version = 1
                revision = 3

                [[package]]
                name = "requests"
                version = "2.34.2"
                source = { registry = "https://pypi.org/simple" }
            "#},
        )
        .expect("write lock");
        let cache_dir = tempfile::tempdir().expect("cache tempdir");
        let tool = UvTool::from_http(
            cooldown_registry::SharedHttp::new(
                cache_dir.path(),
                cooldown_registry::HttpOptions::default(),
            )
            .expect("http"),
        );
        let project = Project {
            root,
            kind: UV_ID,
            manifest,
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let graph = tool
            .dependencies(&project, DepScope::Graph)
            .await
            .expect("deps");
        assert!(
            graph.iter().all(|dep| dep.advisory_identity.is_none()),
            "the ancestor's routing governs this project"
        );
    }

    /// uv's config discovery skips a `pyproject.toml` without a `[tool.uv]` table and keeps
    /// searching upward — so with the project manifest silent, an ancestor manifest's
    /// `[tool.uv]` index keys govern the future resolve, and the lock's PyPI URLs prove
    /// nothing about it.
    #[tokio::test]
    async fn an_ancestor_pyproject_tool_uv_index_withholds_identity() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outer = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
        std::fs::write(
            outer.join("pyproject.toml"),
            indoc! {r#"
                [tool.uv]
                index-url = "https://pypi.corp.example/simple"
            "#},
        )
        .expect("write ancestor pyproject.toml");
        let root = outer.join("proj");
        std::fs::create_dir(&root).expect("mkdir");
        let manifest = root.join("pyproject.toml");
        std::fs::write(&manifest, DEMO_PROJECT).expect("write manifest");
        std::fs::write(
            root.join("uv.lock"),
            indoc! {r#"
                version = 1
                revision = 3

                [[package]]
                name = "requests"
                version = "2.34.2"
                source = { registry = "https://pypi.org/simple" }
            "#},
        )
        .expect("write lock");
        let cache_dir = tempfile::tempdir().expect("cache tempdir");
        let tool = UvTool::from_http(
            cooldown_registry::SharedHttp::new(
                cache_dir.path(),
                cooldown_registry::HttpOptions::default(),
            )
            .expect("http"),
        );
        let project = Project {
            root,
            kind: UV_ID,
            manifest,
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let graph = tool
            .dependencies(&project, DepScope::Graph)
            .await
            .expect("deps");
        assert!(
            graph.iter().all(|dep| dep.advisory_identity.is_none()),
            "the ancestor manifest's [tool.uv] routing governs this project"
        );
    }

    #[tokio::test]
    async fn mutation_journal_restore_removes_lock_created_after_capture() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        let manifest = root.join("pyproject.toml");
        std::fs::write(&manifest, DEMO_PROJECT)?;
        let cache_dir = tempfile::tempdir()?;
        let eco = UvTool::from_http(cooldown_registry::SharedHttp::new(
            cache_dir.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        let project = Project {
            root: root.clone(),
            kind: UV_ID,
            manifest,
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let journal = eco.mutation_journal(&project, &Plan::default()).await?;
        let lock = root.join("uv.lock");
        std::fs::write(&lock, "generated")?;

        journal.restore()?;
        assert!(!lock.exists());
        Ok(())
    }

    fn uv_tool() -> UvTool {
        let cache_dir = tempfile::tempdir().expect("cache tempdir");
        let tool = UvTool::from_http(
            cooldown_registry::SharedHttp::new(
                cache_dir.path(),
                cooldown_registry::HttpOptions::default(),
            )
            .expect("http"),
        );
        // Keep the cache dir alive for the duration of the tool by leaking it: tests are short-lived
        // and this avoids a dangling temp path while the tool holds the HTTP client.
        std::mem::forget(cache_dir);
        tool
    }

    #[tokio::test]
    async fn write_repo_native_writes_flat_exclude_newer_once_and_is_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
        let tool = uv_tool();
        assert_eq!(tool.sync_scope(), SyncScope::Repo);
        assert!(tool.native_package_windows());

        let policy = ResolvedPolicy {
            admission_bound: None,
            admitted_versions: Some(Vec::new()),
            default_window: Some(cooldown_core::WindowSpec::MinAge(
                jiff::SignedDuration::from_hours(24 * 14),
            )),
            exempt_packages: Vec::new(),
            withheld_exemptions: Vec::new(),
            package_windows: std::collections::BTreeMap::new(),
        };
        let uv_toml = root.join("uv.toml");

        let first = tool
            .write_repo_native(&root, &policy, false)
            .await
            .expect("write");
        std::assert_matches!(first, SyncReport::Written { .. });
        // The flat top-level key is written into the repo-root uv.toml, not the [tool.uv] nested form.
        let written = std::fs::read_to_string(&uv_toml).expect("read uv.toml");
        assert!(
            written.contains(r#"exclude-newer = "14 days""#),
            "unexpected uv.toml contents: {written}"
        );
        assert!(!written.contains("[tool.uv]"));

        // A second run with the same policy is a no-op.
        let second = tool
            .write_repo_native(&root, &policy, false)
            .await
            .expect("write");
        std::assert_matches!(second, SyncReport::Unchanged { .. });
    }

    #[tokio::test]
    async fn write_repo_native_reports_unchanged_for_latest_window() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
        let tool = uv_tool();
        let policy = ResolvedPolicy {
            admission_bound: None,
            admitted_versions: Some(Vec::new()),
            default_window: Some(cooldown_core::WindowSpec::Latest),
            exempt_packages: Vec::new(),
            withheld_exemptions: Vec::new(),
            package_windows: std::collections::BTreeMap::new(),
        };

        let report = tool
            .write_repo_native(&root, &policy, false)
            .await
            .expect("write");
        std::assert_matches!(report, SyncReport::Unchanged { .. });
        // A `Latest` window excludes nothing, so no uv.toml is created.
        assert!(!root.join("uv.toml").exists());
    }

    /// `sync` carries package-level windows into `exclude-newer-package` beside the default and
    /// owns the key: a changed policy rewrites the table and a removed exemption disappears.
    #[tokio::test]
    async fn write_repo_native_owns_the_exclude_newer_package_table() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        let uv_toml = root.join("uv.toml");
        // A hand-written comment and an unrelated uv setting must survive every rewrite.
        std::fs::write(
            &uv_toml,
            indoc! {"
            # repo uv config
            native-tls = true
        "},
        )?;
        let tool = uv_tool();
        let days = |count: i64| {
            cooldown_core::WindowSpec::MinAge(jiff::SignedDuration::from_hours(24 * count))
        };
        let policy = |packages: &[(&str, cooldown_core::WindowSpec)]| ResolvedPolicy {
            admission_bound: None,
            admitted_versions: Some(Vec::new()),
            default_window: Some(days(14)),
            exempt_packages: Vec::new(),
            withheld_exemptions: Vec::new(),
            package_windows: packages
                .iter()
                .map(|(name, window)| ((*name).to_string(), window.clone()))
                .collect(),
        };

        // A `0d` exemption is `false`, so the package leaves the default window entirely, and a
        // name uv cannot key is left out.
        let exempt = policy(&[("onnxruntime", days(0)), ("@scope/pkg", days(0))]);
        let report = tool.write_repo_native(&root, &exempt, false).await?;
        std::assert_matches!(report, SyncReport::Written { .. });
        assert_eq!(
            std::fs::read_to_string(&uv_toml)?,
            indoc! {r#"
                # repo uv config
                native-tls = true
                exclude-newer = "14 days"
                exclude-newer-package = { onnxruntime = false }
            "#}
        );
        let again = tool.write_repo_native(&root, &exempt, false).await?;
        std::assert_matches!(again, SyncReport::Unchanged { .. });

        // A dry run of a changed policy reports the write without performing it.
        let stricter = policy(&[("numpy", days(30)), ("onnxruntime", days(0))]);
        let dry = tool.write_repo_native(&root, &stricter, true).await?;
        std::assert_matches!(dry, SyncReport::Written { .. });
        assert!(!std::fs::read_to_string(&uv_toml)?.contains("numpy"));

        // A stricter package window is a relative span, like the default.
        tool.write_repo_native(&root, &stricter, false).await?;
        assert!(
            std::fs::read_to_string(&uv_toml)?
                .contains(r#"exclude-newer-package = { numpy = "30 days", onnxruntime = false }"#)
        );

        // Removing every package rule removes the key again.
        let removed = tool.write_repo_native(&root, &policy(&[]), false).await?;
        std::assert_matches!(removed, SyncReport::Written { .. });
        assert_eq!(
            std::fs::read_to_string(&uv_toml)?,
            indoc! {r#"
                # repo uv config
                native-tls = true
                exclude-newer = "14 days"
            "#}
        );
        Ok(())
    }

    /// With no default window there is no default cutoff to write, but a stricter package window
    /// still reaches the table.
    #[tokio::test]
    async fn write_repo_native_writes_package_windows_under_a_latest_default() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        let policy = ResolvedPolicy {
            admission_bound: None,
            admitted_versions: Some(Vec::new()),
            default_window: Some(cooldown_core::WindowSpec::Latest),
            exempt_packages: Vec::new(),
            withheld_exemptions: Vec::new(),
            package_windows: [(
                "numpy".to_string(),
                cooldown_core::WindowSpec::MinAge(jiff::SignedDuration::from_hours(24 * 30)),
            )]
            .into(),
        };

        let report = uv_tool().write_repo_native(&root, &policy, false).await?;

        std::assert_matches!(report, SyncReport::Written { .. });
        assert_eq!(
            std::fs::read_to_string(root.join("uv.toml"))?,
            "exclude-newer-package = { numpy = \"30 days\" }\n"
        );
        Ok(())
    }

    /// Each variable that keeps bare uv from applying the written uv.toml earns one warning:
    /// a `UV_EXCLUDE_NEWER` that reads as a span or an instant says which way it moves the
    /// cutoff, and an explicit `UV_CONFIG_FILE` decides alone over `UV_NO_CONFIG`, silent only
    /// when an absolute path names the synced file.
    #[test]
    fn write_uv_toml_warns_about_variables_that_override_it() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        let policy = ResolvedPolicy {
            admission_bound: None,
            admitted_versions: Some(Vec::new()),
            default_window: Some(cooldown_core::WindowSpec::MinAge(
                jiff::SignedDuration::from_hours(24 * 7),
            )),
            exempt_packages: Vec::new(),
            withheld_exemptions: Vec::new(),
            package_windows: std::collections::BTreeMap::new(),
        };
        let warned = |env: UvEnvironment| -> eyre::Result<Vec<(DiagnosticKind, String)>> {
            match write_uv_toml(&root, &policy, &env, true)? {
                SyncReport::Written { warnings, .. } => Ok(warnings
                    .into_iter()
                    .map(|warning| (warning.kind, warning.message))
                    .collect()),
                other => Err(eyre::eyre!("unexpected sync report {other:?}")),
            }
        };
        let exclude_newer = |value: &str| UvEnvironment {
            exclude_newer: Some(value.to_string()),
            ..UvEnvironment::default()
        };

        // Cutoffs compared by meaning against the written "7 days"
        for (value, expected) in [
            ("1 day", Some(DiagnosticKind::Config)),
            ("30 days", Some(DiagnosticKind::StricterNative)),
            ("2000-01-01T00:00:00Z", Some(DiagnosticKind::StricterNative)),
            ("P7D", None),
            ("P7DT0.5S", Some(DiagnosticKind::Config)),
            ("7d 500ms", Some(DiagnosticKind::Config)),
        ] {
            let kinds: Vec<DiagnosticKind> = warned(exclude_newer(value))?
                .into_iter()
                .map(|(kind, _)| kind)
                .collect();
            assert_eq!(kinds, Vec::from_iter(expected), "{value}");
        }
        // A bare date claims no direction.
        let bare_date = warned(exclude_newer("2026-01-01"))?;
        assert_eq!(bare_date.len(), 1);
        assert!(
            bare_date[0].1.ends_with("sync writes to uv.toml"),
            "{bare_date:?}"
        );

        // Config file selection
        let config_file = |file: &str, no_config: &str| UvEnvironment {
            config_file: Some(file.to_string()),
            no_config: Some(no_config.to_string()),
            ..UvEnvironment::default()
        };
        assert_eq!(
            warned(config_file(root.join("uv.toml").as_str(), "true"))?,
            []
        );
        for file in ["uv.toml", root.join("other.toml").as_str()] {
            let other = warned(config_file(file, "true"))?;
            assert_eq!(other.len(), 1, "{other:?}");
            assert!(other[0].1.starts_with("UV_CONFIG_FILE"), "{other:?}");
        }
        let no_config = |value: &str| UvEnvironment {
            no_config: Some(value.to_string()),
            ..UvEnvironment::default()
        };
        assert_eq!(warned(no_config("TRUE"))?.len(), 1);
        assert_eq!(warned(no_config("off"))?, []);
        Ok(())
    }

    /// Out-of-tree local sources become external roots: editable/directory dependencies and
    /// `path` archives outside the project must be staged into a preview copy, while the project
    /// root itself, in-tree directory sources the selective tree copy reproduces in place, and
    /// stale entries pointing at removed paths contribute nothing.
    #[tokio::test]
    async fn external_resolve_roots_read_out_of_tree_local_sources_from_the_lock() {
        let base = tempfile::tempdir().expect("tempdir");
        let base_path = base.path();
        std::fs::create_dir_all(base_path.join("project/sub")).expect("mkdir");
        std::fs::create_dir_all(base_path.join("pkgs/lib")).expect("mkdir");
        std::fs::create_dir_all(base_path.join("pkgs/data")).expect("mkdir");
        std::fs::create_dir_all(base_path.join("vendor")).expect("mkdir");
        std::fs::write(base_path.join("vendor/pkg-1.0.tar.gz"), "archive").expect("write");
        let root = Utf8PathBuf::from_path_buf(base_path.join("project")).expect("utf8 path");
        std::fs::write(root.join("pyproject.toml"), "[project]").expect("write");
        let lock = indoc! {r#"
            version = 1
            revision = 3

            [[package]]
            name = "self"
            version = "0.1.0"
            source = { editable = "." }

            [[package]]
            name = "lib"
            version = "0.1.0"
            source = { editable = "../pkgs/lib" }

            [[package]]
            name = "data"
            version = "0.1.0"
            source = { directory = "../pkgs/data" }

            [[package]]
            name = "vendored"
            version = "1.0.0"
            source = { path = "../vendor/pkg-1.0.tar.gz" }

            [[package]]
            name = "inner"
            version = "0.1.0"
            source = { editable = "sub" }

            [[package]]
            name = "stale"
            version = "0.1.0"
            source = { editable = "../missing" }
        "#};
        std::fs::write(root.join("uv.lock"), lock).expect("write lock");
        let project = Project {
            root: root.clone(),
            kind: UV_ID,
            manifest: root.join("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let roots = uv_tool()
            .external_resolve_roots(&project)
            .await
            .expect("resolve roots");

        let canonical = |rel: &str| {
            Utf8PathBuf::from_path_buf(
                std::fs::canonicalize(base_path.join(rel)).expect("canonicalize fixture path"),
            )
            .expect("utf8 path")
        };
        assert_eq!(
            roots,
            vec![
                canonical("pkgs/data"),
                canonical("pkgs/lib"),
                canonical("vendor/pkg-1.0.tar.gz"),
            ],
            "out-of-tree editable/directory/path sources, sorted; the project itself, unpruned \
             in-tree directory sources, and stale entries contribute nothing"
        );
    }

    /// An in-tree directory source under a pruned location is surfaced: the selective preview
    /// copy never descends into `vendor/` (or a top-level dot-dir), so without staging the copy
    /// loses the member's manifest and the resolve fails with "Distribution not found". A
    /// directory source anywhere else stays out — the copy reproduces it in place.
    #[tokio::test]
    async fn external_resolve_roots_include_in_tree_directory_sources_the_copy_prunes() {
        let base = tempfile::tempdir().expect("tempdir");
        let base_path = base.path();
        std::fs::create_dir_all(base_path.join("project/vendor/mylib")).expect("mkdir");
        std::fs::create_dir_all(base_path.join("project/.deps/hidden")).expect("mkdir");
        std::fs::create_dir_all(base_path.join("project/sub")).expect("mkdir");
        let root = Utf8PathBuf::from_path_buf(base_path.join("project")).expect("utf8 path");
        std::fs::write(root.join("pyproject.toml"), "[project]").expect("write");
        let lock = indoc! {r#"
            version = 1
            revision = 3

            [[package]]
            name = "self"
            version = "0.1.0"
            source = { editable = "." }

            [[package]]
            name = "mylib"
            version = "0.1.0"
            source = { directory = "vendor/mylib" }

            [[package]]
            name = "hidden"
            version = "0.1.0"
            source = { editable = ".deps/hidden" }

            [[package]]
            name = "inner"
            version = "0.1.0"
            source = { editable = "sub" }
        "#};
        std::fs::write(root.join("uv.lock"), lock).expect("write lock");
        let project = Project {
            root: root.clone(),
            kind: UV_ID,
            manifest: root.join("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let roots = uv_tool()
            .external_resolve_roots(&project)
            .await
            .expect("resolve roots");

        let canonical = |rel: &str| {
            Utf8PathBuf::from_path_buf(
                std::fs::canonicalize(base_path.join("project").join(rel))
                    .expect("canonicalize fixture path"),
            )
            .expect("utf8 path")
        };
        assert_eq!(
            roots,
            vec![canonical(".deps/hidden"), canonical("vendor/mylib")],
            "directory sources the copy prunes (vendor/, a top-level dot-dir) are staged; an \
             unpruned in-tree directory contributes nothing"
        );
    }

    /// An in-tree `path` archive is surfaced even though it lives under the project root: the
    /// selective preview copy keeps only resolver inputs, and a `.tar.gz`/`.whl` basename matches
    /// none of them, so the file must be staged explicitly for the copy's resolve to read it.
    #[tokio::test]
    async fn external_resolve_roots_include_in_tree_archive_files() {
        let base = tempfile::tempdir().expect("tempdir");
        let base_path = base.path();
        std::fs::create_dir_all(base_path.join("project/wheels")).expect("mkdir");
        let root = Utf8PathBuf::from_path_buf(base_path.join("project")).expect("utf8 path");
        std::fs::write(root.join("pyproject.toml"), "[project]").expect("write");
        std::fs::write(root.join("wheels/pkg-2.0.tar.gz"), "archive").expect("write");
        let lock = indoc! {r#"
            version = 1
            revision = 3

            [[package]]
            name = "self"
            version = "0.1.0"
            source = { editable = "." }

            [[package]]
            name = "vendored"
            version = "2.0.0"
            source = { path = "wheels/pkg-2.0.tar.gz" }
        "#};
        std::fs::write(root.join("uv.lock"), lock).expect("write lock");
        let project = Project {
            root: root.clone(),
            kind: UV_ID,
            manifest: root.join("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let roots = uv_tool()
            .external_resolve_roots(&project)
            .await
            .expect("resolve roots");

        let archive = Utf8PathBuf::from_path_buf(
            std::fs::canonicalize(root.join("wheels/pkg-2.0.tar.gz").as_std_path())
                .expect("canonicalize fixture path"),
        )
        .expect("utf8 path");
        assert_eq!(
            roots,
            vec![archive],
            "the in-tree archive file is staged; the project root itself is not"
        );
    }

    /// An in-tree symlink to an out-of-tree directory canonicalizes to its target: the target is
    /// what must be staged, and the copy layer recreates the in-tree link on top of it so the
    /// lock's relative reference still resolves.
    #[cfg(unix)]
    #[tokio::test]
    async fn external_resolve_roots_canonicalize_an_in_tree_symlink_source() {
        let base = tempfile::tempdir().expect("tempdir");
        let base_path = base.path();
        std::fs::create_dir_all(base_path.join("project/libs")).expect("mkdir");
        std::fs::create_dir_all(base_path.join("shared/lib")).expect("mkdir");
        std::os::unix::fs::symlink(
            base_path.join("shared/lib"),
            base_path.join("project/libs/shared"),
        )
        .expect("symlink");
        let root = Utf8PathBuf::from_path_buf(base_path.join("project")).expect("utf8 path");
        std::fs::write(root.join("pyproject.toml"), "[project]").expect("write");
        let lock = indoc! {r#"
            version = 1
            revision = 3

            [[package]]
            name = "shared"
            version = "0.1.0"
            source = { editable = "libs/shared" }
        "#};
        std::fs::write(root.join("uv.lock"), lock).expect("write lock");
        let project = Project {
            root: root.clone(),
            kind: UV_ID,
            manifest: root.join("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let roots = uv_tool()
            .external_resolve_roots(&project)
            .await
            .expect("resolve roots");

        let target = Utf8PathBuf::from_path_buf(
            std::fs::canonicalize(base_path.join("shared/lib")).expect("canonicalize fixture path"),
        )
        .expect("utf8 path");
        assert_eq!(
            roots,
            vec![target],
            "the canonical out-of-tree target is the staged root"
        );
    }
}
