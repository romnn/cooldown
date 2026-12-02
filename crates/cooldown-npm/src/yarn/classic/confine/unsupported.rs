use super::UNCONFINED;
use camino::Utf8Path;
use cooldown_core::{CoreError, Result};
use tokio::process::Command;

fn reason() -> String {
    format!("{UNCONFINED}, which needs Linux Landlock or macOS sandbox-exec")
}

pub(in crate::yarn) fn available() -> std::result::Result<(), String> {
    Err(reason())
}

pub(in crate::yarn::classic) fn command(
    _command: Command,
    _scratch: &Utf8Path,
    _cache: &Utf8Path,
) -> Result<Command> {
    Err(CoreError::System(reason()))
}
