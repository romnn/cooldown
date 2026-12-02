//! Landlock ABI 3 confines writes and truncation, and ABI 2 confines directory entry changes.
//! File metadata such as permissions and ownership is outside the rules Landlock handles here.

use super::UNCONFINED;
use camino::Utf8Path;
use cooldown_core::{CoreError, Result};
use landlock::{
    ABI, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr, RulesetCreated,
    RulesetCreatedAttr, RulesetError, RulesetStatus, path_beneath_rules,
};
use tokio::process::Command;

/// The ruleset that leaves a process writing only below `writable`, prepared in full, or why
/// this kernel cannot enforce it.
///
/// A path that cannot be opened grants nothing.
fn ruleset(writable: &[&Utf8Path]) -> Result<RulesetCreated, RulesetError> {
    let written = AccessFs::from_write(ABI::V3);
    Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(written)?
        .create()?
        .add_rules(path_beneath_rules(writable, written))
}

/// Enforces `ruleset` on the process `command` starts, between its fork and its exec.
///
/// The ruleset is prepared in full beforehand, so the forked child only makes the two system
/// calls that enforce it.
#[expect(
    unsafe_code,
    reason = "Landlock confines a process only from inside it, and `pre_exec` is the one hook \
              that runs inside the child before Yarn does"
)]
fn restrict_before_exec(command: &mut Command, ruleset: RulesetCreated) {
    let mut ruleset = Some(ruleset);
    let restrict = move || {
        let ruleset = ruleset.take().ok_or(std::io::ErrorKind::PermissionDenied)?;
        match ruleset.restrict_self() {
            Ok(status) if status.ruleset == RulesetStatus::FullyEnforced => Ok(()),
            _ => Err(std::io::ErrorKind::PermissionDenied.into()),
        }
    };
    // SAFETY: the closure runs in the forked child, where only async-signal-safe work is
    // sound. It allocates nothing: `restrict_self` makes the `prctl` and
    // `landlock_restrict_self` system calls on a descriptor opened before the fork, and every
    // error it builds or returns is a bare error kind or OS error code.
    unsafe {
        command.pre_exec(restrict);
    }
}

pub(in crate::yarn) fn available() -> std::result::Result<(), String> {
    ruleset(&[]).map(drop).map_err(|error| {
        format!("{UNCONFINED}, which needs Linux Landlock ABI 3 or later: {error}")
    })
}

pub(in crate::yarn::classic) fn command(
    mut command: Command,
    scratch: &Utf8Path,
    cache: &Utf8Path,
) -> Result<Command> {
    let writable = [
        scratch,
        Utf8Path::new("/dev/null"),
        Utf8Path::new("/dev/tty"),
        cache,
    ];
    let ruleset =
        ruleset(&writable).map_err(|error| CoreError::System(format!("{UNCONFINED}: {error}")))?;
    restrict_before_exec(&mut command, ruleset);
    Ok(command)
}
