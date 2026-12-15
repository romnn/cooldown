//! One-candidate manifest authorization, resolver execution, and cutoff fallback.

use crate::lock::{ExactLanding, NodeLock, PreservingPin};
use crate::manifest;
use crate::nodecmd::NodeCmd;
use crate::pins::{AuthorizedPins, ManifestEdits};
use crate::version;
use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{
    Change, CoreError, Plan, Project, ProjectMutationFile, ProjectMutationState, Result,
    RewriteMode, Skipped,
};

#[async_trait]
pub(crate) trait CandidateCommand {
    async fn run_candidate(&self, root: &Utf8Path, args: &[String]) -> Result<()>;
}

#[async_trait]
impl CandidateCommand for NodeCmd {
    async fn run_candidate(&self, root: &Utf8Path, args: &[String]) -> Result<()> {
        self.run(root, args).await
    }
}

/// How the per-package apply runs each candidate's landing transaction.
///
/// [`NodeCmd`] runs the transaction [`candidate_landing`] planned with the manager's own commands.
/// A manager whose exact landing needs more than commands in the project, such as either Yarn's
/// descriptor seeding ([`ExactLanding::Seeded`]), brings its own runner.
#[async_trait]
pub(crate) trait CandidateRunner: Send + Sync {
    /// The row that skips `change` before its landing runs, or `None` to land it.
    ///
    /// It is asked once the change's authorized manifest edits are written, with `lock` the
    /// candidate's starting lock, and the caller restores those edits when it skips, from the
    /// state cooldown's own edits left.
    /// The caller redacts URL credentials from the row's detail.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] when the manifests or the lock cannot be read.
    fn hold(
        &self,
        _project: &Project,
        _plan: &Plan,
        _change: &Change,
        _lock: Option<&str>,
    ) -> Result<Option<Skipped>> {
        Ok(None)
    }

    /// The detail of the row that skips a candidate whose landing failed with `error`, or `None`
    /// for the row's own wording.
    ///
    /// The caller redacts URL credentials from it, so it may quote the tool's output as it is.
    fn skip_detail(&self, _error: &CoreError) -> Option<String> {
        None
    }

    /// Runs `landing` for `change` from `state`, the apply's state once cooldown's own edits for
    /// it were written, and returns the landing's own result.
    ///
    /// `state` advances only through the landing's own checked writes, or what a command it runs
    /// in place wrote to the files that command may write ([`ProjectMutationState::run_native`]),
    /// so the rollback never takes a change someone else made meanwhile for its own.
    /// It holds what the landing left on every exit, an error's included.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] when a file changed in a way the landing does not explain, or a
    /// file cannot be read; a failed resolver is the step's own result.
    async fn land(
        &self,
        project: &Project,
        change: &Change,
        landing: &ExactLanding,
        state: &mut ProjectMutationState,
    ) -> Result<Result<()>>;
}

#[async_trait]
impl CandidateRunner for NodeCmd {
    async fn land(
        &self,
        project: &Project,
        change: &Change,
        landing: &ExactLanding,
        state: &mut ProjectMutationState,
    ) -> Result<Result<()>> {
        run_candidate_landing_with(self, project, change, landing, state).await
    }
}

/// What [`candidate_landing`] decided for one candidate.
pub(crate) enum LandingPlan {
    /// Land the candidate through this transaction, once cooldown wrote its authorized manifest
    /// edits.
    Land {
        landing: ExactLanding,
        /// The exact pins the widen rewrote with the user's authority, which the settled lock is
        /// judged against instead of the baseline pins.
        authorized: AuthorizedPins,
        /// Every declaration the widen rewrote, authorized pin or not: the selectors the settled
        /// lock was resolved under.
        edits: ManifestEdits,
    },
    /// No manifest declares the dependency, so nothing may be written for it.
    NotEligible,
    /// An exact install-field pin excludes the target ([`holds_exact_pins`]), and nothing was
    /// written.
    PinHeld {
        /// The row naming the pin and the authority that would rewrite it.
        detail: String,
    },
}

/// Plans the manifest authorization and resolver command for one candidate, writing the authorized
/// edits through `state`.
///
/// A candidate no manifest declares is not eligible, so adding a root dependency is not authorized.
/// A candidate without members falls back to the root manifest ([`manifest::manifest_rels`]), which
/// owns it only when the candidate is direct, so the caller rejects a transitive one first.
/// One whose declaring manifests hold an exact install-field pin excluding the target is held on
/// the pin, unless `mode` or `rewrite_pins` authorizes rewriting it ([`holds_exact_pins`]).
/// Eligibility depends on declarations rather than the files widening happened to modify.
/// A published-contract-only declaration deliberately has an empty write set but can still
/// authorize an exact lock move.
///
/// Only `mode` and `rewrite_pins` authorize rewriting an exact pin ([`AuthorizedPins::record`]):
/// the shift chosen internally to steer the resync never does.
///
/// # Errors
///
/// Returns a [`CoreError`] when declarations cannot be inspected or authorized edits fail.
pub(crate) fn candidate_landing<L: NodeLock>(
    project: &Project,
    change: &Change,
    mode: RewriteMode,
    rewrite_pins: bool,
    state: &mut ProjectMutationState,
) -> Result<LandingPlan> {
    if holds_exact_pins(change, mode, rewrite_pins)
        && let Some(pin) = manifest::excluding_exact_pin(
            &project.root,
            &change.members,
            &change.package.name,
            change.to.as_str(),
        )
        .map_err(|unreadable| unreadable.error)?
    {
        return Ok(LandingPlan::PinHeld {
            detail: exact_pin_hold_detail(&pin, change),
        });
    }
    let declarations =
        manifest::declarations(&project.root, &change.members, &change.package.name)?;
    if declarations.absent() {
        return Ok(LandingPlan::NotEligible);
    }
    let before =
        absolute_cutoff_from_project(project.exclude_newer.as_deref(), jiff::Timestamp::now());
    let landing = L::exact_landing(
        &change.package.name,
        change.to.as_str(),
        before.as_deref(),
        declarations.pin_workspaces(),
    )
    .ok_or_else(|| {
        CoreError::System(format!(
            "{} lands candidates only through its joint resolve",
            L::BIN
        ))
    })?;
    let rewrite = manifest::widen_constraints(
        state,
        &change.members,
        &change.package.name,
        change.to.as_str(),
        mode,
    )?;
    let mut authorized = AuthorizedPins::default();
    authorized.record(change, mode, rewrite_pins, &rewrite);
    let mut edits = ManifestEdits::default();
    edits.record(&rewrite);
    if mode == RewriteMode::Auto
        && rewrite.modified.is_empty()
        && declarations.has_install()
        && matches!(landing, ExactLanding::Pin(_))
    {
        // The resync can select the old lock again when every install range remains compatible.
        // Shift those ranges only when no declaration needed widening.
        // If one did, its edit already steers the resync and every compatible sibling stays intact.
        let shifted = manifest::widen_constraints(
            state,
            &change.members,
            &change.package.name,
            change.to.as_str(),
            RewriteMode::Always,
        )?;
        authorized.record(change, mode, rewrite_pins, &shifted);
        edits.record(&shifted);
    }
    Ok(LandingPlan::Land {
        landing,
        authorized,
        edits,
    })
}

/// Reports whether the target satisfies every range declared by its possible owning manifests.
///
/// Every install field counts ([`manifest::declared_ranges`]): a manifest declaring the name in
/// `dependencies` and `devDependencies` must admit the target in both, since the widen rewrites
/// both.
/// An absent declaration returns `false`, making the caller rewrite rather than risk an inconsistent
/// lock.
pub(crate) fn target_in_declared_range(project: &Project, change: &Change) -> Result<bool> {
    let mut found = false;
    for manifest in candidate_manifests(project, change) {
        for range in manifest::declared_ranges(&manifest, &change.package.name)? {
            found = true;
            if !version::version_in_range(&range, change.to.as_str()) {
                return Ok(false);
            }
        }
    }
    Ok(found)
}

/// Whether the Auto apply holds `change` on an exact install-field pin excluding its target
/// ([`manifest::excluding_exact_pin`]) rather than rewriting the pin.
///
/// An exact pin is a deliberate choice, so only an explicit authority rewrites it: `--rewrite`
/// ([`RewriteMode::Always`]) for any move, or the plan's [`Plan::rewrite_pins`] for a downgrade.
/// A transitive copy has no declaring manifest, so it is never held this way.
///
/// [`Plan::rewrite_pins`]: cooldown_core::Plan::rewrite_pins
pub(crate) fn holds_exact_pins(change: &Change, mode: RewriteMode, rewrite_pins: bool) -> bool {
    mode == RewriteMode::Auto && change.direct && !(rewrite_pins && change.downgrade)
}

/// The detail of the hold [`holds_exact_pins`] imposes, naming the pin and the authority that
/// would rewrite it.
pub(crate) fn exact_pin_hold_detail(pin: &manifest::ExcludingPin, change: &Change) -> String {
    let manifest::ExcludingPin {
        manifest,
        field,
        range,
    } = pin;
    let remedy = if change.downgrade {
        "rerun fix with --downgrade-pinned to rewrite it, or edit the pin"
    } else {
        "pass --rewrite to rewrite it, or edit the pin"
    };
    format!(
        "the exact pin {range} in {field} of {manifest} excludes {}; {remedy}",
        change.to
    )
}

/// Returns the root and workspace-member manifests that may declare this dependency.
fn candidate_manifests(project: &Project, change: &Change) -> Vec<Utf8PathBuf> {
    manifest::manifest_rels(&change.members)
        .into_iter()
        .map(|rel| project.root.join(rel))
        .collect()
}

/// Converts a project cutoff into pnpm's rolling `minimumReleaseAge` minute count.
pub(crate) fn window_minutes_from_cutoff(
    cutoff: Option<&str>,
    now: jiff::Timestamp,
) -> Option<i64> {
    let cutoff = cutoff?.trim();
    if let Some((count, unit)) = cutoff.split_once(' ')
        && let Ok(count) = count.parse::<i64>()
    {
        let minutes = match unit.trim_end_matches('s') {
            "day" => count.checked_mul(24 * 60)?,
            "hour" => count.checked_mul(60)?,
            "minute" => count,
            "second" => count.checked_add(59)? / 60,
            _ => return None,
        };
        return (minutes > 0).then_some(minutes);
    }
    let instant: jiff::Timestamp = cutoff.parse().ok()?;
    let minutes = now.duration_since(instant).as_secs() / 60;
    (minutes > 0).then_some(minutes)
}

/// Converts a stable project cutoff into the absolute instant npm's `--before` option requires.
pub(crate) fn absolute_cutoff_from_project(
    cutoff: Option<&str>,
    now: jiff::Timestamp,
) -> Option<String> {
    let cutoff = cutoff?.trim();
    if let Ok(instant) = cutoff.parse::<jiff::Timestamp>() {
        return Some(instant.to_string());
    }
    let duration = cooldown_core::duration::parse_duration(cutoff).ok()?;
    now.checked_sub(duration)
        .ok()
        .map(|instant| instant.to_string())
}

/// Removes a command's `--before=` cutoff for one historical-tree fallback.
pub(crate) fn without_before(args: &[String]) -> Option<Vec<String>> {
    let filtered: Vec<String> = args
        .iter()
        .filter(|arg| !arg.starts_with("--before="))
        .cloned()
        .collect();
    (filtered.len() != args.len()).then_some(filtered)
}

/// Runs `landing` for `change` with `command` from `state`, the apply's state once cooldown's own
/// edits for the candidate were written, and returns the landing's own result.
///
/// Each command runs in the project through [`ProjectMutationState::run_native`], with the files
/// it may write: the exact pin the lock and the manifests it may save into, every other command
/// the lock alone.
/// `state` holds what the landing left on every exit, an error's included.
///
/// # Errors
///
/// Returns [`CoreError::LockConflict`] when a file changed in a way a command does not explain or
/// no longer holds what cooldown expects when the authorized manifests are put back, and a
/// filesystem error when a file cannot be read or restored.
pub(crate) async fn run_candidate_landing_with<C: CandidateCommand>(
    command: &C,
    project: &Project,
    change: &Change,
    landing: &ExactLanding,
    state: &mut ProjectMutationState,
) -> Result<Result<()>> {
    match landing {
        ExactLanding::Pin(pin) => run_pin_restore_resync(command, project, pin, state).await,
        ExactLanding::PinnedDeclarations { relock, lock } => {
            run_pinned_declarations(command, project, change, relock, lock, state).await
        }
        ExactLanding::Seeded => Err(CoreError::System(
            "a seeded landing runs only through its package manager's own runner".into(),
        )),
    }
}

/// Runs an exact pin that may save into `saves`, puts the authorized manifests back, and runs
/// `resync`.
///
/// A failed attempt that wrote nothing leaves `state` as it was, so the retry without npm's
/// `--before` cutoff starts from the same bytes, while one that left a change behind is a
/// conflict no retry runs over.
async fn run_pin_restore_resync<C: CandidateCommand>(
    command: &C,
    project: &Project,
    PreservingPin {
        pin,
        saves,
        resync,
        lock,
    }: &PreservingPin,
    state: &mut ProjectMutationState,
) -> Result<Result<()>> {
    let outputs: Vec<&Utf8Path> = std::iter::once(lock.as_path())
        .chain(saves.iter().map(Utf8PathBuf::as_path))
        .collect();
    // The bytes cooldown authorized in each manifest the pin may save into, which go back before
    // the resync; a save outside `state` stops the pin before it runs.
    let authorized: Vec<ProjectMutationFile> = saves
        .iter()
        .filter_map(|manifest| state.file(manifest).cloned())
        .collect();
    let mut result = state
        .run_native(
            &outputs,
            command.run_candidate(&project.root, pin),
            Result::is_ok,
        )
        .await?;
    let mut retried_without_cutoff = false;
    if matches!(result, Err(CoreError::Tool { .. }))
        && let Some(fallback) = without_before(pin)
    {
        // A baselined post-cutoff package can make npm's historical-tree resolve impossible.
        result = state
            .run_native(
                &outputs,
                command.run_candidate(&project.root, &fallback),
                Result::is_ok,
            )
            .await?;
        retried_without_cutoff = true;
    }
    if result.is_ok() {
        // The pin may have saved a range of its own, so the authorized bytes go back before the
        // resync recopies them into the lock.
        for manifest in &authorized {
            state.restore_file(manifest)?;
        }
        let resync = if retried_without_cutoff {
            without_before(resync).unwrap_or_else(|| resync.clone())
        } else {
            resync.clone()
        };
        result = state
            .run_native(
                &[lock],
                command.run_candidate(&project.root, &resync),
                Result::is_ok,
            )
            .await?;
    }
    Ok(result)
}

/// Pins every declaration of `change`'s name in its manifests to the exact target through
/// `state`, runs `relock`, puts the authorized manifests back, and, when the relock succeeded,
/// runs `relock` again to recopy them into the lock.
///
/// Cooldown owns every manifest write, so the manager writes the lock alone and a manifest it or
/// anyone else changes meanwhile is a conflict.
/// Every exit puts back each pinned manifest that still holds cooldown's pin before it reports,
/// and an exit before a successful relock also the lock that relock may have written from the
/// pins, so no temporary pin outlives the landing, even one a conflict ends.
async fn run_pinned_declarations<C: CandidateCommand>(
    command: &C,
    project: &Project,
    change: &Change,
    relock: &[String],
    lock: &Utf8Path,
    state: &mut ProjectMutationState,
) -> Result<Result<()>> {
    // The authorized bytes of each manifest the pins rewrite, beside its pinned text.
    let mut pins: Vec<(ProjectMutationFile, String)> = Vec::new();
    for rel in manifest::manifest_rels(&change.members) {
        let Some(file) = state.file(&rel) else {
            continue;
        };
        let Some(content) = file.contents() else {
            continue;
        };
        let content =
            std::str::from_utf8(content).map_err(|e| CoreError::Parse(format!("{rel}: {e}")))?;
        if let Some(pinned) =
            manifest::pin_declarations(content, &rel, &change.package.name, change.to.as_str())?
        {
            pins.push((file.clone(), pinned));
        }
    }
    let lock_preimage = state.file(lock).cloned();
    let relocked = match state.write_owned_all(
        pins.iter()
            .map(|(file, pinned)| (file.path(), pinned.as_bytes())),
    ) {
        Ok(()) => {
            state
                .run_native(
                    &[lock],
                    command.run_candidate(&project.root, relock),
                    Result::is_ok,
                )
                .await
        }
        Err(error) => Err(error),
    };
    let aborted = !matches!(relocked, Ok(Ok(())));
    let mut restored = Ok(());
    for file in pins
        .iter()
        .map(|(file, _)| file)
        .chain(lock_preimage.iter().filter(|_| aborted))
    {
        let attempt = state.restore_file(file);
        if restored.is_ok() {
            restored = attempt;
        }
    }
    let result = relocked?;
    restored?;
    if result.is_err() {
        return Ok(result);
    }
    state
        .run_native(
            &[lock],
            command.run_candidate(&project.root, relock),
            Result::is_ok,
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::Npm;
    use crate::registry::NPM;
    use color_eyre::eyre;
    use cooldown_core::{MemberRef, PackageId, ProjectMutationJournal, UpdateKind, Version};
    use std::sync::Mutex;

    fn change(name: &str, from: &str, to: &str) -> Change {
        Change {
            package: PackageId::new(Npm::ID, name, Some(NPM.to_string())),
            from: Version::new(from),
            to: Version::new(to),
            kind: UpdateKind::Minor,
            downgrade: false,
            direct: true,
            members: Vec::new(),
        }
    }

    /// A candidate's rollback restores its journal only while the state cooldown's own write left
    /// is live, so a change made over that write is refused and kept.
    #[test]
    fn candidate_restore_refuses_drift_after_the_owned_command() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = Utf8Path::from_path(directory.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        let relative = Utf8Path::new("package-lock.json");
        std::fs::write(root.join(relative), "original")?;
        let journal = ProjectMutationJournal::capture(root, [relative])?;
        let mut state = journal.state_for(&journal)?;
        state.write_owned(relative, b"candidate")?;
        std::fs::write(root.join(relative), "independent")?;

        let result = state.restore_journal(&journal);

        std::assert_matches!(result, Err(CoreError::LockConflict(_)));
        assert_eq!(std::fs::read_to_string(root.join(relative))?, "independent");
        Ok(())
    }

    /// The manifest a cutoff-fallback landing starts from, before cooldown's authorized edit.
    const BASELINE_MANIFEST: &str = r#"{"range":"baseline"}"#;

    /// The manifest cooldown authorizes for the candidate.
    const AUTHORIZED_MANIFEST: &str = r#"{"range":"authorized"}"#;

    /// The manifest a failed first attempt saves before it fails, when it does.
    const PARTIAL_SAVE: &str = r#"{"range":"first-attempt-save"}"#;

    /// npm's candidate commands for a landing whose first attempt fails on its `--before` cutoff:
    /// the retry saves a range of its own, and every command after the first checks that it starts
    /// from the authorized manifest.
    struct CutoffFallbackCommand {
        first_attempt_saves: bool,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl CutoffFallbackCommand {
        fn new(first_attempt_saves: bool) -> Self {
            CutoffFallbackCommand {
                first_attempt_saves,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> eyre::Result<Vec<Vec<String>>> {
            Ok(self
                .calls
                .lock()
                .map_err(|_| eyre::eyre!("candidate command call log was poisoned"))?
                .clone())
        }
    }

    #[async_trait]
    impl CandidateCommand for CutoffFallbackCommand {
        async fn run_candidate(&self, root: &Utf8Path, args: &[String]) -> Result<()> {
            let call_index = {
                let mut calls = self.calls.lock().map_err(|_| {
                    CoreError::Filesystem("candidate command call log was poisoned".to_string())
                })?;
                let index = calls.len();
                calls.push(args.to_vec());
                index
            };
            let manifest = root.join("package.json");
            match call_index {
                0 => {
                    if self.first_attempt_saves {
                        std::fs::write(&manifest, PARTIAL_SAVE)?;
                    }
                    Err(CoreError::Tool {
                        tool: "npm".to_string(),
                        termination: cooldown_core::ToolTermination::ExitCode(1),
                        stderr: "historical tree unavailable".to_string(),
                    })
                }
                1 => {
                    let live = std::fs::read_to_string(&manifest)?;
                    if live != AUTHORIZED_MANIFEST {
                        return Err(CoreError::System(format!(
                            "fallback saw `{live}` instead of the authorized manifest"
                        )));
                    }
                    std::fs::write(&manifest, r#"{"range":"fallback-pin-save"}"#)?;
                    Ok(())
                }
                2 => {
                    let live = std::fs::read_to_string(&manifest)?;
                    if live != AUTHORIZED_MANIFEST {
                        return Err(CoreError::System(format!(
                            "resync saw `{live}` instead of the authorized manifest"
                        )));
                    }
                    Ok(())
                }
                _ => Err(CoreError::System(
                    "candidate landing ran more commands than expected".to_string(),
                )),
            }
        }
    }

    /// The candidate state once cooldown wrote [`AUTHORIZED_MANIFEST`] over
    /// [`BASELINE_MANIFEST`], with no lock yet.
    fn authorized_state(root: &Utf8Path) -> eyre::Result<ProjectMutationState> {
        let manifest = Utf8Path::new("package.json");
        std::fs::write(root.join(manifest), BASELINE_MANIFEST)?;
        let journal = ProjectMutationJournal::capture(root, [manifest, Utf8Path::new(LOCK)])?;
        let mut state = journal.state_for(&journal)?;
        state.write_owned(manifest, AUTHORIZED_MANIFEST.as_bytes())?;
        Ok(state)
    }

    const LOCK: &str = "package-lock.json";

    fn pin_landing() -> ExactLanding {
        ExactLanding::Pin(PreservingPin {
            pin: vec!["install".to_string(), "--before=2026-01-01".to_string()],
            saves: vec![Utf8PathBuf::from("package.json")],
            resync: vec!["install".to_string(), "--before=2026-01-01".to_string()],
            lock: Utf8PathBuf::from(LOCK),
        })
    }

    fn fallback_project(root: &Utf8Path) -> Project {
        Project {
            root: root.to_owned(),
            manifest: root.join("package.json"),
            kind: Npm::ID,
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        }
    }

    /// The retried exact pin may save its own range, which is cooldown's to put back: the
    /// authorized bytes are restored against the pin's recorded save before the resync, which
    /// also runs without the cutoff.
    #[tokio::test]
    async fn a_retried_pin_restores_the_authorized_manifest_before_resync() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = Utf8Path::from_path(directory.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        let mut state = authorized_state(root)?;
        let command = CutoffFallbackCommand::new(false);

        run_candidate_landing_with(
            &command,
            &fallback_project(root),
            &change("nanoid", "3.1.0", "3.3.0"),
            &pin_landing(),
            &mut state,
        )
        .await??;

        assert_eq!(
            std::fs::read_to_string(root.join("package.json"))?,
            AUTHORIZED_MANIFEST
        );
        assert_eq!(
            state
                .file(Utf8Path::new("package.json"))
                .and_then(ProjectMutationFile::contents),
            Some(AUTHORIZED_MANIFEST.as_bytes())
        );
        let calls = command.calls()?;
        assert_eq!(calls.len(), 3);
        let fallback_and_resync = calls
            .get(1..)
            .ok_or_else(|| eyre::eyre!("fallback commands were not recorded"))?;
        assert!(
            fallback_and_resync
                .iter()
                .flatten()
                .all(|arg| !arg.starts_with("--before="))
        );
        Ok(())
    }

    /// A first attempt that saved a manifest and then failed may have been interrupted midway, so
    /// its save is no write of cooldown's: the landing stops with a conflict before any retry, and
    /// the save stays byte for byte.
    #[tokio::test]
    async fn a_failed_attempt_that_saved_a_manifest_is_a_conflict() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = Utf8Path::from_path(directory.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        let mut state = authorized_state(root)?;
        let command = CutoffFallbackCommand::new(true);

        let attempt = run_candidate_landing_with(
            &command,
            &fallback_project(root),
            &change("nanoid", "3.1.0", "3.3.0"),
            &pin_landing(),
            &mut state,
        )
        .await;

        let Err(error) = attempt else {
            eyre::bail!("the landing ran over the partial save");
        };
        std::assert_matches!(error, CoreError::LockConflict(_));
        assert_eq!(command.calls()?.len(), 1);
        assert_eq!(
            std::fs::read_to_string(root.join("package.json"))?,
            PARTIAL_SAVE
        );
        Ok(())
    }

    /// The lock npm's exact pin writes, which a later step's failure leaves in place.
    const PINNED_LOCK: &str = r#"{"pinned":true}"#;

    /// An exact pin that writes the lock and saves its own range, followed by a resync whose
    /// lifecycle hook edits the manifest, which no lock-only resync explains.
    struct PinThenEditingResync {
        calls: Mutex<usize>,
    }

    #[async_trait]
    impl CandidateCommand for PinThenEditingResync {
        async fn run_candidate(&self, root: &Utf8Path, _args: &[String]) -> Result<()> {
            let call = {
                let mut calls = self.calls.lock().map_err(|_| {
                    CoreError::Filesystem("candidate command call log was poisoned".to_string())
                })?;
                *calls += 1;
                *calls
            };
            if call == 1 {
                std::fs::write(root.join(LOCK), PINNED_LOCK)?;
                std::fs::write(root.join("package.json"), r#"{"range":"pin-save"}"#)?;
            } else {
                std::fs::write(root.join("package.json"), r#"{"range":"hook-edit"}"#)?;
            }
            Ok(())
        }
    }

    /// A landing that fails after its pin wrote the lock leaves the state expecting that lock, and
    /// the authorized manifest it put back, so a rollback takes the pin's write as cooldown's own
    /// instead of reporting it as someone else's change.
    #[tokio::test]
    async fn a_landing_that_fails_after_its_pin_keeps_the_pins_write() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = Utf8Path::from_path(directory.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        let mut state = authorized_state(root)?;
        let command = PinThenEditingResync {
            calls: Mutex::new(0),
        };

        let landed = run_candidate_landing_with(
            &command,
            &fallback_project(root),
            &change("nanoid", "3.1.0", "3.3.0"),
            &pin_landing(),
            &mut state,
        )
        .await;

        std::assert_matches!(landed, Err(CoreError::LockConflict(_)));
        assert_eq!(
            state
                .file(Utf8Path::new(LOCK))
                .and_then(ProjectMutationFile::contents),
            Some(PINNED_LOCK.as_bytes())
        );
        assert_eq!(
            state
                .file(Utf8Path::new("package.json"))
                .and_then(ProjectMutationFile::contents),
            Some(AUTHORIZED_MANIFEST.as_bytes())
        );
        Ok(())
    }

    #[test]
    fn window_minutes_from_cutoff_handles_spans_and_absolute_instants() -> eyre::Result<()> {
        let now: jiff::Timestamp = "2024-08-15T00:00:00Z".parse()?;
        // The application renders an age window as a relative span; each maps directly to minutes.
        assert_eq!(
            window_minutes_from_cutoff(Some("14 days"), now),
            Some(14 * 24 * 60)
        );
        assert_eq!(
            window_minutes_from_cutoff(Some("1 day"), now),
            Some(24 * 60)
        );
        assert_eq!(
            window_minutes_from_cutoff(Some("36 hours"), now),
            Some(36 * 60)
        );
        assert_eq!(window_minutes_from_cutoff(Some("1 hour"), now), Some(60));
        // Sub-minute ages round up so the cooldown is never silently disabled.
        assert_eq!(window_minutes_from_cutoff(Some("90 seconds"), now), Some(2));
        assert_eq!(window_minutes_from_cutoff(Some("30 seconds"), now), Some(1));
        // An absolute freeze instant converts to `now - instant` minutes (14 days here).
        assert_eq!(
            window_minutes_from_cutoff(Some("2024-08-01T00:00:00Z"), now),
            Some(14 * 24 * 60)
        );
        // A future instant (or no cutoff) excludes nothing → None.
        assert_eq!(
            window_minutes_from_cutoff(Some("2024-09-01T00:00:00Z"), now),
            None
        );
        assert_eq!(window_minutes_from_cutoff(None, now), None);
        Ok(())
    }

    #[test]
    fn absolute_cutoff_from_project_realizes_relative_windows_for_npm() -> eyre::Result<()> {
        let now: jiff::Timestamp = "2024-08-15T12:34:56Z".parse()?;

        assert_eq!(
            absolute_cutoff_from_project(Some("14 days"), now).as_deref(),
            Some("2024-08-01T12:34:56Z")
        );
        assert_eq!(
            absolute_cutoff_from_project(Some("90 seconds"), now).as_deref(),
            Some("2024-08-15T12:33:26Z")
        );
        assert_eq!(
            absolute_cutoff_from_project(Some("2024-07-01T00:00:00Z"), now).as_deref(),
            Some("2024-07-01T00:00:00Z")
        );
        assert_eq!(
            absolute_cutoff_from_project(Some("0 days"), now).as_deref(),
            Some("2024-08-15T12:34:56Z")
        );
        assert_eq!(absolute_cutoff_from_project(None, now), None);
        Ok(())
    }

    #[test]
    fn cutoff_fallback_removes_only_the_before_argument() {
        let args = vec![
            "install".to_string(),
            "eslint@10.6.0".to_string(),
            "--before=2026-06-30T00:00:00Z".to_string(),
            "--package-lock-only".to_string(),
        ];

        assert_eq!(
            without_before(&args),
            Some(vec![
                "install".to_string(),
                "eslint@10.6.0".to_string(),
                "--package-lock-only".to_string(),
            ])
        );
        assert_eq!(without_before(&["install".to_string()]), None);
    }

    /// A [`Project`] rooted in a temporary directory whose `package.json` declares `nanoid`.
    struct DeclaredProject {
        /// Owns the temporary root directory; dropping it deletes the project on disk, so it must
        /// stay bound for as long as the project is used.
        guard: tempfile::TempDir,
        /// The project whose root and manifest live inside the temporary directory.
        project: Project,
    }

    fn project_declaring(spec: &str) -> eyre::Result<DeclaredProject> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        std::fs::write(
            root.join("package.json"),
            format!(r#"{{ "dependencies": {{ "nanoid": "{spec}" }} }}"#),
        )?;
        let project = Project {
            root: root.clone(),
            kind: crate::lock::Pnpm::ID,
            manifest: root.join("package.json"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        Ok(DeclaredProject {
            guard: dir,
            project,
        })
    }

    #[test]
    fn resync_commands_refresh_locks_without_adding_dependencies() {
        assert_eq!(
            Npm::resync_args(None),
            [
                "install",
                "--package-lock-only",
                "--ignore-scripts",
                "--no-audit",
                "--no-fund"
            ]
        );
        // A Yarn Classic build installs the settled lock and refuses to rewrite it.
        assert_eq!(
            crate::lock::Yarn::build_args(None),
            ["install", "--frozen-lockfile"]
        );
    }

    #[test]
    fn npm_install_commands_apply_the_absolute_before_cutoff() {
        let before = Some("2024-08-01T00:00:00Z");

        assert_eq!(
            Npm::resync_args(before),
            [
                "install",
                "--package-lock-only",
                "--ignore-scripts",
                "--no-audit",
                "--no-fund",
                "--before=2024-08-01T00:00:00Z"
            ]
        );
        assert_eq!(
            Npm::pin_args("eslint", "10.6.0", before),
            [
                "install",
                "eslint@10.6.0",
                "--package-lock-only",
                "--no-audit",
                "--no-fund",
                "--before=2024-08-01T00:00:00Z"
            ]
        );
        assert_eq!(
            Npm::build_args(before),
            [
                "install",
                "--no-audit",
                "--no-fund",
                "--before=2024-08-01T00:00:00Z"
            ]
        );
    }

    /// The candidate state for `change` in `project` before cooldown's edits: its lock and every
    /// manifest the change may touch, as the per-package apply's candidate journal holds them.
    fn candidate_state<L: NodeLock>(
        project: &Project,
        change: &Change,
    ) -> eyre::Result<ProjectMutationState> {
        let journal = ProjectMutationJournal::capture(
            &project.root,
            std::iter::once(Utf8PathBuf::from(L::LOCKFILE))
                .chain(manifest::manifest_rels(&change.members)),
        )?;
        Ok(journal.state_for(&journal)?)
    }

    /// Plans `change`'s landing in `project` as the per-package apply does.
    fn landing_plan<L: NodeLock>(
        project: &Project,
        change: &Change,
        mode: RewriteMode,
        rewrite_pins: bool,
    ) -> eyre::Result<LandingPlan> {
        let mut state = candidate_state::<L>(project, change)?;
        Ok(candidate_landing::<L>(
            project,
            change,
            mode,
            rewrite_pins,
            &mut state,
        )?)
    }

    /// An exact pin that saves a range of its own over the manifest, as npm's
    /// `install <name>@<version>` does.
    struct SavingPin;

    #[async_trait]
    impl CandidateCommand for SavingPin {
        async fn run_candidate(&self, root: &Utf8Path, args: &[String]) -> Result<()> {
            if args.iter().any(|arg| arg == "nanoid@5.1.11") {
                std::fs::write(
                    root.join("package.json"),
                    r#"{ "dependencies": { "nanoid": "^5.1.11-overwritten" } }"#,
                )?;
            }
            Ok(())
        }
    }

    /// npm's save-capable exact pin is bracketed around the manifest bytes cooldown authorized,
    /// including the range cooldown widened before the pin, which the landing puts back over the
    /// pin's own save.
    #[tokio::test]
    async fn npm_restores_the_authorized_widened_range_after_its_exact_pin() -> eyre::Result<()> {
        let DeclaredProject {
            guard: _guard,
            mut project,
        } = project_declaring("^3.0.0")?;
        project.exclude_newer = Some("2024-08-01T00:00:00Z".to_string());
        let change = change("nanoid", "3.1.0", "5.1.11");
        let mut state = candidate_state::<Npm>(&project, &change)?;

        let LandingPlan::Land { landing, .. } =
            candidate_landing::<Npm>(&project, &change, RewriteMode::Auto, false, &mut state)?
        else {
            eyre::bail!("declared candidate had no landing transaction")
        };
        let ExactLanding::Pin(PreservingPin {
            pin, saves, resync, ..
        }) = &landing
        else {
            eyre::bail!("npm's save-capable pin was not bracketed")
        };
        assert_eq!(
            pin,
            &[
                "install",
                "nanoid@5.1.11",
                "--package-lock-only",
                "--no-audit",
                "--no-fund",
                "--before=2024-08-01T00:00:00Z"
            ]
        );
        assert_eq!(saves, &[Utf8PathBuf::from("package.json")]);
        assert_eq!(
            resync,
            &[
                "install",
                "--package-lock-only",
                "--ignore-scripts",
                "--no-audit",
                "--no-fund",
                "--before=2024-08-01T00:00:00Z"
            ]
        );
        assert!(
            std::fs::read_to_string(&project.manifest)?.contains(r#""nanoid": "^5.1.11""#),
            "cooldown applies the authorized range before npm runs"
        );

        run_candidate_landing_with(&SavingPin, &project, &change, &landing, &mut state).await??;
        assert_eq!(
            std::fs::read_to_string(&project.manifest)?,
            r#"{ "dependencies": { "nanoid": "^5.1.11" } }"#,
            "the landing restores cooldown's range, not the pre-widen or npm-authored bytes"
        );
        Ok(())
    }

    #[test]
    fn npm_authorizes_a_target_steering_member_edit_when_every_range_is_compatible()
    -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        std::fs::create_dir_all(root.join("apps/app"))?;
        std::fs::write(
            root.join("package.json"),
            r#"{ "peerDependencies": { "chalk": ">=5.6.0 <5.7.0" } }"#,
        )?;
        std::fs::write(
            root.join("apps/app/package.json"),
            r#"{ "devDependencies": { "chalk": "^5.6.0" } }"#,
        )?;
        let project = Project {
            root: root.clone(),
            kind: Npm::ID,
            manifest: root.join("package.json"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let mut change = change("chalk", "5.6.0", "5.6.2");
        change.members = vec![
            MemberRef {
                name: "root".into(),
                path: ".".into(),
            },
            MemberRef {
                name: "app".into(),
                path: "apps/app".into(),
            },
        ];

        let LandingPlan::Land { landing, .. } =
            landing_plan::<Npm>(&project, &change, RewriteMode::Auto, false)?
        else {
            eyre::bail!("declared candidate had no landing transaction")
        };

        let ExactLanding::Pin(PreservingPin { pin, resync, .. }) = landing else {
            eyre::bail!("npm's member-owned exact pin was not bracketed")
        };
        assert_eq!(
            pin,
            [
                "install",
                "chalk@5.6.2",
                "--package-lock-only",
                "--no-audit",
                "--no-fund",
                "--workspace=apps/app",
                "--include-workspace-root=false"
            ]
        );
        assert_eq!(
            resync,
            [
                "install",
                "--package-lock-only",
                "--ignore-scripts",
                "--no-audit",
                "--no-fund"
            ]
        );
        assert!(
            std::fs::read_to_string(root.join("apps/app/package.json"))?
                .contains(r#""chalk": "^5.6.2""#),
            "the member edit keeps npm's restored lock on the exact target"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("package.json"))?,
            r#"{ "peerDependencies": { "chalk": ">=5.6.0 <5.7.0" } }"#,
            "the root's published contract remains byte-identical"
        );
        Ok(())
    }

    /// A declaration nothing may rewrite (a published `peerDependencies` contract) leaves an empty
    /// widen write set, and a plain relock cannot move a lock that still satisfies its range — so
    /// the landing is an EXACT manifest-preserving pin.
    /// It must be target-directed, not a
    /// "newest the range admits" update: under a broad `>=5 <7` range, a deliberate patch move
    /// (`--major` off) would overshoot the plan and be rejected, and a `fix` rollback could not move
    /// downward at all.
    #[test]
    fn npm_pins_a_peer_only_declaration_exactly_and_restores_the_manifest() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        std::fs::write(
            root.join("package.json"),
            r#"{ "peerDependencies": { "chalk": ">=5.6.0 <5.7.0" } }"#,
        )?;
        let project = Project {
            root: root.clone(),
            kind: Npm::ID,
            manifest: root.join("package.json"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let change = change("chalk", "5.6.0", "5.6.2");
        let declarations =
            manifest::declarations(&project.root, &change.members, &change.package.name)?;
        assert_eq!(
            (
                declarations.absent(),
                declarations.has_install(),
                declarations.peer.is_some()
            ),
            (false, false, true),
            "a peer-only declaration is declared, but writable nowhere"
        );

        // The landing is the bracketed exact pin: the pin names the exact planned version, and the
        // plain resync recopies metadata from the restored manifest.
        let Some(ExactLanding::Pin(PreservingPin { pin, resync, .. })) = Npm::exact_landing(
            &change.package.name,
            change.to.as_str(),
            None,
            declarations.pin_workspaces(),
        ) else {
            eyre::bail!("npm did not provide an exact pin")
        };
        assert_eq!(
            pin,
            [
                "install",
                "chalk@5.6.2",
                "--package-lock-only",
                "--no-audit",
                "--no-fund"
            ],
            "the pin is target-directed, not a range-maximum update"
        );
        assert_eq!(
            resync,
            [
                "install",
                "--package-lock-only",
                "--ignore-scripts",
                "--no-audit",
                "--no-fund"
            ],
            "the resync recopies restored manifest metadata without retargeting the lock"
        );

        // pnpm lands every candidate through its joint resolve, never one at a time.
        assert!(crate::lock::Pnpm::exact_landing("chalk", "5.6.2", None, &[]).is_none());
        Ok(())
    }

    /// An exact pin that writes the lock and saves a range into the member's manifest, as npm's
    /// `install <name>@<version> --workspace=<member>` does, and refuses to run without that scope,
    /// where npm would save into the root's instead.
    struct MemberSavingPin;

    #[async_trait]
    impl CandidateCommand for MemberSavingPin {
        async fn run_candidate(&self, root: &Utf8Path, args: &[String]) -> Result<()> {
            if args.iter().any(|arg| arg == "chalk@5.6.2") {
                if !args.iter().any(|arg| arg == "--workspace=packages/lib") {
                    return Err(CoreError::System("the pin would save into the root".into()));
                }
                std::fs::write(
                    root.join("packages/lib/package.json"),
                    r#"{ "dependencies": { "chalk": "^5.6.2" } }"#,
                )?;
            }
            std::fs::write(root.join(LOCK), r#"{"chalk":"5.6.2"}"#)?;
            Ok(())
        }
    }

    /// A member that declares a dependency only as a peer scopes npm's exact pin to itself, so the
    /// pin saves into the member's manifest, which the candidate's write set holds, and the landing
    /// puts the published contract back byte for byte.
    #[tokio::test]
    async fn npm_pins_a_members_peer_only_declaration_in_that_member() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        let contract = r#"{ "peerDependencies": { "chalk": ">=5.6.0 <5.7.0" } }"#;
        std::fs::create_dir_all(root.join("packages/lib"))?;
        std::fs::write(root.join("package.json"), r#"{ "name": "root" }"#)?;
        std::fs::write(root.join("packages/lib/package.json"), contract)?;
        let project = fallback_project(&root);
        let mut change = change("chalk", "5.6.0", "5.6.2");
        change.members = vec![MemberRef {
            name: "lib".into(),
            path: "packages/lib".into(),
        }];
        let mut state = candidate_state::<Npm>(&project, &change)?;

        let LandingPlan::Land { landing, .. } =
            candidate_landing::<Npm>(&project, &change, RewriteMode::Auto, false, &mut state)?
        else {
            eyre::bail!("declared candidate had no landing transaction")
        };
        let ExactLanding::Pin(PreservingPin { saves, .. }) = &landing else {
            eyre::bail!("npm's peer-only exact pin was not bracketed")
        };
        assert_eq!(saves, &[Utf8PathBuf::from("packages/lib/package.json")]);
        run_candidate_landing_with(&MemberSavingPin, &project, &change, &landing, &mut state)
            .await??;

        assert_eq!(
            std::fs::read_to_string(root.join("packages/lib/package.json"))?,
            contract
        );
        assert_eq!(
            std::fs::read_to_string(root.join("package.json"))?,
            r#"{ "name": "root" }"#
        );
        assert_eq!(
            state
                .file(Utf8Path::new(LOCK))
                .and_then(ProjectMutationFile::contents),
            Some(r#"{"chalk":"5.6.2"}"#.as_bytes())
        );
        Ok(())
    }

    /// A relock that records the root's and the member's manifest on each run and writes the lock,
    /// after writing `edit` over the member's manifest on its first run, if given.
    struct RecordingRelock {
        seen: Mutex<Vec<[serde_json::Value; 2]>>,
        edit: Option<&'static str>,
    }

    impl RecordingRelock {
        fn new(edit: Option<&'static str>) -> Self {
            RecordingRelock {
                seen: Mutex::new(Vec::new()),
                edit,
            }
        }

        fn seen(&self) -> eyre::Result<Vec<[serde_json::Value; 2]>> {
            Ok(self
                .seen
                .lock()
                .map_err(|_| eyre::eyre!("the relock log was poisoned"))?
                .clone())
        }
    }

    #[async_trait]
    impl CandidateCommand for RecordingRelock {
        async fn run_candidate(&self, root: &Utf8Path, _args: &[String]) -> Result<()> {
            let read = |rel: &str| -> Result<serde_json::Value> {
                serde_json::from_str(&std::fs::read_to_string(root.join(rel))?)
                    .map_err(|e| CoreError::Parse(e.to_string()))
            };
            let manifests = [read("package.json")?, read("packages/lib/package.json")?];
            let mut seen = self
                .seen
                .lock()
                .map_err(|_| CoreError::System("the relock log was poisoned".into()))?;
            if seen.is_empty()
                && let Some(edit) = self.edit
            {
                std::fs::write(root.join("packages/lib/package.json"), edit)?;
            }
            seen.push(manifests);
            std::fs::write(root.join("bun.lock"), "relocked")?;
            Ok(())
        }
    }

    const PINNED_ROOT_MANIFEST: &str =
        r#"{ "name": "root", "dependencies": { "chalk": "^5.6.0" } }"#;
    const PINNED_MEMBER_MANIFEST: &str = r#"{ "devDependencies": { "chalk": "^5.6.0" }, "peerDependencies": { "chalk": "^5.0.0" } }"#;

    /// A Bun project whose root and member `packages/lib` declare `chalk`, the member as a dev
    /// dependency and a peer, with the candidate state and the planned landing of a move of both
    /// from 5.6.0 to 5.6.2, whose ranges already admit it.
    fn pinned_declarations_fixture(
        root: &Utf8Path,
    ) -> eyre::Result<(Project, Change, ProjectMutationState, ExactLanding)> {
        std::fs::create_dir_all(root.join("packages/lib"))?;
        std::fs::write(root.join("package.json"), PINNED_ROOT_MANIFEST)?;
        std::fs::write(
            root.join("packages/lib/package.json"),
            PINNED_MEMBER_MANIFEST,
        )?;
        std::fs::write(root.join("bun.lock"), "baseline")?;
        let project = fallback_project(root);
        let mut change = change("chalk", "5.6.0", "5.6.2");
        change.members = vec![
            MemberRef {
                name: "root".into(),
                path: ".".into(),
            },
            MemberRef {
                name: "lib".into(),
                path: "packages/lib".into(),
            },
        ];
        let mut state = candidate_state::<crate::lock::Bun>(&project, &change)?;
        let LandingPlan::Land { landing, .. } = candidate_landing::<crate::lock::Bun>(
            &project,
            &change,
            RewriteMode::Auto,
            false,
            &mut state,
        )?
        else {
            eyre::bail!("declared candidate had no landing transaction")
        };
        Ok((project, change, state, landing))
    }

    /// Bun relocks under exact pins cooldown writes into every declaration of the candidate, the
    /// root's and a member's dev and peer ones alike, then relocks again under the authorized
    /// manifests, which a range that already admits the target leaves as they were.
    #[tokio::test]
    async fn bun_relocks_under_pinned_declarations_then_the_authorized_ones() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        let (project, change, mut state, landing) = pinned_declarations_fixture(&root)?;
        let relock = RecordingRelock::new(None);

        run_candidate_landing_with(&relock, &project, &change, &landing, &mut state).await??;

        assert_eq!(
            relock.seen()?,
            [
                [
                    serde_json::json!({ "name": "root", "dependencies": { "chalk": "5.6.2" } }),
                    serde_json::json!({
                        "devDependencies": { "chalk": "5.6.2" },
                        "peerDependencies": { "chalk": "5.6.2" }
                    }),
                ],
                [
                    serde_json::from_str(PINNED_ROOT_MANIFEST)?,
                    serde_json::from_str(PINNED_MEMBER_MANIFEST)?,
                ],
            ]
        );
        assert_eq!(
            std::fs::read_to_string(root.join("package.json"))?,
            PINNED_ROOT_MANIFEST
        );
        assert_eq!(
            std::fs::read_to_string(root.join("packages/lib/package.json"))?,
            PINNED_MEMBER_MANIFEST
        );
        assert_eq!(
            state
                .file(Utf8Path::new("bun.lock"))
                .and_then(ProjectMutationFile::contents),
            Some("relocked".as_bytes())
        );
        Ok(())
    }

    /// A member edited while Bun relocks ends the landing with a conflict that keeps the edit, and
    /// still takes cooldown's temporary pin out of the root's manifest and the lock written from
    /// it.
    #[tokio::test]
    async fn a_conflict_during_the_pinned_relock_leaves_no_pin_behind() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        let (project, change, mut state, landing) = pinned_declarations_fixture(&root)?;
        let edit = r#"{ "devDependencies": { "chalk": "^5.6.1" } }"#;
        let relock = RecordingRelock::new(Some(edit));

        let landed =
            run_candidate_landing_with(&relock, &project, &change, &landing, &mut state).await;

        std::assert_matches!(landed, Err(CoreError::LockConflict(_)));
        assert_eq!(relock.seen()?.len(), 1);
        assert_eq!(
            std::fs::read_to_string(root.join("package.json"))?,
            PINNED_ROOT_MANIFEST
        );
        assert_eq!(
            std::fs::read_to_string(root.join("packages/lib/package.json"))?,
            edit
        );
        assert_eq!(std::fs::read_to_string(root.join("bun.lock"))?, "baseline");
        Ok(())
    }

    #[test]
    fn a_target_is_in_range_only_when_every_declaring_manifest_admits_it() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        std::fs::create_dir_all(root.join("apps/a"))?;
        std::fs::create_dir_all(root.join("apps/b"))?;
        std::fs::write(root.join("package.json"), r#"{ "name": "root" }"#)?;
        std::fs::write(
            root.join("apps/a/package.json"),
            r#"{ "dependencies": { "nanoid": "^3.0.0" } }"#,
        )?;
        std::fs::write(
            root.join("apps/b/package.json"),
            r#"{ "dependencies": { "nanoid": "^2.0.0" } }"#,
        )?;
        let project = Project {
            root: root.clone(),
            kind: crate::lock::Pnpm::ID,
            manifest: root.join("package.json"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let mut change = change("nanoid", "3.1.0", "3.3.0");
        change.members = vec![
            MemberRef {
                name: "a".into(),
                path: "apps/a".into(),
            },
            MemberRef {
                name: "b".into(),
                path: "apps/b".into(),
            },
        ];

        // `apps/b` declares `^2.0.0`, which excludes 3.3.0 although `apps/a` admits it.
        assert!(!target_in_declared_range(&project, &change)?);
        Ok(())
    }

    /// A project whose root manifest declares `nanoid` at a caret in `dependencies` and at
    /// `second` in `devDependencies`.
    fn project_declaring_twice(second: &str) -> eyre::Result<DeclaredProject> {
        let declared = project_declaring("^3.0.0")?;
        std::fs::write(
            &declared.project.manifest,
            format!(
                r#"{{ "dependencies": {{ "nanoid": "^3.0.0" }}, "devDependencies": {{ "nanoid": "{second}" }} }}"#
            ),
        )?;
        Ok(declared)
    }

    /// The target must sit in every install field's range: a caret admitting it does not make the
    /// move lock-only when the field beside it excludes it.
    #[test]
    fn target_in_declared_range_requires_every_install_field() -> eyre::Result<()> {
        let DeclaredProject {
            guard: _guard,
            project,
        } = project_declaring_twice(">=3 <3.2")?;

        assert!(!target_in_declared_range(
            &project,
            &change("nanoid", "3.1.0", "3.3.0")
        )?);
        assert!(target_in_declared_range(
            &project,
            &change("nanoid", "3.0.0", "3.1.5")
        )?);
        Ok(())
    }

    /// npm, yarn, and bun hold a move off an exact pin in a second install field instead of
    /// rewriting it, with a pin hold naming the pin, its field, and its manifest, and leave the
    /// manifest byte-identical.
    #[test]
    fn a_hidden_exact_pin_holds_npm_yarn_and_bun() -> eyre::Result<()> {
        fn assert_held<L: NodeLock>() -> eyre::Result<()> {
            let DeclaredProject {
                guard: _guard,
                project,
            } = project_declaring_twice("3.1.0")?;
            let before = std::fs::read_to_string(&project.manifest)?;
            let upgrade = change("nanoid", "3.1.0", "3.3.0");

            let LandingPlan::PinHeld { detail } =
                landing_plan::<L>(&project, &upgrade, RewriteMode::Auto, false)?
            else {
                eyre::bail!("{}: the hidden pin was rewritten", L::ID.as_str())
            };

            assert_eq!(
                detail,
                "the exact pin 3.1.0 in devDependencies of package.json excludes 3.3.0; \
                 pass --rewrite to rewrite it, or edit the pin",
                "{}",
                L::ID.as_str()
            );
            assert_eq!(std::fs::read_to_string(&project.manifest)?, before);
            Ok(())
        }
        assert_held::<Npm>()?;
        assert_held::<crate::lock::Yarn>()?;
        assert_held::<crate::lock::Bun>()
    }

    /// Only an explicit authority rewrites the pin: `--rewrite` for any move, `fix
    /// --downgrade-pinned` for a downgrade, while a downgrade without it names that flag.
    /// A pin already equal to the target excludes nothing.
    #[test]
    fn a_hidden_exact_pin_yields_only_to_an_explicit_authority() -> eyre::Result<()> {
        let landing_of = |second: &str, change: &Change, mode, rewrite_pins| {
            let DeclaredProject {
                guard: _guard,
                project,
            } = project_declaring_twice(second)?;
            let plan = landing_plan::<Npm>(&project, change, mode, rewrite_pins)?;
            eyre::Ok((plan, std::fs::read_to_string(&project.manifest)?))
        };
        let upgrade = change("nanoid", "3.1.0", "3.3.0");
        let downgrade = Change {
            downgrade: true,
            ..change("nanoid", "3.3.0", "3.1.0")
        };

        // `--rewrite` rewrites the pin to the target.
        let (plan, manifest) = landing_of("3.1.0", &upgrade, RewriteMode::Always, false)?;
        assert!(matches!(plan, LandingPlan::Land { .. }));
        assert!(
            manifest.contains(r#""devDependencies": { "nanoid": "3.3.0" }"#),
            "{manifest}"
        );

        // A downgrade without the permission names `fix --downgrade-pinned`, never `--rewrite`.
        let (plan, manifest) = landing_of("3.3.0", &downgrade, RewriteMode::Auto, false)?;
        let LandingPlan::PinHeld { detail } = plan else {
            eyre::bail!("the downgrade rewrote the pin without permission")
        };
        assert!(detail.contains("the exact pin 3.3.0"), "{detail}");
        assert!(detail.contains("excludes 3.1.0"), "{detail}");
        assert!(
            detail.contains("rerun fix with --downgrade-pinned"),
            "{detail}"
        );
        assert!(!detail.contains("--rewrite"), "{detail}");
        assert!(manifest.contains(r#""nanoid": "3.3.0""#), "{manifest}");

        // With it, the downgrade rewrites the pin and keeps the caret that admits the target.
        let (plan, manifest) = landing_of("3.3.0", &downgrade, RewriteMode::Auto, true)?;
        assert!(matches!(plan, LandingPlan::Land { .. }));
        assert!(
            manifest.contains(r#""devDependencies": { "nanoid": "3.1.0" }"#),
            "{manifest}"
        );
        assert!(
            manifest.contains(r#""dependencies": { "nanoid": "^3.0.0" }"#),
            "{manifest}"
        );

        // The permission is for downgrades only.
        let (plan, _) = landing_of("3.1.0", &upgrade, RewriteMode::Auto, true)?;
        assert!(matches!(plan, LandingPlan::PinHeld { .. }));

        // A pin already at the target lands without any authority.
        let (plan, manifest) = landing_of("3.3.0", &upgrade, RewriteMode::Auto, false)?;
        assert!(matches!(plan, LandingPlan::Land { .. }));
        assert!(
            manifest.contains(r#""devDependencies": { "nanoid": "3.3.0" }"#),
            "{manifest}"
        );
        Ok(())
    }

    /// node-semver's `v`-prefixed and spaced spellings of an exact pin, each with the prefix an
    /// authorized rewrite keeps: a bare spelling becomes the bare target, an `=` one `=target`.
    const PREFIXED_PIN_SPELLINGS: [(&str, &str); 3] = [("v", ""), ("=v", "="), ("= v", "=")];

    /// The npm landing of `change` in [`project_declaring_twice`] with `second` as the pin, and
    /// the manifest it leaves.
    fn npm_landing_of(
        second: &str,
        change: &Change,
        mode: RewriteMode,
        rewrite_pins: bool,
    ) -> eyre::Result<(LandingPlan, String)> {
        let DeclaredProject {
            guard: _guard,
            project,
        } = project_declaring_twice(second)?;
        let plan = landing_plan::<Npm>(&project, change, mode, rewrite_pins)?;
        Ok((plan, std::fs::read_to_string(&project.manifest)?))
    }

    /// The `devDependencies` pin `manifest` declares.
    fn declared_pin(manifest: &str) -> eyre::Result<String> {
        let doc: serde_json::Value = serde_json::from_str(manifest)?;
        doc.pointer("/devDependencies/nanoid")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| eyre::eyre!("no pin in {manifest}"))
    }

    /// A `v`-prefixed or spaced exact pin holds npm, yarn, and bun like a bare one, naming the pin
    /// as written and leaving the manifest byte-identical, and the permission to rewrite pins does
    /// not release an upgrade.
    #[test]
    fn a_prefixed_hidden_pin_holds_npm_yarn_and_bun() -> eyre::Result<()> {
        fn assert_held<L: NodeLock>(spelling: &str, rewrite_pins: bool) -> eyre::Result<()> {
            let DeclaredProject {
                guard: _guard,
                project,
            } = project_declaring_twice(&format!("{spelling}3.1.0"))?;
            let before = std::fs::read_to_string(&project.manifest)?;
            let upgrade = change("nanoid", "3.1.0", "3.3.0");

            let LandingPlan::PinHeld { detail } =
                landing_plan::<L>(&project, &upgrade, RewriteMode::Auto, rewrite_pins)?
            else {
                eyre::bail!("{} {spelling}: the pin was not held", L::ID.as_str())
            };

            assert_eq!(
                detail,
                format!(
                    "the exact pin {spelling}3.1.0 in devDependencies of package.json excludes \
                     3.3.0; pass --rewrite to rewrite it, or edit the pin"
                ),
                "{}",
                L::ID.as_str()
            );
            assert_eq!(std::fs::read_to_string(&project.manifest)?, before);
            Ok(())
        }
        for (spelling, _) in PREFIXED_PIN_SPELLINGS {
            for rewrite_pins in [false, true] {
                assert_held::<Npm>(spelling, rewrite_pins)?;
                assert_held::<crate::lock::Yarn>(spelling, rewrite_pins)?;
                assert_held::<crate::lock::Bun>(spelling, rewrite_pins)?;
            }
        }
        Ok(())
    }

    /// Only an explicit authority rewrites a prefixed pin, and the rewrite keeps it exact, never a
    /// caret: `--rewrite` for an upgrade, `fix --downgrade-pinned` for a downgrade.
    /// A prefixed pin already at the target is left verbatim, even by the shift that steers npm's
    /// resync.
    #[test]
    fn a_prefixed_hidden_pin_is_rewritten_exactly_under_authority() -> eyre::Result<()> {
        let upgrade = change("nanoid", "3.1.0", "3.3.0");
        let downgrade = Change {
            downgrade: true,
            ..change("nanoid", "3.3.0", "3.1.0")
        };
        for (spelling, rewritten) in PREFIXED_PIN_SPELLINGS {
            let (plan, manifest) = npm_landing_of(
                &format!("{spelling}3.1.0"),
                &upgrade,
                RewriteMode::Always,
                false,
            )?;
            assert!(matches!(plan, LandingPlan::Land { .. }), "{spelling}");
            assert_eq!(declared_pin(&manifest)?, format!("{rewritten}3.3.0"));

            let (plan, manifest) = npm_landing_of(
                &format!("{spelling}3.3.0"),
                &downgrade,
                RewriteMode::Auto,
                false,
            )?;
            let LandingPlan::PinHeld { detail } = plan else {
                eyre::bail!("{spelling}: the downgrade rewrote the pin without permission")
            };
            assert!(
                detail.contains("rerun fix with --downgrade-pinned"),
                "{detail}"
            );
            assert_eq!(declared_pin(&manifest)?, format!("{spelling}3.3.0"));

            let (plan, manifest) = npm_landing_of(
                &format!("{spelling}3.3.0"),
                &downgrade,
                RewriteMode::Auto,
                true,
            )?;
            assert!(matches!(plan, LandingPlan::Land { .. }), "{spelling}");
            assert_eq!(declared_pin(&manifest)?, format!("{rewritten}3.1.0"));
            assert!(
                manifest.contains(r#""dependencies": { "nanoid": "^3.0.0" }"#),
                "{manifest}"
            );

            let (plan, manifest) = npm_landing_of(
                &format!("{spelling}3.3.0"),
                &upgrade,
                RewriteMode::Auto,
                false,
            )?;
            assert!(matches!(plan, LandingPlan::Land { .. }), "{spelling}");
            assert_eq!(declared_pin(&manifest)?, format!("{spelling}3.3.0"));
            assert!(
                manifest.contains(r#""dependencies": { "nanoid": "^3.3.0" }"#),
                "the resync is still steered by the shifted caret: {manifest}"
            );
        }
        Ok(())
    }
}
