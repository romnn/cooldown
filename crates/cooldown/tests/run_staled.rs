//! Locks a mutating run stales itself, driven through the public [`Workspace`] API with a fake
//! tool whose projects resolve against each other's manifests: an apply in one project (or, for
//! the ping-pong case, any read of one) marks another project's lock stale, as a rewrite of the
//! root's `[workspace.dependencies]` stales a cargo-fuzz crate that path-depends on a member.
//!
//! The refresh-reporting scenarios give the locks more packages through a [`LockScript`].
//! Each project's lock is a JSON map from package name to version in its `lock` file, which the
//! fake writes through the run's checked state and pairs by name, as a writer that pairs its lock
//! does.

use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use color_eyre::eyre;
use cooldown::app::{AdapterSet, Baseline, Exit, ProjectCtx, RunOpts, UpgradeRow, Workspace};
use cooldown_core::config::builtin_default_layer;
use cooldown_core::{
    AdvisoryFetch, AdvisoryMode, AdvisoryPolicy, AdvisorySeverity, AdvisorySource,
    AdvisorySourceId, Capabilities, CoreError, DepScope, Dependency, Diagnostic, DiagnosticKind,
    LockComparison, LockMove, LockRelease, LockReporting, LockStatus, LockVerifyReport, MajorKey,
    MemberRef, NativePolicyLayer, Origin, PackageAdvisories, PackageId, PolicyLayer, PolicyStack,
    Project, ProjectMarker, ProjectMutationState, RawAdvisory, Release, ReleaseOrder,
    ReleaseQuality, ToolId, ToolRead, ToolWrite, UpdateKind, Version,
};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, Mutex};

const FAKE: ToolId = ToolId("fake");

/// Each project's lock file, relative to its root.
const LOCK: &str = "lock";

/// How one project's work stales another project's lock.
enum Staling {
    /// Nothing the run does stales a lock.
    Never,
    /// An apply in the first project stales the second's lock.
    OnApply {
        applied_in: Utf8PathBuf,
        stales: Utf8PathBuf,
    },
    /// Every graph read of a project stales every other project's lock, so each project's pass
    /// stales the other and the run can never settle.
    EveryRead,
    /// An apply in the first project leaves the second's lock unresolvable rather than stale, and
    /// rewrites `input`, the shared manifest the second's lock resolves against, when
    /// `writes_input` says so.
    ConflictOnApply {
        applied_in: Utf8PathBuf,
        conflicts: Utf8PathBuf,
        input: Utf8PathBuf,
        writes_input: bool,
    },
}

/// What an observed lock answers for the pins another project would lock.
type Verdict = fn(&BTreeMap<String, String>) -> cooldown_core::Result<Option<CoreError>>;

struct ObservedFake(Verdict);

#[async_trait]
impl cooldown_core::ObservedLock for ObservedFake {
    async fn refusal(
        &self,
        _root: &Utf8Path,
        tree: &Utf8Path,
    ) -> cooldown_core::Result<Option<CoreError>> {
        self.0(&lock_of(tree)?)
    }
}

/// One locked package version.
struct Pin {
    name: &'static str,
    version: &'static str,
}

/// What the run's lock writes do beyond its planned moves.
#[derive(Default)]
struct LockScript {
    /// The pins every lock starts with beside `dep@1.0.0`.
    start: &'static [Pin],
    /// The pins a refresh writes into the lock it refreshes, adding or moving the package.
    refresh: &'static [Pin],
    /// The pins a staling apply writes into the lock it stales, as a writer other than the
    /// refresh.
    staling_apply: &'static [Pin],
    /// The packages an apply drops from the lock when it lands another one on a version.
    removals: &'static [Removal],
    /// The pins an apply writes too when it lands another package on a version, each after the
    /// landing that carries it.
    carries: &'static [(Pin, Pin)],
    /// Two packages of which an apply holds one that it is not given the other for.
    pair: Option<[&'static str; 2]>,
    /// The project whose lock is observed, and what it answers for the lock another one would
    /// commit.
    observed: Option<(&'static str, Verdict)>,
}

/// A package that leaves the lock once another lands on a version that no longer requires it.
struct Removal {
    landing: Pin,
    dropped: &'static str,
}

/// A tool whose projects each lock `dep`, which has one matured update, and whatever else the
/// [`LockScript`] adds, with lock state per project that the run's own work can stale.
struct StalingFake {
    staling: Staling,
    script: LockScript,
    /// Every project's root.
    roots: Vec<Utf8PathBuf>,
    /// The roots whose lock is stale.
    stale: Mutex<HashSet<Utf8PathBuf>>,
    /// The roots whose lock was refreshed, in order.
    refreshes: Mutex<Vec<Utf8PathBuf>>,
    /// The roots whose lock no longer resolves.
    conflicted: Mutex<HashSet<Utf8PathBuf>>,
    /// The roots whose conflicted lock was refreshed, in order.
    conflict_refreshes: Mutex<Vec<Utf8PathBuf>>,
}

impl StalingFake {
    fn stale_all_but(&self, root: &Utf8PathBuf) -> eyre::Result<()> {
        let mut stale = self.stale.lock().map_err(|_| eyre::eyre!("poisoned"))?;
        stale.extend(self.roots.iter().filter(|other| *other != root).cloned());
        Ok(())
    }

    /// Applies `mutation`'s plan to its project's lock through `state`'s checked write, and
    /// stales or breaks another project's lock as the staling says.
    fn apply_to(
        &self,
        mutation: &cooldown_core::PreparedMutation,
        state: &mut ProjectMutationState,
    ) -> cooldown_core::Result<cooldown_core::ApplyReport> {
        let (project, plan, _) = mutation.parts_for(self)?;
        let mut lock = lock_of(&project.root)?;
        let mut report = cooldown_core::ApplyReport::default();
        for change in &plan.changes {
            let planned = |name: &&str| {
                plan.changes
                    .iter()
                    .any(|other| other.package.name == **name)
            };
            if let Some(pair) = &self.script.pair
                && pair.contains(&change.package.name.as_str())
                && !pair.iter().all(planned)
            {
                report.skipped.push(cooldown_core::Skipped {
                    change: change.clone(),
                    reason: cooldown_core::SkipReason::ResolverConflict,
                    offending: None,
                    detail: None,
                });
                continue;
            }
            lock.insert(change.package.name.clone(), change.to.as_str().to_owned());
            report.applied.push(change.clone());
            for Removal { landing, dropped } in self.script.removals {
                if change.package.name == landing.name && change.to.as_str() == landing.version {
                    lock.remove(*dropped);
                }
            }
        }
        for (landing, carried) in self.script.carries {
            if lock.get(landing.name).map(String::as_str) == Some(landing.version) {
                lock.insert(carried.name.to_owned(), carried.version.to_owned());
            }
        }
        state.write_owned(Utf8Path::new(LOCK), &lock_bytes(&lock)?)?;
        if let Staling::OnApply { applied_in, stales } = &self.staling
            && *applied_in == project.root
            && !plan.changes.is_empty()
        {
            self.stale
                .lock()
                .map_err(|_| poisoned())?
                .insert(stales.clone());
            write_pins(stales, self.script.staling_apply)?;
        }
        if let Staling::ConflictOnApply {
            applied_in,
            conflicts,
            input,
            writes_input,
        } = &self.staling
            && *applied_in == project.root
            && !plan.changes.is_empty()
        {
            if *writes_input {
                std::fs::write(input, "dep = \"1.1.0\"\n")?;
            }
            self.conflicted
                .lock()
                .map_err(|_| poisoned())?
                .insert(conflicts.clone());
        }
        Ok(report)
    }
}

/// The versions `root`'s lock holds by package name; none where it has no lock file.
fn lock_of(root: &Utf8Path) -> cooldown_core::Result<BTreeMap<String, String>> {
    match std::fs::read(root.join(LOCK)) {
        Ok(bytes) => parse_lock(&bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(err) => Err(err.into()),
    }
}

/// Writes `pins` into `root`'s lock as a native command would, outside any checked state.
fn write_pins(root: &Utf8Path, pins: &[Pin]) -> cooldown_core::Result<()> {
    let mut lock = lock_of(root)?;
    for Pin { name, version } in pins {
        lock.insert((*name).to_owned(), (*version).to_owned());
    }
    std::fs::write(root.join(LOCK), lock_bytes(&lock)?)?;
    Ok(())
}

fn parse_lock(bytes: &[u8]) -> cooldown_core::Result<BTreeMap<String, String>> {
    serde_json::from_slice(bytes).map_err(|err| CoreError::LockUnreadable(err.to_string()))
}

fn lock_bytes(lock: &BTreeMap<String, String>) -> cooldown_core::Result<Vec<u8>> {
    serde_json::to_vec(lock).map_err(|err| CoreError::System(err.to_string()))
}

fn package(name: &str) -> PackageId {
    PackageId::new(FAKE, name, Some("registry.example".into()))
}

fn poisoned() -> CoreError {
    CoreError::System("fake state poisoned".to_owned())
}

#[async_trait]
impl ToolRead for StalingFake {
    fn id(&self) -> ToolId {
        FAKE
    }

    /// The feed is inert unless a test's repository enables advisories.
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            advisory_ecosystem: Some("Go"),
            ..Capabilities::default()
        }
    }

    fn project_marker(&self) -> ProjectMarker {
        ProjectMarker {
            marker: "lock",
            manifest: "fake.toml",
            alternate_manifests: &[],
            workspace_root: true,
        }
    }

    async fn unjudged(
        &self,
        _project: &Project,
    ) -> cooldown_core::Result<Vec<cooldown_core::UnjudgedPackage>> {
        Ok(Vec::new())
    }

    async fn dependencies(
        &self,
        project: &Project,
        _scope: DepScope,
    ) -> cooldown_core::Result<Vec<Dependency>> {
        if matches!(self.staling, Staling::EveryRead) {
            self.stale_all_but(&project.root).map_err(|_| poisoned())?;
        }
        Ok(lock_of(&project.root)?
            .into_iter()
            .map(|(name, current)| Dependency {
                advisory_identity: Some(name.clone()),
                package: package(&name),
                current: Version::new(current),
                current_quality: ReleaseQuality::Stable,
                // Only another package's move brings `young` in.
                direct: name != "young",
                artifacts: Vec::new(),
                graph_floor: None,
                graph_ceiling: None,
                declared_bound: None,
                members: Vec::new(),
                pinned: false,
                hold_edges: Vec::new(),
            })
            .collect())
    }

    async fn native_policy(
        &self,
        _project: &Project,
    ) -> cooldown_core::Result<Option<NativePolicyLayer>> {
        Ok(None)
    }

    async fn verify_lock_current(
        &self,
        project: &Project,
    ) -> cooldown_core::Result<LockVerifyReport> {
        if self
            .conflicted
            .lock()
            .map_err(|_| poisoned())?
            .contains(&project.root)
        {
            return Err(CoreError::Tool {
                tool: "fake".to_owned(),
                termination: cooldown_core::ToolTermination::ExitCode(101),
                stderr: "error: failed to select a version for `dep`".to_owned(),
            });
        }
        let stale = self
            .stale
            .lock()
            .map_err(|_| poisoned())?
            .contains(&project.root);
        Ok(if stale {
            LockVerifyReport {
                status: LockStatus::Stale,
                detail: format!("lock is stale in {}", project.root),
            }
        } else {
            LockVerifyReport {
                status: LockStatus::Current,
                detail: "lock is current".to_owned(),
            }
        })
    }

    fn locks_read_other_projects(&self) -> bool {
        true
    }

    async fn observe_lock(
        &self,
        project: &Project,
    ) -> cooldown_core::Result<Option<Box<dyn cooldown_core::ObservedLock>>> {
        let observed = self.script.observed;
        let observed = observed.filter(|(name, _)| project.root.ends_with(name));
        Ok(observed.map(|(_, verdict)| Box::new(ObservedFake(verdict)) as _))
    }

    async fn lock_inputs(
        &self,
        project: &Project,
    ) -> cooldown_core::Result<cooldown_core::LockInputs> {
        let paths = match &self.staling {
            Staling::ConflictOnApply {
                conflicts, input, ..
            } if *conflicts == project.root => vec![project.manifest.clone(), input.clone()],
            _ => vec![project.manifest.clone()],
        };
        Ok(cooldown_core::LockInputs {
            paths,
            members: vec![Utf8PathBuf::from("fake.toml")],
        })
    }
}

/// A package's releases, in release order, as `(version, published)`; the runs' `now` is
/// 2026-06-17, so a release from 2026-06-16 is too fresh.
///
/// `added`, `moved` and `climbs` each have a too-fresh release a refresh can resolve, below which
/// a `fix` matures it; `added` and `climbs` also have a newer, matured release an upgrade adopts
/// afterwards.
fn release_table(name: &str) -> &'static [(&'static str, &'static str)] {
    match name {
        "added" => &[
            ("2.0.0", "2026-01-01T00:00:00Z"),
            ("2.1.0", "2026-06-16T00:00:00Z"),
            ("2.2.0", "2026-02-01T00:00:00Z"),
        ],
        "moved" => &[
            ("3.0.0", "2026-01-01T00:00:00Z"),
            ("3.1.0", "2026-02-01T00:00:00Z"),
            ("3.2.0", "2026-06-16T00:00:00Z"),
        ],
        "parent" => &[
            ("1.0.0", "2026-01-01T00:00:00Z"),
            ("1.2.0", "2026-02-01T00:00:00Z"),
            ("1.3.0", "2026-06-16T00:00:00Z"),
        ],
        "foo" => &[
            ("1.0.0", "2026-01-01T00:00:00Z"),
            ("1.2.0", "2026-02-01T00:00:00Z"),
        ],
        "climbs" => &[
            ("4.0.0", "2026-01-01T00:00:00Z"),
            ("4.1.0", "2026-02-01T00:00:00Z"),
            ("4.2.0", "2026-06-16T00:00:00Z"),
            ("4.3.0", "2026-02-15T00:00:00Z"),
        ],
        "young" => &[("5.0.0", "2026-06-16T00:00:00Z")],
        name if name.starts_with("fresh-") => &[
            ("4.1.0", "2025-06-01T00:00:00Z"),
            ("4.2.0", "2026-06-16T00:00:00Z"),
        ],
        _ => &[
            ("1.0.0", "2026-01-01T00:00:00Z"),
            ("1.1.0", "2026-01-15T00:00:00Z"),
        ],
    }
}

/// The releases of package `name`, as read with the package locked at `current`.
fn releases(name: &str, current: &Version) -> Vec<Release> {
    release_table(name)
        .iter()
        .zip(0..)
        .map(|(&(version, published), order)| Release {
            version: Version::new(version),
            order: ReleaseOrder(vec![order]),
            major: MajorKey(String::new()),
            major_number: Some(1),
            kind_from_current: (version != current.as_str()).then_some(UpdateKind::Minor),
            beyond_declared_bound: false,
            beyond_latest_tag: false,
            needs_rust: None,
            published_at: published.parse().ok(),
            yanked: false,
            quality: ReleaseQuality::Stable,
        })
        .collect()
}

#[async_trait]
impl cooldown_core::ReleaseFetcher for StalingFake {
    async fn releases(
        &self,
        dep: &Dependency,
        _fetch: &cooldown_core::FetchContext<'_>,
        _candidates: cooldown_core::CandidateScope,
    ) -> cooldown_core::Result<Vec<Release>> {
        Ok(releases(&dep.package.name, &dep.current))
    }

    async fn locked_release(
        &self,
        dep: &Dependency,
        _fetch: &cooldown_core::FetchContext<'_>,
    ) -> cooldown_core::Result<Release> {
        releases(&dep.package.name, &dep.current)
            .into_iter()
            .find(|release| release.version == dep.current)
            .ok_or_else(|| CoreError::NotFound(dep.package.name.clone()))
    }
}

#[async_trait]
impl ToolWrite for StalingFake {
    fn mutation_tool(&self) -> ToolId {
        FAKE
    }

    async fn mutation_journal(
        &self,
        project: &Project,
        _plan: &cooldown_core::Plan,
    ) -> cooldown_core::Result<cooldown_core::ProjectMutationJournal> {
        cooldown_core::ProjectMutationJournal::capture(&project.root, [Utf8Path::new(LOCK)])
    }

    async fn apply(
        &self,
        mutation: &cooldown_core::PreparedMutation,
    ) -> cooldown_core::Result<cooldown_core::ApplyReport> {
        let journal = mutation.journal();
        let mut state = journal.state_for(journal)?;
        self.apply_to(mutation, &mut state)
    }

    async fn apply_with_observer(
        &self,
        mutation: &cooldown_core::PreparedMutation,
        _observer: &dyn cooldown_core::ApplyObserver,
    ) -> cooldown_core::Result<cooldown_core::ApplyAttempt> {
        let journal = mutation.journal();
        let mut state = journal.state_for(journal)?;
        let report = self.apply_to(mutation, &mut state);
        mutation.finished_attempt(report, &state)
    }

    /// A project whose root holds a `build-relocks` marker gets its lock rewritten by the build,
    /// as a build that re-resolves the project does; one with a `build-fails` marker fails it.
    async fn build(&self, project: &Project) -> cooldown_core::Result<cooldown_core::VerifyReport> {
        if project.root.join("build-fails").exists() {
            return Ok(cooldown_core::VerifyReport {
                ok: false,
                detail: "build failed".to_owned(),
            });
        }
        if project.root.join("build-relocks").exists() {
            write_pins(
                &project.root,
                &[Pin {
                    name: "built",
                    version: "1.0.0",
                }],
            )?;
        }
        Ok(cooldown_core::VerifyReport {
            ok: true,
            detail: String::new(),
        })
    }

    async fn refresh_lock(
        &self,
        project: &Project,
        state: Option<&mut ProjectMutationState>,
    ) -> cooldown_core::Result<Option<LockVerifyReport>> {
        self.stale
            .lock()
            .map_err(|_| poisoned())?
            .remove(&project.root);
        let refresh = async { write_pins(&project.root, self.script.refresh) };
        ProjectMutationState::run_tracked(state, &[Utf8Path::new(LOCK)], refresh).await?;
        self.refreshes
            .lock()
            .map_err(|_| poisoned())?
            .push(project.root.clone());
        Ok(Some(LockVerifyReport {
            status: LockStatus::Current,
            detail: "lock refreshed".to_owned(),
        }))
    }

    fn supports_lock_refresh(&self) -> bool {
        true
    }

    fn lock_reporting(&self) -> LockReporting {
        LockReporting::Paired { lock: LOCK }
    }

    /// A project whose root holds an `edges` marker has edge bindings, its lock standing for
    /// them; an `edit-after-snapshot` marker has the user edit the lock once, right after the
    /// snapshot is read.
    async fn lock_edge_snapshot(
        &self,
        project: &Project,
    ) -> cooldown_core::Result<Option<cooldown_core::FileImages>> {
        if !project.root.join("edges").exists() {
            return Ok(None);
        }
        let snapshot = std::fs::read(project.root.join(LOCK))?;
        if std::fs::remove_file(project.root.join("edit-after-snapshot")).is_ok() {
            write_pins(
                &project.root,
                &[Pin {
                    name: "foo",
                    version: "1.2.0",
                }],
            )?;
        }
        Ok(Some(cooldown_core::FileImages::from([(
            LOCK.into(),
            Some(snapshot),
        )])))
    }

    /// A `restores-edges` marker puts back the lock the normalization measures from, as
    /// `preserve` restores bindings; an `incomplete-once` marker makes the first audit find a
    /// binding change its policy cannot verify.
    async fn normalize_lock_edges(
        &self,
        mutation: &cooldown_core::PreparedMutation,
        owned: &mut ProjectMutationState,
        _policy: cooldown_core::EdgePolicy,
        before: &cooldown_core::FileImages,
        _committed: &[cooldown_core::EdgeRebind],
    ) -> cooldown_core::Result<cooldown_core::EdgeNormalizationReport> {
        let (project, _, _) = mutation.parts_for(self)?;
        if project.root.join("restores-edges").exists() {
            let path = Utf8Path::new(LOCK);
            let bytes = before
                .get(path)
                .and_then(Option::as_deref)
                .ok_or_else(|| CoreError::LockUnreadable(LOCK.to_owned()))?;
            owned.write_owned(path, bytes)?;
        }
        Ok(cooldown_core::EdgeNormalizationReport {
            incomplete: std::fs::remove_file(project.root.join("incomplete-once")).is_ok(),
            ..cooldown_core::EdgeNormalizationReport::default()
        })
    }

    fn compare_lock(
        &self,
        _project: &Project,
        before: &cooldown_core::FileImages,
        after: &cooldown_core::FileImages,
    ) -> cooldown_core::Result<LockComparison> {
        let read = |images: &cooldown_core::FileImages| {
            images
                .get(Utf8Path::new(LOCK))
                .and_then(Option::as_deref)
                .map_or_else(|| Ok(BTreeMap::new()), parse_lock)
        };
        let (before, after) = (read(before)?, read(after)?);
        let moves = before
            .iter()
            .filter_map(|(name, from)| {
                let to = after.get(name).filter(|to| *to != from)?;
                Some(LockMove {
                    package: package(name),
                    from: Version::new(from),
                    to: Version::new(to),
                    kind: UpdateKind::Minor,
                    downgrade: false,
                    label_shared: false,
                    members: vec![MemberRef {
                        name: "fake".to_owned(),
                        path: ".".to_owned(),
                    }],
                })
            })
            .collect::<Vec<_>>();
        // Every version that left or arrived is a release, each an end of its name's move.
        let release = |name: &String, version: &String| LockRelease {
            package: package(name),
            version: Version::new(version),
            moves: moves
                .iter()
                .position(|moved| moved.package.name == *name)
                .into_iter()
                .collect(),
        };
        let departed = before
            .iter()
            .filter(|(name, version)| after.get(*name) != Some(*version))
            .map(|(name, version)| release(name, version))
            .collect();
        let arrived = after
            .iter()
            .filter(|(name, version)| before.get(*name) != Some(*version))
            .map(|(name, version)| release(name, version))
            .collect();
        Ok(LockComparison {
            moves,
            departed,
            arrived,
        })
    }

    fn locks_advisory_release(
        &self,
        image: &cooldown_core::FileImages,
        name: &str,
        version: &Version,
    ) -> Option<bool> {
        let bytes = image.get(Utf8Path::new(LOCK))?.as_deref()?;
        let lock = parse_lock(bytes).ok()?;
        Some(
            lock.get(name)
                .is_some_and(|locked| locked == version.as_str()),
        )
    }

    /// A project whose root holds an `unrepairable` marker keeps its conflict, as a lock no
    /// refresh can resolve does.
    async fn refresh_conflicted_lock(
        &self,
        project: &Project,
        _state: Option<&mut ProjectMutationState>,
    ) -> cooldown_core::Result<Option<LockVerifyReport>> {
        if project.root.join("unrepairable").exists() {
            return Err(CoreError::Tool {
                tool: "fake".to_owned(),
                termination: cooldown_core::ToolTermination::ExitCode(101),
                stderr: "error: failed to select a version for `dep`".to_owned(),
            });
        }
        self.conflicted
            .lock()
            .map_err(|_| poisoned())?
            .remove(&project.root);
        self.conflict_refreshes
            .lock()
            .map_err(|_| poisoned())?
            .push(project.root.clone());
        Ok(Some(LockVerifyReport {
            status: LockStatus::Current,
            detail: "lock re-resolved".to_owned(),
        }))
    }
}

/// A temp repository with a fake project at each of `roots`, in scoped order, and the fake
/// staling locks the way `staling` names, spelled with roots relative to the repository.
struct Repo {
    _dir: tempfile::TempDir,
    root: Utf8PathBuf,
    ws: Workspace,
    fake: Arc<StalingFake>,
}

fn repo(roots: [&str; 2], staling: impl FnOnce(&Utf8PathBuf) -> Staling) -> eyre::Result<Repo> {
    scripted_repo(roots, staling, LockScript::default())
}

/// [`repo`], with the locks written as `script` says.
fn scripted_repo(
    roots: [&str; 2],
    staling: impl FnOnce(&Utf8PathBuf) -> Staling,
    script: LockScript,
) -> eyre::Result<Repo> {
    advised_repo(roots, staling, script, None)
}

/// [`scripted_repo`], with the advisory feed `advisories` enabled in its shorten mode when given.
fn advised_repo(
    roots: [&str; 2],
    staling: impl FnOnce(&Utf8PathBuf) -> Staling,
    script: LockScript,
    advisories: Option<Arc<dyn AdvisorySource>>,
) -> eyre::Result<Repo> {
    let mut layers = vec![builtin_default_layer()];
    if advisories.is_some() {
        let mut layer = PolicyLayer::new(Origin::Cli);
        layer.advisories = Some(AdvisoryPolicy {
            enabled: Some(true),
            mode: Some(AdvisoryMode::Shorten),
            min_age: Some(jiff::SignedDuration::from_hours(24)),
            ..AdvisoryPolicy::default()
        });
        layers.push(layer);
    }
    // A non-Git temp directory coordinates project access under its own `.cooldown/locks`, so
    // the leases the run takes are real.
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize()?)
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let mut projects = Vec::new();
    let mut project_roots = Vec::new();
    for rel in roots {
        let project_root = root.join(rel);
        std::fs::create_dir_all(&project_root)?;
        std::fs::write(project_root.join("fake.toml"), "")?;
        let mut lock = BTreeMap::from([("dep".to_owned(), "1.0.0".to_owned())]);
        for Pin { name, version } in script.start {
            lock.insert((*name).to_owned(), (*version).to_owned());
        }
        std::fs::write(project_root.join(LOCK), lock_bytes(&lock)?)?;
        project_roots.push(project_root.clone());
        projects.push(ProjectCtx {
            tool: FAKE,
            project: Project {
                manifest: project_root.join("fake.toml"),
                root: project_root,
                kind: FAKE,
                exclude_newer: None,
                exclude_newer_package: std::collections::BTreeMap::new(),
                generated_members: cooldown_core::GeneratedMembers::undeclared(),
            },
            rel_path: Utf8PathBuf::from(rel),
            policy: PolicyStack {
                layers: layers.clone(),
                strict_native: false,
            },
            edge_policy: cooldown_core::EdgePolicy::default(),
            single_copy: Vec::new(),
            generated_members: None,
        });
    }
    let fake = Arc::new(StalingFake {
        staling: staling(&root),
        script,
        roots: project_roots,
        stale: Mutex::new(HashSet::new()),
        refreshes: Mutex::new(Vec::new()),
        conflicted: Mutex::new(HashSet::new()),
        conflict_refreshes: Mutex::new(Vec::new()),
    });
    let mut adapters = AdapterSet::new();
    adapters.register_target_verified_mutator(Arc::clone(&fake))?;
    let mut ws = Workspace::new(
        adapters,
        projects,
        "2026-06-17T00:00:00Z".parse()?,
        Baseline::default(),
        root.clone(),
        layers,
    );
    if let Some(advisories) = advisories {
        ws = ws.with_advisory_source(advisories);
    }
    Ok(Repo {
        _dir: dir,
        root,
        ws,
        fake,
    })
}

fn refreshes(repo: &Repo) -> eyre::Result<Vec<Utf8PathBuf>> {
    Ok(repo
        .fake
        .refreshes
        .lock()
        .map_err(|_| eyre::eyre!("poisoned"))?
        .clone())
}

fn conflict_refreshes(repo: &Repo) -> eyre::Result<Vec<Utf8PathBuf>> {
    Ok(repo
        .fake
        .conflict_refreshes
        .lock()
        .map_err(|_| eyre::eyre!("poisoned"))?
        .clone())
}

fn stale_lock_projects(diagnostics: &[Diagnostic]) -> Vec<&str> {
    diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.kind == cooldown_core::DiagnosticKind::StaleLock)
        .filter_map(|diagnostic| diagnostic.project.as_deref())
        .collect()
}

/// The workspace's apply stales the later project's lock before its turn: the turn refreshes it
/// and the run succeeds, reporting the refresh against the project.
#[tokio::test]
async fn a_lock_an_earlier_project_staled_is_refreshed_at_its_turn() -> eyre::Result<()> {
    let repo = repo(["ws", "zz-fuzz"], |root| Staling::OnApply {
        applied_in: root.join("ws"),
        stales: root.join("zz-fuzz"),
    })?;

    let out = repo.ws.upgrade(&RunOpts::default()).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(stale_lock_projects(&out.warnings), ["zz-fuzz"]);
    assert_eq!(refreshes(&repo)?, [repo.root.join("zz-fuzz")]);
    // Both projects' upgrades landed: the refresh only cleared the way for the second.
    assert_eq!(out.summary.applied, 2, "{:?}", out.items);
    Ok(())
}

/// `project`'s rows, each as `name from → to`.
fn rows_of(items: &[UpgradeRow], project: &str) -> BTreeSet<String> {
    items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter(|item| item.project == project)
        .map(|item| format!("{} {} → {}", item.name, item.from, item.to))
        .collect()
}

/// The workspace's apply stales `zz-fuzz`'s lock before its turn, whose locks `script` writes.
fn refreshed_fuzz_repo(script: LockScript) -> eyre::Result<Repo> {
    scripted_repo(
        ["ws", "zz-fuzz"],
        |root| Staling::OnApply {
            applied_in: root.join("ws"),
            stales: root.join("zz-fuzz"),
        },
        script,
    )
}

/// A user edit to a refreshed lock after its pass read the edge snapshot leaves the pass without a
/// lock that describes what it would change, so the edge policy writes nothing over the edit,
/// says so, and leaves `--strict` incomplete.
#[tokio::test]
async fn an_edit_after_the_snapshot_survives_the_edge_policy() -> eyre::Result<()> {
    let repo = refreshed_fuzz_repo(LockScript::default())?;
    let fuzz = repo.root.join("zz-fuzz");
    for marker in ["edges", "restores-edges", "edit-after-snapshot"] {
        std::fs::write(fuzz.join(marker), "")?;
    }

    let out = repo
        .ws
        .upgrade(&RunOpts {
            strict: true,
            ..RunOpts::default()
        })
        .await;

    assert_eq!(refreshes(&repo)?, std::slice::from_ref(&fuzz));
    assert!(!fuzz.join("edit-after-snapshot").exists(), "the edit ran");
    assert_eq!(
        lock_of(&fuzz)?.get("foo").map(String::as_str),
        Some("1.2.0")
    );
    let skipped: Vec<Option<&str>> = out
        .warnings
        .iter()
        .filter(|warning| {
            warning
                .message
                .starts_with("the edge bindings were left as found")
        })
        .map(|warning| warning.project.as_deref())
        .collect();
    assert_eq!(skipped, [Some("zz-fuzz")], "{:?}", out.warnings);
    assert_eq!(out.exit, Exit::Policy);
    Ok(())
}

/// The refresh gate's audit cannot verify a binding change, but the upgrade's audit after it
/// can: only the run's last audit decides, so no warning remains and `--strict` passes.
#[tokio::test]
async fn a_later_complete_edge_audit_replaces_an_incomplete_one() -> eyre::Result<()> {
    let repo = refreshed_fuzz_repo(LockScript {
        refresh: &[Pin {
            name: "added",
            version: "2.1.0",
        }],
        ..LockScript::default()
    })?;
    let fuzz = repo.root.join("zz-fuzz");
    std::fs::write(fuzz.join("edges"), "")?;
    std::fs::write(fuzz.join("incomplete-once"), "")?;

    let out = repo
        .ws
        .upgrade(&RunOpts {
            strict: true,
            ..RunOpts::default()
        })
        .await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert!(
        !fuzz.join("incomplete-once").exists(),
        "an audit was incomplete"
    );
    // The gate matured the addition, then the upgrade moved it on: two audits of the lock.
    assert_eq!(
        lock_of(&fuzz)?.get("added").map(String::as_str),
        Some("2.2.0")
    );
    assert!(
        out.warnings.iter().all(|warning| !warning
            .message
            .starts_with("the edge policy could not verify")),
        "{:?}",
        out.warnings
    );
    assert_eq!(out.exit, Exit::Ok);
    Ok(())
}

/// A package a refresh adds at a too-fresh version gets no row, neither for the gate maturing it
/// nor for the upgrade moving it on: the user's lock never had it.
#[tokio::test]
async fn a_package_a_refresh_adds_gets_no_row() -> eyre::Result<()> {
    let repo = refreshed_fuzz_repo(LockScript {
        refresh: &[Pin {
            name: "added",
            version: "2.1.0",
        }],
        ..LockScript::default()
    })?;

    let out = repo.ws.upgrade(&RunOpts::default()).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(refreshes(&repo)?, [repo.root.join("zz-fuzz")]);
    // The gate matured the addition to `2.0.0` and the upgrade moved it on to `2.2.0`.
    let lock = lock_of(&repo.root.join("zz-fuzz"))?;
    assert_eq!(lock.get("added").map(String::as_str), Some("2.2.0"));
    assert_eq!(
        rows_of(&out.items, "zz-fuzz"),
        BTreeSet::from(["dep 1.0.0 → 1.1.0".to_owned()])
    );
    Ok(())
}

/// A package the refresh moved to a too-fresh version reports one row from the version the
/// user's lock held to where the run left it: the gate's maturing alone (`moved`), or the gate's
/// and then the upgrade's (`climbs`).
#[tokio::test]
async fn a_package_a_refresh_moves_reports_one_row_from_the_users_version() -> eyre::Result<()> {
    let repo = refreshed_fuzz_repo(LockScript {
        start: &[
            Pin {
                name: "moved",
                version: "3.0.0",
            },
            Pin {
                name: "climbs",
                version: "4.0.0",
            },
        ],
        refresh: &[
            Pin {
                name: "moved",
                version: "3.2.0",
            },
            Pin {
                name: "climbs",
                version: "4.2.0",
            },
        ],
        ..LockScript::default()
    })?;

    let out = repo.ws.upgrade(&RunOpts::default()).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    let lock = lock_of(&repo.root.join("zz-fuzz"))?;
    assert_eq!(lock.get("moved").map(String::as_str), Some("3.1.0"));
    assert_eq!(lock.get("climbs").map(String::as_str), Some("4.3.0"));
    assert_eq!(
        rows_of(&out.items, "zz-fuzz"),
        BTreeSet::from([
            "climbs 4.0.0 → 4.3.0".to_owned(),
            "dep 1.0.0 → 1.1.0".to_owned(),
            "moved 3.0.0 → 3.1.0".to_owned(),
        ])
    );
    Ok(())
}

/// A package the refresh moved and a later pass dropped from the lock gets no row: the refresh
/// moves `parent` to a too-fresh version that pulls `foo` up, and the gate matures `parent` to a
/// version that no longer requires `foo`.
#[tokio::test]
async fn a_package_a_pass_drops_after_the_refresh_moved_it_gets_no_row() -> eyre::Result<()> {
    let repo = refreshed_fuzz_repo(LockScript {
        start: &[
            Pin {
                name: "parent",
                version: "1.0.0",
            },
            Pin {
                name: "foo",
                version: "1.0.0",
            },
        ],
        refresh: &[
            Pin {
                name: "parent",
                version: "1.3.0",
            },
            Pin {
                name: "foo",
                version: "1.2.0",
            },
        ],
        removals: &[Removal {
            landing: Pin {
                name: "parent",
                version: "1.2.0",
            },
            dropped: "foo",
        }],
        ..LockScript::default()
    })?;

    let out = repo.ws.upgrade(&RunOpts::default()).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    let lock = lock_of(&repo.root.join("zz-fuzz"))?;
    assert_eq!(lock.get("foo"), None);
    assert_eq!(
        rows_of(&out.items, "zz-fuzz"),
        BTreeSet::from([
            "dep 1.0.0 → 1.1.0".to_owned(),
            "parent 1.0.0 → 1.2.0".to_owned(),
        ])
    );
    Ok(())
}

/// The refresh's moves are read against the lock just before it, so a version another writer put
/// into the lock earlier in the run is not reported as the refresh's move.
#[tokio::test]
async fn a_lock_change_before_the_refresh_is_not_reported_as_its_move() -> eyre::Result<()> {
    let repo = refreshed_fuzz_repo(LockScript {
        start: &[Pin {
            name: "moved",
            version: "3.0.0",
        }],
        staling_apply: &[Pin {
            name: "moved",
            version: "3.1.0",
        }],
        ..LockScript::default()
    })?;

    let out = repo.ws.upgrade(&RunOpts::default()).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    // A snapshot from the start of the run would read `moved 3.0.0 → 3.1.0` as the refresh's.
    assert_eq!(
        rows_of(&out.items, "zz-fuzz"),
        BTreeSet::from(["dep 1.0.0 → 1.1.0".to_owned()])
    );
    Ok(())
}

/// A lock that changed after cooldown's last write to it, here by the build, cannot be compared
/// with the one the run started from: the project gets no rows and a warning says why, while the
/// other project keeps its own.
#[tokio::test]
async fn a_lock_rewritten_after_the_last_write_reports_no_moves() -> eyre::Result<()> {
    let repo = repo(["aa", "bb"], |_| Staling::Never)?;
    std::fs::write(repo.root.join("bb").join("build-relocks"), "")?;

    let out = repo
        .ws
        .upgrade(&RunOpts {
            build: true,
            ..RunOpts::default()
        })
        .await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(
        rows_of(&out.items, "aa"),
        BTreeSet::from(["dep 1.0.0 → 1.1.0".to_owned()])
    );
    assert_eq!(rows_of(&out.items, "bb"), BTreeSet::new());
    let uncompared: Vec<(Option<&str>, Option<&str>)> = out
        .warnings
        .iter()
        .filter(|warning| warning.message.contains("could not be compared"))
        .map(|warning| (warning.project.as_deref(), warning.path.as_deref()))
        .collect();
    assert_eq!(uncompared, [(Some("bb"), Some(LOCK))]);
    Ok(())
}

/// The later project stales the earlier one's lock after its turn: the run probes again once the
/// lanes finish and runs the staled project again, leaving no lock stale behind it.
#[tokio::test]
async fn a_lock_a_later_project_staled_is_refreshed_after_the_lanes() -> eyre::Result<()> {
    let repo = repo(["aa-fuzz", "ws"], |root| Staling::OnApply {
        applied_in: root.join("ws"),
        stales: root.join("aa-fuzz"),
    })?;

    let out = repo.ws.upgrade(&RunOpts::default()).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.exit, Exit::Ok);
    assert_eq!(stale_lock_projects(&out.warnings), ["aa-fuzz"]);
    assert_eq!(refreshes(&repo)?, [repo.root.join("aa-fuzz")]);
    Ok(())
}

/// A project whose pass failed is not run again, but a later project staling its lock still
/// decides the run's lock status, which no longer says the lock is current.
#[tokio::test]
async fn a_failed_projects_lock_a_later_project_staled_reports_the_run_stale() -> eyre::Result<()> {
    let repo = repo(["aa-fuzz", "ws"], |root| Staling::OnApply {
        applied_in: root.join("ws"),
        stales: root.join("aa-fuzz"),
    })?;
    std::fs::write(repo.root.join("aa-fuzz").join("build-fails"), "")?;
    let opts = RunOpts {
        build: true,
        ..RunOpts::default()
    };

    let out = repo.ws.upgrade(&opts).await;

    assert_eq!(out.meta.lock_status, Some(LockStatus::Stale));
    assert_eq!(refreshes(&repo)?, [] as [Utf8PathBuf; 0]);
    Ok(())
}

/// A project run again after the lanes reports one row per move from the lock it started the run
/// with, since the rerun continues from the lock the first pass left.
/// The first pass moves `moved` 3.0.0 → 3.1.0, the rerun's refresh takes it to the too-fresh
/// 3.2.0 and its gate back to 3.1.0: one row from the user's 3.0.0, beside `dep`'s.
#[tokio::test]
async fn a_rerun_continues_the_first_pass_moves() -> eyre::Result<()> {
    let repo = scripted_repo(
        ["aa-fuzz", "ws"],
        |root| Staling::OnApply {
            applied_in: root.join("ws"),
            stales: root.join("aa-fuzz"),
        },
        LockScript {
            start: &[Pin {
                name: "moved",
                version: "3.0.0",
            }],
            refresh: &[Pin {
                name: "moved",
                version: "3.2.0",
            }],
            ..LockScript::default()
        },
    )?;

    let out = repo.ws.upgrade(&RunOpts::default()).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(refreshes(&repo)?, [repo.root.join("aa-fuzz")]);
    assert_eq!(
        rows_of(&out.items, "aa-fuzz"),
        BTreeSet::from([
            "dep 1.0.0 → 1.1.0".to_owned(),
            "moved 3.0.0 → 3.1.0".to_owned(),
        ])
    );
    Ok(())
}

/// Two projects locking [`FRESH_PINS`], where the later one's `fix` stales the earlier one's lock,
/// so the earlier one runs twice. It holds `fresh-a` as long as `partner` is not planned with it.
fn rerun_with_a_hold(partner: &'static str, refresh: &'static [Pin]) -> eyre::Result<Repo> {
    let staling = |root: &Utf8PathBuf| Staling::OnApply {
        applied_in: root.join("ws"),
        stales: root.join("aa-fuzz"),
    };
    let script = LockScript {
        start: FRESH_PINS,
        refresh,
        pair: Some(["fresh-a", partner]),
        ..LockScript::default()
    };
    scripted_repo(["aa-fuzz", "ws"], staling, script)
}

/// A hold that both passes of a project decide on is reported once.
#[tokio::test]
async fn a_rerun_repeats_no_hold() -> eyre::Result<()> {
    let repo = rerun_with_a_hold("missing", &[])?;

    let out = repo.ws.fix(&RunOpts::default()).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(refreshes(&repo)?, [repo.root.join("aa-fuzz")]);
    let held: Vec<&str> = holds(&out.items, "aa-fuzz")
        .iter()
        .map(|hold| hold.0)
        .collect();
    assert_eq!(held, ["fresh-a"]);
    Ok(())
}

/// A downgrade that only the second pass can land is reported as landed: the first pass's hold
/// neither stays beside it, nor hides its row, nor fails `--strict`.
#[tokio::test]
async fn a_rerun_that_lands_a_held_change_drops_the_hold() -> eyre::Result<()> {
    let partner = &[Pin {
        name: "fresh-z",
        version: "4.2.0",
    }];
    let repo = rerun_with_a_hold("fresh-z", partner)?;
    // The other project has the partner from the start, so it holds nothing.
    write_pins(&repo.root.join("ws"), partner)?;
    let opts = RunOpts {
        strict: true,
        ..RunOpts::default()
    };

    let out = repo.ws.fix(&opts).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(holds(&out.items, "aa-fuzz"), []);
    assert!(
        rows_of(&out.items, "aa-fuzz").contains("fresh-a 4.2.0 → 4.1.0"),
        "{:?}",
        out.items
    );
    assert_eq!(out.exit, Exit::Ok);
    Ok(())
}

/// A second pass whose refresh fails plans nothing, so what the first one held still stands.
#[tokio::test]
async fn a_rerun_that_cannot_refresh_keeps_the_holds() -> eyre::Result<()> {
    let staling = |root: &Utf8PathBuf| Staling::ConflictOnApply {
        applied_in: root.join("ws"),
        conflicts: root.join("aa-nested"),
        input: root.join("shared.toml"),
        writes_input: true,
    };
    let script = LockScript {
        start: FRESH_PINS,
        pair: Some(["fresh-a", "missing"]),
        ..LockScript::default()
    };
    let repo = scripted_repo(["aa-nested", "ws"], staling, script)?;
    std::fs::write(repo.root.join("shared.toml"), "dep = \"1\"\n")?;
    std::fs::write(repo.root.join("aa-nested").join("unrepairable"), "")?;

    let out = repo.ws.fix(&RunOpts::default()).await;

    let failed: Vec<_> = out
        .errors
        .iter()
        .map(|error| error.project.as_deref())
        .collect();
    assert_eq!(failed, [Some("aa-nested")], "{:?}", out.errors);
    let held: Vec<&str> = holds(&out.items, "aa-nested")
        .iter()
        .map(|hold| hold.0)
        .collect();
    assert_eq!(held, ["fresh-a"]);
    Ok(())
}

/// A rerun does not take back the warning about a release the run itself brought in, whether or not
/// `--package` keeps the rerun from judging it again.
#[tokio::test]
async fn a_rerun_keeps_the_warning_about_a_release_the_run_brought_in() -> eyre::Result<()> {
    let staling = |root: &Utf8PathBuf| Staling::OnApply {
        applied_in: root.join("ws"),
        stales: root.join("aa-fuzz"),
    };
    for package in [vec![cooldown_core::PatternGlob::new("dep")?], Vec::new()] {
        let script = LockScript {
            carries: &[(
                Pin {
                    name: "dep",
                    version: "1.1.0",
                },
                Pin {
                    name: "young",
                    version: "5.0.0",
                },
            )],
            ..LockScript::default()
        };
        let repo = scripted_repo(["aa-fuzz", "ws"], staling, script)?;
        let opts = RunOpts {
            strict: true,
            package,
            transitive_mode: cooldown::app::TransitiveGate::Allow,
            ..RunOpts::default()
        };

        let out = repo.ws.upgrade(&opts).await;

        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(refreshes(&repo)?, [repo.root.join("aa-fuzz")]);
        let warned: Vec<_> = out
            .warnings
            .iter()
            .filter(|warning| warning.package.as_deref() == Some("young from registry.example"))
            .filter_map(|warning| warning.project.as_deref())
            .collect();
        assert_eq!(warned, ["aa-fuzz", "ws"], "{:?}", out.warnings);
        assert_eq!(out.exit, Exit::Policy);
    }
    Ok(())
}

/// What one pass brought in and the next one of the same turn dropped is not reported: the gate over
/// the refreshed lock takes `added` back to a release that needs `young`, and the upgrade after it
/// to one that does not.
#[tokio::test]
async fn a_release_the_gate_brought_in_and_the_upgrade_dropped_is_not_reported() -> eyre::Result<()>
{
    let staling = |root: &Utf8PathBuf| Staling::OnApply {
        applied_in: root.join("aa-fuzz"),
        stales: root.join("ws"),
    };
    let script = LockScript {
        refresh: &[Pin {
            name: "added",
            version: "2.1.0",
        }],
        carries: &[(
            Pin {
                name: "added",
                version: "2.0.0",
            },
            Pin {
                name: "young",
                version: "5.0.0",
            },
        )],
        removals: &[Removal {
            landing: Pin {
                name: "added",
                version: "2.2.0",
            },
            dropped: "young",
        }],
        ..LockScript::default()
    };
    let repo = scripted_repo(["aa-fuzz", "ws"], staling, script)?;
    let opts = RunOpts {
        strict: true,
        transitive_mode: cooldown::app::TransitiveGate::Allow,
        ..RunOpts::default()
    };

    let out = repo.ws.upgrade(&opts).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    let locked = lock_of(&repo.root.join("ws"))?;
    assert_eq!(locked.get("added").map(String::as_str), Some("2.2.0"));
    assert!(!locked.contains_key("young"));
    assert_eq!(out.exit, Exit::Ok, "{:?}", out.warnings);
    Ok(())
}

/// A package that another one's move carried to the target its own upgrade was held for is reported
/// as moved, not as held.
#[tokio::test]
async fn a_held_package_another_move_carried_is_reported_as_moved() -> eyre::Result<()> {
    let script = LockScript {
        start: &[Pin {
            name: "foo",
            version: "1.0.0",
        }],
        pair: Some(["foo", "absent"]),
        carries: &[(
            Pin {
                name: "dep",
                version: "1.1.0",
            },
            Pin {
                name: "foo",
                version: "1.2.0",
            },
        )],
        ..LockScript::default()
    };
    let repo = scripted_repo(["ws", "other"], |_| Staling::Never, script)?;
    let opts = RunOpts {
        strict: true,
        ..RunOpts::default()
    };

    let out = repo.ws.upgrade(&opts).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.exit, Exit::Ok, "{:?}", out.items);
    let rows: Vec<_> = out
        .items
        .iter()
        .filter_map(cooldown::app::UpgradeRow::change)
        .filter(|item| item.project == "ws")
        .map(|item| (item.name.as_str(), item.to.as_str(), item.applied))
        .collect();
    assert_eq!(rows, [("dep", "1.1.0", true), ("foo", "1.2.0", true)]);
    Ok(())
}

/// What the `fix` pass over a refreshed lock warns of is no hold any more once the upgrade after it
/// dropped the package from the lock.
#[tokio::test]
async fn a_warning_about_a_release_the_upgrade_dropped_is_not_reported() -> eyre::Result<()> {
    let staling = |root: &Utf8PathBuf| Staling::OnApply {
        applied_in: root.join("aa-fuzz"),
        stales: root.join("ws"),
    };
    for removals in [
        &[Removal {
            landing: Pin {
                name: "added",
                version: "2.2.0",
            },
            dropped: "young",
        }][..],
        &[][..],
    ] {
        let script = LockScript {
            refresh: &[
                Pin {
                    name: "young",
                    version: "5.0.0",
                },
                Pin {
                    name: "added",
                    version: "2.0.0",
                },
            ],
            removals,
            ..LockScript::default()
        };
        let repo = scripted_repo(["aa-fuzz", "ws"], staling, script)?;
        let opts = RunOpts {
            strict: true,
            ..RunOpts::default()
        };

        let out = repo.ws.upgrade(&opts).await;

        assert!(out.errors.is_empty(), "{:?}", out.errors);
        let stays = lock_of(&repo.root.join("ws"))?.contains_key("young");
        assert_eq!(stays, removals.is_empty());
        let warned: Vec<_> = out
            .warnings
            .iter()
            .filter(|warning| warning.kind == cooldown_core::DiagnosticKind::Held)
            .map(|warning| warning.package.as_deref())
            .collect();
        let (expected, exit) = if stays {
            (vec![Some("young")], Exit::Policy)
        } else {
            (Vec::new(), Exit::Ok)
        };
        assert_eq!((warned, out.exit), (expected, exit));
    }
    Ok(())
}

/// A second pass that stops before it plans, here because the refresh locked a release nobody
/// knows, leaves what the first one held.
#[tokio::test]
async fn a_rerun_that_cannot_plan_keeps_the_holds() -> eyre::Result<()> {
    let unknown = &[Pin {
        name: "unknown",
        version: "9.9.9",
    }];
    let repo = rerun_with_a_hold("missing", unknown)?;

    let out = repo.ws.fix(&RunOpts::default()).await;

    assert_eq!(refreshes(&repo)?, [repo.root.join("aa-fuzz")]);
    let failed: Vec<_> = out
        .errors
        .iter()
        .map(|error| error.project.as_deref())
        .collect();
    assert_eq!(failed, [Some("aa-fuzz")], "{:?}", out.errors);
    let held: Vec<&str> = holds(&out.items, "aa-fuzz")
        .iter()
        .map(|hold| hold.0)
        .collect();
    assert_eq!(held, ["fresh-a"]);
    Ok(())
}

/// The warning that a package has no matured release to move to is a verdict of the plan like a
/// hold, so only the last plan's is reported.
#[tokio::test]
async fn a_rerun_repeats_no_held_warning() -> eyre::Result<()> {
    let staling = |root: &Utf8PathBuf| Staling::OnApply {
        applied_in: root.join("ws"),
        stales: root.join("aa-fuzz"),
    };
    let script = LockScript {
        start: &[
            Pin {
                name: "fresh-a",
                version: "4.2.0",
            },
            Pin {
                name: "young",
                version: "5.0.0",
            },
        ],
        ..LockScript::default()
    };
    let repo = scripted_repo(["aa-fuzz", "ws"], staling, script)?;

    let out = repo.ws.fix(&RunOpts::default()).await;

    assert_eq!(refreshes(&repo)?, [repo.root.join("aa-fuzz")]);
    let held: Vec<_> = out
        .warnings
        .iter()
        .filter(|warning| warning.kind == cooldown_core::DiagnosticKind::Held)
        .map(|warning| (warning.project.as_deref(), warning.package.as_deref()))
        .collect();
    assert_eq!(
        held,
        [
            (Some("aa-fuzz"), Some("young")),
            (Some("ws"), Some("young"))
        ]
    );
    Ok(())
}

/// A lock that was stale before the run began is not the run's doing: it keeps the ordinary
/// stale-lock failure and is never refreshed.
#[tokio::test]
async fn a_lock_stale_at_the_start_is_not_refreshed() -> eyre::Result<()> {
    let repo = repo(["aa", "bb"], |_| Staling::Never)?;
    repo.fake
        .stale
        .lock()
        .map_err(|_| eyre::eyre!("poisoned"))?
        .insert(repo.root.join("bb"));

    let out = repo.ws.upgrade(&RunOpts::default()).await;

    assert_eq!(stale_lock_projects(&out.errors), ["bb"]);
    assert_eq!(out.exit, Exit::Environment);
    assert_eq!(refreshes(&repo)?, [] as [Utf8PathBuf; 0]);
    Ok(())
}

/// Projects that keep staling each other are re-run a bounded number of times, and the lock
/// still stale after that is reported with its cause instead of being chased forever.
#[tokio::test]
async fn projects_that_keep_staling_each_other_stop_at_the_bound() -> eyre::Result<()> {
    let repo = repo(["aa", "bb"], |_| Staling::EveryRead)?;

    let out = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        repo.ws.upgrade(&RunOpts::default()),
    )
    .await
    .map_err(|_| eyre::eyre!("the run did not finish"))?;

    assert_eq!(out.exit, Exit::Environment);
    assert_eq!(out.meta.lock_status, Some(LockStatus::Stale));
    assert_eq!(stale_lock_projects(&out.errors), ["aa"]);
    assert!(
        out.errors.iter().any(|error| error
            .message
            .contains("still stale after 2 rounds of re-runs")),
        "{:?}",
        out.errors
    );
    Ok(())
}

/// A dry run mutates nothing, so it never probes for or refreshes a lock it could not stale.
#[tokio::test]
async fn a_dry_run_refreshes_nothing() -> eyre::Result<()> {
    let repo = repo(["ws", "zz-fuzz"], |root| Staling::OnApply {
        applied_in: root.join("ws"),
        stales: root.join("zz-fuzz"),
    })?;
    let opts = RunOpts {
        dry_run: true,
        ..RunOpts::default()
    };

    let out = repo.ws.upgrade(&opts).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(refreshes(&repo)?, [] as [Utf8PathBuf; 0]);
    Ok(())
}

/// An earlier project's apply rewrites a manifest the later project's lock resolves against and
/// leaves that lock unresolvable: the turn gives it the conflicted refresh, not the stale one,
/// and both upgrades land.
#[tokio::test]
async fn a_lock_an_earlier_projects_edit_left_unresolvable_is_refreshed() -> eyre::Result<()> {
    let repo = repo(["ws", "zz-nested"], |root| Staling::ConflictOnApply {
        applied_in: root.join("ws"),
        conflicts: root.join("zz-nested"),
        input: root.join("shared.toml"),
        writes_input: true,
    })?;
    std::fs::write(repo.root.join("shared.toml"), "dep = \"1\"\n")?;

    let out = repo.ws.upgrade(&RunOpts::default()).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(stale_lock_projects(&out.warnings), ["zz-nested"]);
    assert!(
        out.warnings
            .iter()
            .any(|warning| warning.message.contains("stopped resolving")),
        "{:?}",
        out.warnings
    );
    assert_eq!(conflict_refreshes(&repo)?, [repo.root.join("zz-nested")]);
    assert_eq!(refreshes(&repo)?, [] as [Utf8PathBuf; 0]);
    assert_eq!(out.summary.applied, 2, "{:?}", out.items);
    Ok(())
}

/// Two projects, `ws` and `zz-nested`, both locking `dep` and `start`, where `zz-nested`'s lock
/// answers `verdict` for what `ws` would lock.
fn observed_repo(start: &'static [Pin], verdict: Verdict) -> eyre::Result<Repo> {
    observed_script(LockScript {
        start,
        observed: Some(("zz-nested", verdict)),
        ..LockScript::default()
    })
}

fn observed_script(script: LockScript) -> eyre::Result<Repo> {
    scripted_repo(["ws", "zz-nested"], |_| Staling::Never, script)
}

fn unresolvable(package: &str) -> CoreError {
    CoreError::Tool {
        tool: "fake".to_owned(),
        termination: cooldown_core::ToolTermination::ExitCode(101),
        stderr: format!("error: failed to select a version for `{package}`"),
    }
}

/// `project`'s held changes, each with its reason and message.
fn holds<'a>(
    items: &'a [UpgradeRow],
    project: &str,
) -> Vec<(&'a str, cooldown_core::SkipReason, &'a str)> {
    items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter(|item| item.project == project)
        .filter_map(|item| {
            let skipped = item.skipped.as_ref()?;
            Some((item.name.as_str(), skipped.reason, skipped.message.as_str()))
        })
        .collect()
}

/// A change that leaves another project's lock unresolvable is held, naming that lock, and the
/// change planned beside it lands.
#[tokio::test]
async fn an_upgrade_another_lock_cannot_resolve_is_held() -> eyre::Result<()> {
    let foo = &[Pin {
        name: "foo",
        version: "1.0.0",
    }];
    let repo = observed_repo(foo, |lock| {
        let broken = lock.get("dep").is_some_and(|dep| dep == "1.1.0");
        Ok(broken.then(|| unresolvable("dep")))
    })?;

    let out = repo.ws.upgrade(&RunOpts::default()).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    let ws = lock_of(&repo.root.join("ws"))?;
    assert_eq!(ws.get("dep").map(String::as_str), Some("1.0.0"));
    assert_eq!(ws.get("foo").map(String::as_str), Some("1.2.0"));
    assert_eq!(
        holds(&out.items, "ws"),
        [(
            "dep",
            cooldown_core::SkipReason::ResolverConflict,
            "it leaves zz-nested/lock unresolvable: error: failed to select a version for `dep`"
        )]
    );
    Ok(())
}

/// Five packages at a too fresh 4.2.0, which a `fix` moves to 4.1.0.
const FRESH_PINS: &[Pin] = {
    const fn fresh(name: &'static str) -> Pin {
        let version = "4.2.0";
        Pin { name, version }
    }
    &[
        fresh("fresh-a"),
        fresh("fresh-b"),
        fresh("fresh-c"),
        fresh("fresh-d"),
        fresh("fresh-e"),
    ]
};

/// The packages of [`FRESH_PINS`] that `lock` has at the release a `fix` moves them to.
fn fixed(lock: &BTreeMap<String, String>) -> BTreeSet<&str> {
    let moved = lock.iter().filter(|(_, version)| *version == "4.1.0");
    moved.map(|(name, _)| name.as_str()).collect()
}

/// A `fix` that another project's lock cannot resolve lands every downgrade but the two at fault,
/// each of which is held once with its own reason.
#[tokio::test]
async fn a_fix_another_lock_cannot_resolve_holds_the_downgrades_at_fault() -> eyre::Result<()> {
    let repo = observed_repo(FRESH_PINS, |lock| {
        let culprit = ["fresh-b", "fresh-e"]
            .into_iter()
            .find(|name| fixed(lock).contains(name));
        Ok(culprit.map(unresolvable))
    })?;

    let out = repo.ws.fix(&RunOpts::default()).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    let ws = lock_of(&repo.root.join("ws"))?;
    assert_eq!(
        fixed(&ws),
        BTreeSet::from(["fresh-a", "fresh-c", "fresh-d"])
    );
    let why = |name| {
        format!(
            "it leaves zz-nested/lock unresolvable: error: failed to select a version for `{name}`"
        )
    };
    let conflict = cooldown_core::SkipReason::ResolverConflict;
    assert_eq!(
        holds(&out.items, "ws"),
        [
            ("fresh-b", conflict, why("fresh-b").as_str()),
            ("fresh-e", conflict, why("fresh-e").as_str()),
        ]
    );
    Ok(())
}

/// Two downgrades that only land together do, although a third one has to stay. The smaller round
/// that lands a fourth one without its partner holds the first for good neither in the report nor
/// in the lock.
#[tokio::test]
async fn a_fix_keeps_downgrades_together_that_only_land_together() -> eyre::Result<()> {
    let script = LockScript {
        start: FRESH_PINS,
        pair: Some(["fresh-a", "fresh-d"]),
        observed: Some(("zz-nested", |lock| {
            let broken = fixed(lock).contains("fresh-c");
            Ok(broken.then(|| unresolvable("fresh-c")))
        })),
        ..LockScript::default()
    };
    let repo = observed_script(script)?;

    let out = repo.ws.fix(&RunOpts::default()).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    let ws = lock_of(&repo.root.join("ws"))?;
    let landed = ["fresh-a", "fresh-b", "fresh-d", "fresh-e"];
    assert_eq!(fixed(&ws), BTreeSet::from(landed));
    let rows = out.items.iter().filter_map(UpgradeRow::change);
    let mut applied: Vec<&str> = rows
        .filter(|item| item.project == "ws" && item.applied)
        .map(|item| item.name.as_str())
        .collect();
    applied.sort_unstable();
    assert_eq!(applied, landed);
    let held: Vec<&str> = holds(&out.items, "ws").iter().map(|hold| hold.0).collect();
    assert_eq!(held, ["fresh-c"]);
    Ok(())
}

/// The `fix` pass over a lock the run refreshed is judged by the other locks too: what the refresh
/// moved to a too fresh version stays there, held, when the downgrade would break one of them.
#[tokio::test]
async fn a_fix_after_a_refresh_another_lock_cannot_resolve_is_held() -> eyre::Result<()> {
    let staling = |root: &Utf8PathBuf| Staling::OnApply {
        applied_in: root.join("aa-fuzz"),
        stales: root.join("ws"),
    };
    let script = LockScript {
        start: &[Pin {
            name: "moved",
            version: "3.0.0",
        }],
        refresh: &[Pin {
            name: "moved",
            version: "3.2.0",
        }],
        observed: Some(("aa-fuzz", |lock| {
            let broken = lock.get("moved").is_some_and(|version| version == "3.1.0");
            Ok(broken.then(|| unresolvable("moved")))
        })),
        ..LockScript::default()
    };
    let repo = scripted_repo(["aa-fuzz", "ws"], staling, script)?;

    let out = repo.ws.upgrade(&RunOpts::default()).await;

    assert_eq!(refreshes(&repo)?, [repo.root.join("ws")]);
    let ws = lock_of(&repo.root.join("ws"))?;
    assert_eq!(ws.get("moved").map(String::as_str), Some("3.2.0"));
    let held: Vec<&str> = holds(&out.items, "ws").iter().map(|hold| hold.0).collect();
    assert_eq!(held, ["moved"], "{:?}", out.items);
    Ok(())
}

/// A check of another project's lock that cannot run says nothing about the change, so it is an
/// error and never a hold, and the project keeps its lock.
#[tokio::test]
async fn a_check_of_another_lock_that_cannot_run_is_an_error() -> eyre::Result<()> {
    let repo = observed_repo(FRESH_PINS, |_| {
        Err(CoreError::Filesystem("no space left on device".to_owned()))
    })?;

    let before = lock_of(&repo.root.join("ws"))?;
    let opts = RunOpts::default();
    for out in [repo.ws.upgrade(&opts).await, repo.ws.fix(&opts).await] {
        let of_rows = out.items.iter().filter_map(UpgradeRow::change);
        let of_rows = of_rows.filter_map(|item| item.error.as_ref());
        let errors: BTreeSet<_> = out
            .errors
            .iter()
            .chain(of_rows)
            .map(|error| (error.project.as_deref(), error.message.as_str()))
            .collect();
        let expected = (Some("ws"), "filesystem error: no space left on device");
        assert_eq!(errors, BTreeSet::from([expected]));
        assert_eq!(holds(&out.items, "ws"), []);
        assert_eq!(lock_of(&repo.root.join("ws"))?, before);
    }
    Ok(())
}

/// A lock an earlier project's edit left unresolvable that no refresh repairs fails its project:
/// the run's lock status says stale rather than re-verified, and the error names the lock and the
/// input that changed under it.
#[tokio::test]
async fn a_lock_no_refresh_repairs_reports_the_run_stale() -> eyre::Result<()> {
    let repo = repo(["ws", "zz-nested"], |root| Staling::ConflictOnApply {
        applied_in: root.join("ws"),
        conflicts: root.join("zz-nested"),
        input: root.join("shared.toml"),
        writes_input: true,
    })?;
    std::fs::write(repo.root.join("shared.toml"), "dep = \"1\"\n")?;
    std::fs::write(repo.root.join("zz-nested").join("unrepairable"), "")?;

    let out = repo.ws.upgrade(&RunOpts::default()).await;

    assert_eq!(out.meta.lock_status, Some(LockStatus::Stale));
    let [error] = out.errors.as_slice() else {
        panic!(
            "the unrepaired lock fails its project once: {:?}",
            out.errors
        );
    };
    assert_eq!(error.project.as_deref(), Some("zz-nested"));
    assert!(
        error.message.starts_with(
            "zz-nested/lock could not be refreshed after shared.toml changed during the run: "
        ),
        "{error:?}"
    );
    Ok(())
}

/// The later project stops resolving only after its own turn: the re-probe once the lanes finish
/// finds it, and its project runs again behind the conflicted refresh.
#[tokio::test]
async fn a_lock_a_later_projects_edit_left_unresolvable_is_refreshed_after_the_lanes()
-> eyre::Result<()> {
    let repo = repo(["aa-nested", "ws"], |root| Staling::ConflictOnApply {
        applied_in: root.join("ws"),
        conflicts: root.join("aa-nested"),
        input: root.join("shared.toml"),
        writes_input: true,
    })?;
    std::fs::write(repo.root.join("shared.toml"), "dep = \"1\"\n")?;

    let out = repo.ws.upgrade(&RunOpts::default()).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(stale_lock_projects(&out.warnings), ["aa-nested"]);
    assert_eq!(conflict_refreshes(&repo)?, [repo.root.join("aa-nested")]);
    Ok(())
}

/// A lock that stops resolving although nothing it resolves against changed is not the run's
/// doing, so it gets no refresh of any kind.
#[tokio::test]
async fn an_unresolvable_lock_whose_inputs_did_not_change_is_not_refreshed() -> eyre::Result<()> {
    let repo = repo(["ws", "zz-nested"], |root| Staling::ConflictOnApply {
        applied_in: root.join("ws"),
        conflicts: root.join("zz-nested"),
        input: root.join("shared.toml"),
        writes_input: false,
    })?;
    std::fs::write(repo.root.join("shared.toml"), "dep = \"1\"\n")?;

    let out = repo.ws.upgrade(&RunOpts::default()).await;

    assert_eq!(conflict_refreshes(&repo)?, [] as [Utf8PathBuf; 0]);
    assert_eq!(refreshes(&repo)?, [] as [Utf8PathBuf; 0]);
    assert!(
        stale_lock_projects(&out.warnings).is_empty(),
        "{:?}",
        out.warnings
    );
    Ok(())
}

/// A feed with one advisory, `GHSA-FIX`, against `fixed`: its 1.0.0 is the fix, and its 1.1.0 is
/// affected again.
struct FixedAtOne;

#[async_trait]
impl AdvisorySource for FixedAtOne {
    fn id(&self) -> AdvisorySourceId {
        AdvisorySourceId("osv")
    }

    async fn advisories(
        &self,
        _ecosystem: &str,
        packages: &[String],
    ) -> cooldown_core::Result<AdvisoryFetch> {
        let advisory = RawAdvisory {
            id: "GHSA-FIX".to_owned(),
            aliases: Vec::new(),
            severity: AdvisorySeverity::High,
            withdrawn: false,
            summary: String::new(),
            ranges: Vec::new(),
            affected_versions: vec!["1.1.0".to_owned()],
            fixes: vec!["1.0.0".to_owned()],
        };
        Ok(AdvisoryFetch {
            packages: packages
                .iter()
                .filter(|package| *package == "fixed")
                .map(|package| PackageAdvisories {
                    package: package.clone(),
                    advisories: vec![advisory.clone()],
                })
                .collect(),
            stale: false,
        })
    }
}

/// A move off a fix that a rerun makes is warned of at the run's end, once its pass's evidence
/// joined what the earlier passes left of the lock.
/// `fixed` starts on its affected 1.1.0, so the first pass leaves it; the rerun's refresh takes it
/// to the fix 1.0.0, and the rerun's upgrade moves it on to 1.1.0 again, which the lock keeps.
#[tokio::test]
async fn a_reruns_move_off_a_fix_is_warned_of_at_the_runs_end() -> eyre::Result<()> {
    let repo = advised_repo(
        ["aa-fuzz", "ws"],
        |root| Staling::OnApply {
            applied_in: root.join("ws"),
            stales: root.join("aa-fuzz"),
        },
        LockScript {
            start: &[Pin {
                name: "fixed",
                version: "1.1.0",
            }],
            refresh: &[Pin {
                name: "fixed",
                version: "1.0.0",
            }],
            ..LockScript::default()
        },
        Some(Arc::new(FixedAtOne)),
    )?;

    let out = repo.ws.upgrade(&RunOpts::default()).await;

    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(refreshes(&repo)?, [repo.root.join("aa-fuzz")]);
    assert_eq!(
        lock_of(&repo.root.join("aa-fuzz"))?
            .get("fixed")
            .map(String::as_str),
        Some("1.1.0")
    );
    // The rerun's move is the only one off the fix, and the lock the run leaves lost it.
    let rollbacks: Vec<(Option<&str>, &str)> = out
        .warnings
        .iter()
        .filter(|warning| warning.kind == DiagnosticKind::AdvisoryRollback)
        .map(|warning| (warning.project.as_deref(), warning.message.as_str()))
        .collect();
    assert_eq!(
        rollbacks,
        [(
            Some("aa-fuzz"),
            "the resolve moved fixed from 1.0.0 — the fix for GHSA-FIX — to 1.1.0, a version listed as affected again; the fix is no longer locked (pin or `baseline` it to keep it)"
        )]
    );
    Ok(())
}
