//! Exact `upgrade` and `fix` landings in a Yarn Classic project.
//!
//! Yarn Classic keeps the entry its lock records under a selector and resolves a selector it
//! lacks to the newest release the range admits, so no install alone lands a target below a
//! range's maximum.
//! A landing therefore runs in a copy of the project made as a Berry landing makes one
//! ([`verify::resolve_copy`]), in three steps:
//!
//! 1. every install declaration of the package in its declaring members is pinned to the exact
//!    target, and an install records the release's entry;
//! 2. the manifests are restored, and the starting lock gets that entry under each selector the
//!    declaring members request ([`classic_seed`]), a grouped key split so every other selector
//!    keeps its entry;
//! 3. a second install resolves what the target newly requires and prunes what nothing reaches.
//!
//! Yarn's configuration, environment, and credentials stay the user's: the copy keeps every rc
//! file where Yarn Classic looks for it.
//! Every Yarn process runs the admitted Yarn Classic itself, whatever a `yarn-path` names, skips
//! lifecycle scripts, nested installs' included, and writes file contents and directory entries
//! only in the copy's scratch directory, Yarn's own cache, and the devices Node opens
//! ([`confine`]).
//! A setting that sends such a write anywhere else fails the install, so the project gets neither
//! a `node_modules` folder nor `.yarn-integrity`, and no setting needs screening; where the writes
//! cannot be confined, or `YARN_CONFIG` names an rc file the copy cannot place, every candidate is
//! held before Yarn runs ([`declined`]).
//!
//! Each install runs with `--force` on a lock that starts with [`MARKER`], which Yarn drops
//! whenever it writes the lock, so a lock a setting such as `pure-lockfile` kept Yarn from writing
//! still carries it, and nothing is published from it.
//! The copy's lock is written back only once each declaring member binds the target in it, and
//! only while neither the lock nor any other input of the copy changed in the project meanwhile.

mod confine;
#[cfg(test)]
mod tests;

pub(super) use confine::available as confinement;

use super::mutate::{Manifests, pin_in_copy, write};
use super::verify::{self, Copied, ResolveCopy};
use super::{directory, executable};
use crate::apply::landing::CandidateRunner;
use crate::lock::ExactLanding;
use crate::lock::{
    MemberResolution, WorkspaceDialect, WorkspaceManifests, Yarn, YarnBindings, classic_seed,
    classic_selector,
};
use crate::manifest::workspaces::YarnEnvironment;
use crate::nodecmd::{EnvOverride, NodeCmd};
use crate::tool::miss_detail;
use crate::version::{RangeMatch, range_match};
use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{
    Change, CoreError, LockStatus, LockVerifyReport, Plan, Project, ProjectMutationFile,
    ProjectMutationState, Result, SkipReason, Skipped, ToolTermination, failure_detail,
};
use indoc::formatdoc;

/// The lockfile Yarn Classic reads and the landing writes back.
const LOCKFILE: &str = "yarn.lock";

/// The comment each install's lock starts with, which Yarn drops whenever it writes the lock.
const MARKER: &str = "# cooldown: Yarn has not written this lock";

/// The install both steps run: the lock written even when Yarn finds it current, no lifecycle
/// script, no prompt, and every message a JSON record, whatever an rc file selects, so an error
/// Yarn reports reads as one ([`complaints`]).
const INSTALL: [&str; 5] = [
    "install",
    "--force",
    "--ignore-scripts",
    "--non-interactive",
    "--json",
];

/// Why a landing holds every candidate before Yarn runs, or `None` when it lands them:
/// `confinement` says Yarn's writes cannot be confined here, or `YARN_CONFIG` names an rc file,
/// which Yarn reads relative to where it starts, a place the copy does not reproduce.
pub(super) fn declined(
    environment: &YarnEnvironment,
    confinement: std::result::Result<(), String>,
) -> Option<String> {
    if let Err(reason) = confinement {
        return Some(reason);
    }
    environment.variable("yarn_config").next().map(|_| {
        "cooldown lands no Yarn Classic version while `YARN_CONFIG` names an rc file, which the \
         copy it resolves in cannot reproduce"
            .to_string()
    })
}

/// The landing each candidate of a Classic apply runs.
pub(super) struct Landing<'a> {
    driver: &'a NodeCmd,
    /// Where copies are made, and the environment Yarn reads in them.
    context: verify::Context,
    /// Why every candidate is held before Yarn runs ([`declined`]), or `None`.
    declined: Option<String>,
    /// Yarn's default cache folder, which every Yarn run of the landing shares, or `None` for a
    /// cache in each copy's scratch directory ([`yarn_cache`]).
    cache: Option<Utf8PathBuf>,
}

impl<'a> Landing<'a> {
    /// A landing for a project whose source lies at `source_root`, or `None` when that is unknown.
    ///
    /// Only a landing that runs Yarn needs a cache, and Yarn's default one only where it is judged
    /// against the source: the root of a copy, such as a preview's, says nothing about it.
    pub(super) fn new(
        driver: &'a NodeCmd,
        context: verify::Context,
        declined: Option<String>,
        source_root: Option<&Utf8Path>,
    ) -> Self {
        let cache = match (&declined, source_root) {
            (None, Some(root)) => yarn_cache(&context.environment, root),
            _ => None,
        };
        Landing {
            driver,
            context,
            declined,
            cache,
        }
    }
}

#[async_trait]
impl CandidateRunner for Landing<'_> {
    /// A candidate is held where the landing declines every one ([`declined`]), when a declaring
    /// member requests no range that admits the target, and when seeding its selectors would move
    /// a binding the candidate does not own ([`conflict`]).
    fn hold(
        &self,
        project: &Project,
        plan: &Plan,
        change: &Change,
        lock: Option<&str>,
    ) -> Result<Option<Skipped>> {
        let skip = |detail: String| {
            Some(Skipped {
                change: change.clone(),
                reason: SkipReason::NotEligible,
                offending: Some(change.package.clone()),
                detail: Some(detail),
            })
        };
        if let Some(reason) = &self.declined {
            return Ok(skip(reason.clone()));
        }
        let Some(lock) = lock else {
            return Ok(skip(format!(
                "{LOCKFILE} is missing, and cooldown lands a Yarn Classic target only in a lock \
                 Yarn wrote"
            )));
        };
        let workspace = WorkspaceManifests::read(&project.root, WorkspaceDialect::Classic);
        Ok(match selectors(&workspace, change) {
            Ok(selectors) => conflict(lock, &workspace, plan, change, &selectors).and_then(skip),
            Err(reason) => skip(reason),
        })
    }

    /// Yarn's own errors, or the reason cooldown refused the landing, are what a reader needs to
    /// see why the candidate stayed where it was.
    fn skip_detail(&self, error: &CoreError) -> Option<String> {
        match error {
            CoreError::Tool { stderr, .. } => Some(format!("Yarn refused the landing: {stderr}")),
            CoreError::UnacceptableResolve(detail) => Some(detail.clone()),
            _ => None,
        }
    }

    /// The landing publishes the lock through `state`, which then holds exactly what the landing
    /// wrote.
    async fn land(
        &self,
        project: &Project,
        change: &Change,
        landing: &ExactLanding,
        state: &mut ProjectMutationState,
    ) -> Result<Result<()>> {
        if !matches!(landing, ExactLanding::Seeded) {
            return Err(CoreError::System(
                "a Yarn Classic landing seeds its selectors; it runs no other transaction".into(),
            ));
        }
        Ok(self.seed_target(project, change, state).await)
    }
}

impl Landing<'_> {
    /// Whether `project`'s lock is current, as Yarn Classic decides it by writing the lock: an
    /// install in a copy, run as a landing's installs are, that writes back the same entries
    /// proves it current, and one that writes other entries proves it stale.
    /// The entries are compared without the byte-order mark, line endings, comments, and blank
    /// lines, which Yarn rewrites on its own, the version stamps it may add among them.
    ///
    /// `yarn install --frozen-lockfile` decides no such thing: it accepts a lock that still records
    /// a dependency the manifests dropped, or a workspace member's old range.
    /// Yarn Classic fetches every package it installs, so under `offline` the lock is unknown, as it
    /// is wherever a landing is declined ([`declined`]), the project may run another Yarn than
    /// Yarn Classic, or Yarn reaches no lock or reports an error.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::LockUnreadable`] when the lock cannot be read, and the errors of
    /// copying the project, such as a filesystem error.
    pub(super) async fn lock_current(
        &self,
        project: &Project,
        offline: bool,
    ) -> Result<LockVerifyReport> {
        let unknown = |reason: &str| LockVerifyReport {
            status: LockStatus::Unknown,
            detail: format!("{LOCKFILE} currency cannot be verified: {reason}"),
        };
        if let Some(reason) = &self.declined {
            return Ok(unknown(reason));
        }
        if offline {
            return Ok(unknown(
                "Yarn Classic fetches every package to write the lock, which `--offline` rules out",
            ));
        }
        // A Berry release the manifest declares, or a launcher an rc file names, would run instead.
        if let Err(refusal) = executable::ensure_classic_declared(&project.root) {
            return Ok(unknown(&refusal.to_string()));
        }
        if let Some(file) = launcher_rc_files(&project.root, &self.context.environment)
            .into_iter()
            .find(|file| std::fs::read(file).is_ok_and(|rc| may_redirect(&rc)))
        {
            return Ok(unknown(&format!(
                "{file} may send Yarn to a launcher of its own, which may be no Yarn Classic"
            )));
        }
        let path = project.root.join(LOCKFILE);
        let lock = std::fs::read_to_string(&path)
            .map_err(|err| CoreError::LockUnreadable(format!("{path}: {err}")))?;
        let copy = match verify::resolve_copy(project, &lock, &self.context)? {
            Copied::Ready(copy) => copy,
            Copied::Declined(reason) => return Ok(unknown(&reason)),
        };
        let installed = match self.check_workspaces(&copy).await {
            Ok(()) => self.classic_install(&copy, &lock).await,
            Err(error) => Err(error),
        };
        let written = match installed {
            Ok(written) => written,
            Err(
                CoreError::Tool { stderr: reason, .. }
                | CoreError::UnacceptableResolve(reason)
                | CoreError::System(reason),
            ) => return Ok(unknown(&reason)),
            Err(other) => return Err(other),
        };
        // Yarn judged the project as it was when the copy was made.
        if verify::live_digest(project, &self.context)?.as_ref() != Some(&copy.digest) {
            return Ok(unknown("its inputs changed while Yarn checked it"));
        }
        Ok(if entries(&written) == entries(&lock) {
            LockVerifyReport {
                status: LockStatus::Current,
                detail: format!("{LOCKFILE} is current"),
            }
        } else {
            LockVerifyReport {
                status: LockStatus::Stale,
                detail: format!(
                    "{LOCKFILE} is stale in {root}: Yarn Classic rewrites it from the manifests",
                    root = project.root
                ),
            }
        })
    }

    /// Runs [`Self::install`] on `lock` in `copy` once the Yarn there proves to be Yarn Classic.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::System`] when the Yarn found is no Yarn Classic, and the errors of
    /// [`Self::install`].
    async fn classic_install(&self, copy: &ResolveCopy, lock: &str) -> Result<String> {
        let version = self.yarn(copy, &["--version"]).await?;
        let version = String::from_utf8_lossy(&version.stdout);
        if !version.trim().starts_with("1.") {
            return Err(executable::classic_lock_refused(&format!(
                "`{yarn}` runs Yarn {version}",
                yarn = self.driver.program(),
                version = version.trim()
            )));
        }
        self.install(copy, lock).await
    }

    /// Lands `change` in a copy of `project` and publishes the copy's lock through `owned`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Tool`] when Yarn fails, and [`CoreError::UnacceptableResolve`] when an
    /// install leaves the lock unwritten, the pinned one records no entry for the target, or a
    /// declaring member does not bind the target after the seeded one, each leaving the project
    /// untouched; [`CoreError::LockConflict`] when an input of the copy changed in the project
    /// while the copy resolved; and [`CoreError::System`] or [`CoreError::LockUnreadable`] when
    /// the Yarn found is no Yarn Classic, the project cannot be copied, or its lock cannot be
    /// seeded.
    async fn seed_target(
        &self,
        project: &Project,
        change: &Change,
        owned: &mut ProjectMutationState,
    ) -> Result<()> {
        let name = change.package.name.as_str();
        let to = change.to.as_str();
        let workspace = WorkspaceManifests::read(&project.root, WorkspaceDialect::Classic);
        let selectors = selectors(&workspace, change).map_err(CoreError::UnacceptableResolve)?;
        let lock_path = Utf8Path::new(LOCKFILE);
        // The publish below refuses to write once any file differs from `owned`, so this is the
        // lock the landing starts from.
        let started = owned
            .files()
            .iter()
            .find(|file| file.path() == lock_path)
            .and_then(ProjectMutationFile::contents)
            .and_then(|lock| std::str::from_utf8(lock).ok())
            .ok_or_else(|| {
                let path = project.root.join(lock_path);
                CoreError::LockUnreadable(format!("{path} is missing or not UTF-8"))
            })?
            .to_owned();
        let copy = match verify::resolve_copy(project, &started, &self.context)? {
            Copied::Ready(copy) => copy,
            Copied::Declined(reason) => {
                return Err(CoreError::System(format!(
                    "cooldown cannot copy {root} to resolve in: {reason}",
                    root = project.root
                )));
            }
        };
        // Pinned install, which records the target's entry
        self.check_workspaces(&copy).await?;
        let manifests = Manifests::take(&copy.copy_root)?;
        pin_in_copy(&copy.copy_root, change)?;
        let pinned_lock = self.classic_install(&copy, &started).await?;
        let pinned = format!("{name}@{to}");
        let entry = classic_seed::entry(&pinned_lock, &pinned).ok_or_else(|| {
            CoreError::UnacceptableResolve(format!("Yarn recorded no entry for {pinned}"))
        })?;
        manifests.restore()?;

        // Seeded install, which resolves what the target requires
        let seeded = classic_seed::seed(&started, &selectors, &entry).ok_or_else(|| {
            CoreError::LockUnreadable(format!(
                "{LOCKFILE} holds an entry Yarn Classic's reader does not read"
            ))
        })?;
        let settled = self.install(&copy, &seeded).await?;
        let reached = YarnBindings::read(&settled, &workspace).is_some_and(|bindings| {
            change
                .members
                .iter()
                .map(|member| member.path.as_str())
                .all(|member| bindings.resolution(member, name) == MemberResolution::Resolved(to))
        });
        if !reached {
            let detail = miss_detail::<Yarn>(&settled, Some(&workspace), change);
            return Err(CoreError::UnacceptableResolve(detail));
        }

        // The copy resolved the project as it was when it was made; an input that changed since
        // then is someone else's change, which the landing must neither overwrite nor ignore.
        if verify::live_digest(project, &self.context)?.as_ref() != Some(&copy.digest) {
            return Err(CoreError::LockConflict(format!(
                "the inputs of {LOCKFILE} changed while cooldown resolved {pinned} in a copy, so \
                 the lock was left as it is; re-run once they have settled"
            )));
        }
        owned.write_owned(lock_path, settled.as_bytes())
    }

    /// Runs Yarn Classic's install in `copy` on `lock`, marked as unwritten ([`MARKER`]), and
    /// returns the lock Yarn wrote.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Tool`] when the install fails, and [`CoreError::UnacceptableResolve`]
    /// when it reports an error or exits without writing the lock.
    async fn install(&self, copy: &ResolveCopy, lock: &str) -> Result<String> {
        let path = copy.copy_root.join(LOCKFILE);
        // Yarn reads a byte-order mark only at the very start.
        let (mark, body) = match lock.strip_prefix('\u{feff}') {
            Some(body) => ("\u{feff}", body),
            None => ("", lock),
        };
        write(
            &path,
            formatdoc! {"
            {mark}{MARKER}
            {body}"}
            .as_bytes(),
        )?;
        let output = self.yarn(copy, &INSTALL).await?;
        // Yarn can report an error, such as a package it failed to fetch, and still exit 0 with
        // the entry it could not complete written back as it was.
        let reported = complaints(&String::from_utf8_lossy(&output.stderr));
        if !reported.is_empty() {
            return Err(CoreError::UnacceptableResolve(format!(
                "Yarn reported {reported} and exited as if it had succeeded, so its {LOCKFILE} is \
                 not trusted",
                reported = verify::relabel(&reported.join("; "), &copy.copy_root)
            )));
        }
        match std::fs::read_to_string(&path) {
            Ok(written) if !written.contains(MARKER) => Ok(written),
            _ => Err(CoreError::UnacceptableResolve(format!(
                "Yarn exited without writing {LOCKFILE}, as a setting such as `pure-lockfile` \
                 makes it, so the landing left the lock as it was"
            ))),
        }
    }

    async fn check_workspaces(&self, copy: &ResolveCopy) -> Result<()> {
        copy.workspace_coverage(|| async {
            let output = self
                .yarn(copy, &["--offline", "--json", "workspaces", "info"])
                .await?;
            verify::classic_locations(&String::from_utf8_lossy(&output.stdout))
                .map_err(CoreError::UnacceptableResolve)
        })
        .await
    }

    /// Runs the admitted Yarn Classic itself with `args` in `copy`, whatever a `yarn-path` names,
    /// with lifecycle scripts off for every install it starts, its temporary files in the scratch
    /// directory, its cache in the landing's cache folder or the scratch directory, and its writes
    /// confined to those and the devices Node opens ([`confine`]), and returns its output.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Tool`] with Yarn's output, its paths relative to the project, when
    /// Yarn fails, [`CoreError::ToolSpawn`] when it cannot be spawned, and
    /// [`CoreError::System`] when its writes cannot be confined.
    async fn yarn(&self, copy: &ResolveCopy, args: &[&str]) -> Result<std::process::Output> {
        let scratch = copy.scratch();
        let temporary = scratch.join("tmp");
        std::fs::create_dir_all(&temporary)?;
        let mut overrides = vec![
            EnvOverride {
                name: "YARN_IGNORE_PATH",
                value: "1".into(),
            },
            // The git fetcher's nested install takes no `--ignore-scripts` from the outer one.
            EnvOverride {
                name: "YARN_IGNORE_SCRIPTS",
                value: "true".into(),
            },
            EnvOverride {
                name: "TMPDIR",
                value: temporary.into_string().into(),
            },
            // Node's own warnings would be the only lines on standard error that are no JSON
            // record of Yarn's.
            EnvOverride {
                name: "NODE_NO_WARNINGS",
                value: "1".into(),
            },
        ];
        let cache = self.cache.clone().unwrap_or_else(|| scratch.join("cache"));
        overrides.push(EnvOverride {
            name: "YARN_CACHE_FOLDER",
            value: cache.clone().into_string().into(),
        });
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        let program = self.driver.program();
        let command = self.driver.command(&copy.copy_root, &args, &overrides);
        let mut command = confine::command(command, scratch, &cache)?;
        let output = cooldown_adapter_util::supervised_output(&mut command, program, || {
            format!("{program} {}", args.join(" "))
        })
        .await?;
        if !output.status.success() {
            let reported = complaints(&String::from_utf8_lossy(&output.stderr));
            let detail = if reported.is_empty() {
                failure_detail(&output)
            } else {
                reported.join("; ")
            };
            return Err(CoreError::Tool {
                tool: program.to_string(),
                termination: ToolTermination::from_exit_status(output.status),
                stderr: verify::relabel(&detail, &copy.copy_root),
            });
        }
        Ok(output)
    }
}

/// The entries of a Classic `lock`: its lines without the byte-order mark, line endings,
/// comments, and blank lines.
fn entries(lock: &str) -> Vec<&str> {
    lock.trim_start_matches('\u{feff}')
        .lines()
        .filter(|line| {
            let line = line.trim();
            !line.is_empty() && !line.starts_with('#')
        })
        .collect()
}

/// What Yarn's JSON reporter wrote to `stderr` other than warnings: the first line of each error
/// it reported, and every line that is no record of Yarn's at all.
fn complaints(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .filter(|line| !line.trim().is_empty() && !confine::is_launcher_notice(line.trim()))
        .filter_map(|line| {
            let record = serde_json::from_str::<serde_json::Value>(line).ok();
            match record
                .as_ref()
                .and_then(|record| record.get("type")?.as_str())
            {
                Some("warning") => None,
                Some("error") => Some(
                    record
                        .as_ref()
                        .and_then(|record| record.get("data")?.as_str())
                        .and_then(|data| data.lines().next())
                        .unwrap_or(line)
                        .to_owned(),
                ),
                _ => Some(line.to_owned()),
            }
        })
        .collect()
}

/// Whether the rc file `rc` may set Yarn Classic's launcher's `yarn-path` (or `yarnPath`): it names
/// the setting, or holds an escape, which could spell it, read as Yarn reads it, lossily as UTF-8.
fn may_redirect(rc: &[u8]) -> bool {
    let text = String::from_utf8_lossy(rc);
    text.contains("yarn-path") || text.contains("yarnPath") || text.contains('\\')
}

/// Every rc file Yarn Classic's launcher reads a `yarn-path` (or `yarnPath`) from when it starts in
/// `root`, as Yarn 1.22.22 lists them: `/etc`, the user's configuration directories and home, and
/// `root` and every directory above it, each `.yarnrc` with its `.yarnrc.yml`.
///
/// `YARN_CONFIG`, the one further file, declines the check before ([`declined`]).
pub(super) fn launcher_rc_files(
    root: &Utf8Path,
    environment: &YarnEnvironment,
) -> Vec<Utf8PathBuf> {
    let mut files = vec![
        Utf8PathBuf::from("/etc/yarn/config"),
        Utf8PathBuf::from("/etc/yarnrc"),
    ];
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME")
        .and_then(|config| Utf8PathBuf::from_path_buf(config.into()).ok())
    {
        files.push(config.join("yarn"));
    }
    if let Some(home) = &environment.home {
        let config = home.join(".config").join("yarn");
        files.extend([
            config.join("config"),
            config,
            home.join(".yarn").join("config"),
        ]);
    }
    let rc_directories = environment.home.iter().map(Utf8PathBuf::as_path);
    for directory in rc_directories.chain(root.ancestors()) {
        files.extend([directory.join(".yarnrc"), directory.join(".yarnrc.yml")]);
    }
    files
}

/// Yarn Classic's platform cache folder, resolved through every symbolic link and created when
/// missing, or `None` when a landing must
/// not write there: it cannot be resolved, or it lies inside the source project at `root` or
/// holds it.
///
/// The folder is created only below a directory that resolves outside the project.
fn yarn_cache(environment: &YarnEnvironment, root: &Utf8Path) -> Option<Utf8PathBuf> {
    let (caches, name) = if let Some(caches) = &environment.xdg_cache_home {
        (caches.clone(), "yarn")
    } else {
        let home = environment.home.as_ref()?;
        std::cfg_select! {
            target_os = "macos" => { (home.join("Library/Caches"), "Yarn") }
            _ => { (home.join(".cache"), "yarn") }
        }
    };
    let root = root.canonicalize_utf8().ok()?;
    let clear =
        |path: &Utf8Path| !directory::contains(&root, path) && !directory::contains(path, &root);
    let cache = caches.canonicalize_utf8().ok()?.join(name);
    if !clear(&cache) {
        return None;
    }
    std::fs::create_dir_all(&cache).ok()?;
    let cache = cache.canonicalize_utf8().ok()?;
    clear(&cache).then_some(cache)
}

/// The selectors `change`'s declaring members request, as the lock keys them (`chalk@^4.0.0`), or
/// why no landing can bind them to the target.
///
/// Only a range that admits the target qualifies, since Yarn reuses whatever entry seeding gives a
/// selector, a tag or a protocol reference included.
fn selectors(
    workspace: &WorkspaceManifests,
    change: &Change,
) -> std::result::Result<Vec<String>, String> {
    let name = change.package.name.as_str();
    let to = change.to.as_str();
    if let Some(reason) = workspace.unavailable_reason() {
        return Err(format!(
            "cooldown cannot read which selector each member requests for {name}: {reason}"
        ));
    }
    let mut selectors = Vec::new();
    for member in change.members.iter().map(|member| member.path.as_str()) {
        let Some(selector) = classic_selector(workspace, member, name) else {
            return Err(format!("{member} declares no install range of {name}"));
        };
        if range_match(selector, to) != RangeMatch::Matches {
            return Err(format!(
                "{member} declares {name} as `{selector}`, no range that admits {to}"
            ));
        }
        let selector = format!("{name}@{selector}");
        if !selectors.contains(&selector) {
            selectors.push(selector);
        }
    }
    Ok(selectors)
}

/// Why seeding `selectors` into `lock` would move a binding `change` does not own, or `None`.
///
/// A Classic selector names one entry for the whole workspace: one that binds another copy than
/// the candidate's carries that copy's other dependents along, and one an excluded member requests
/// moves that member too.
fn conflict(
    lock: &str,
    workspace: &WorkspaceManifests,
    plan: &Plan,
    change: &Change,
    selectors: &[String],
) -> Option<String> {
    let name = change.package.name.as_str();
    let Some(bindings) = YarnBindings::read(lock, workspace) else {
        return Some(format!(
            "cooldown cannot read which copy of {name} each member's selector binds"
        ));
    };
    for member in change.members.iter().map(|member| member.path.as_str()) {
        if let Some(version) = bindings.bound_version(member, name)
            && version != change.from.as_str()
            && version != change.to.as_str()
        {
            return Some(format!(
                "{member}'s selector binds {name}@{version}, a copy this landing does not own"
            ));
        }
    }
    plan.excluded_members.iter().find_map(|excluded| {
        let selector = classic_selector(workspace, &excluded.path, name)?;
        selectors.contains(&format!("{name}@{selector}")).then(|| {
            format!(
                "the excluded member {path} requests the same `{name}@{selector}`, which Yarn \
                     binds once for the whole workspace",
                path = excluded.path
            )
        })
    })
}
