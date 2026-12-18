use super::UNCONFINED;
use camino::Utf8Path;
use cooldown_core::{CoreError, Result, failure_detail};
use std::sync::OnceLock;
use tokio::process::Command;

const SANDBOX: &str = "/usr/bin/sandbox-exec";
const PROFILE: &str = include_str!("macos.sb");

fn arguments(scratch: &Utf8Path, cache: &Utf8Path) -> [String; 5] {
    [
        "-p".to_owned(),
        PROFILE.to_owned(),
        format!("-DSCRATCH={scratch}"),
        format!("-DCACHE={cache}"),
        "--".to_owned(),
    ]
}

pub(in crate::yarn) fn available() -> std::result::Result<(), String> {
    static AVAILABLE: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    AVAILABLE
        .get_or_init(|| {
            let probe = Utf8Path::new("/dev/null");
            let unavailable =
                |reason| format!("{UNCONFINED}, which needs macOS sandbox-exec: {reason}");
            let output = std::process::Command::new(SANDBOX)
                .args(arguments(probe, probe))
                .arg("/usr/bin/true")
                .output()
                .map_err(|error| unavailable(error.to_string()))?;
            if output.status.success() {
                Ok(())
            } else {
                Err(unavailable(failure_detail(&output)))
            }
        })
        .clone()
}

pub(in crate::yarn::classic) fn command(
    command: Command,
    scratch: &Utf8Path,
    cache: &Utf8Path,
) -> Result<Command> {
    available().map_err(CoreError::System)?;
    let command = command.into_std();
    let mut wrapped = Command::new(SANDBOX);
    wrapped
        .args(arguments(scratch, cache))
        .arg(command.get_program())
        .args(command.get_args());
    if let Some(directory) = command.get_current_dir() {
        wrapped.current_dir(directory);
    }
    for (name, value) in command.get_envs() {
        if let Some(value) = value {
            wrapped.env(name, value);
        } else {
            wrapped.env_remove(name);
        }
    }
    Ok(wrapped)
}

#[tokio::test]
async fn the_sandbox_allows_scratch_and_cache_but_denies_other_writes() -> std::io::Result<()> {
    let world = tempfile::tempdir()?;
    let root = dunce::canonicalize(world.path())?;
    let root = Utf8Path::from_path(&root)
        .ok_or_else(|| std::io::Error::other("temp path is not UTF-8"))?;
    let scratch = root.join(r#"scratch (with a quote")"#);
    let cache = root.join("cache");
    std::fs::create_dir(&scratch)?;
    std::fs::create_dir(&cache)?;
    let outside = root.join("outside");
    std::fs::write(&outside, "original")?;
    let mut launch = Command::new("/bin/sh");
    launch
        .current_dir(&scratch)
        .env("YARN_PROBE", "ran")
        .arg("-c")
        .arg(indoc::indoc! {r#"
            printf '%s' "$YARN_PROBE" > scratch-marker || exit 10
            printf '%s' "$YARN_PROBE" > "$1" || exit 11
            printf 'escaped' > "$2"
        "#})
        .arg("probe")
        .arg(cache.join("cache-marker"))
        .arg(&outside);

    let output = command(launch, &scratch, &cache)
        .map_err(std::io::Error::other)?
        .output()
        .await?;

    assert!(!output.status.success());
    assert_eq!(
        std::fs::read_to_string(scratch.join("scratch-marker"))?,
        "ran"
    );
    assert_eq!(std::fs::read_to_string(cache.join("cache-marker"))?, "ran");
    assert_eq!(std::fs::read_to_string(outside)?, "original");
    Ok(())
}
