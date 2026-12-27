//! Pins which `cooldown.toml` layers the CLI collects for a project when the repository root and
//! the project directory arrive spelled differently, and that a flag decides over them.

use color_eyre::eyre;
use indoc::indoc;
use std::process::Command;

/// A Hex project, which `config` detects and resolves without touching the network.
const MIX_EXS: &str = indoc! {r#"
    defmodule Web.MixProject do
      use Mix.Project
      def project, do: [app: :web, version: "0.1.0", deps: [{:jason, "~> 1.4"}]]
    end
"#};

const MIX_LOCK: &str = indoc! {r#"
    %{
      "jason": {:hex, :jason, "1.4.0", "e855647bc964a44e2f67df589ccf49105ae039d4179db7f6271dfd3843dc27e6", [:mix], [], "hexpm", "79a3791085b2a0f743ca04cec0f7be26443738779d09302e01318f97bdb82121"},
    }
"#};

/// `cooldown` without the user's own `COOLDOWN_*` settings, which could change what a run does.
fn cooldown() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cooldown"));
    // Windows matches variable names regardless of case, so the prefix is compared the same way.
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("COOLDOWN_")
        {
            command.env_remove(name);
        }
    }
    command.env("COOLDOWN_NO_TRACE", "true");
    command
}

/// `COOLDOWN_OFFLINE` overrides a config file, and `--fresh` on the command line overrides it.
///
/// An offline `upgrade --dry-run` is refused at once, while an online one goes on to look for
/// projects, of which there are none here.
#[test]
fn an_offline_variable_overrides_the_config_and_a_flag_overrides_it() -> eyre::Result<()> {
    let (offline, online) = ("--dry-run previews the plan", "no supported tool detected");
    for (config, value, flag, outcome) in [
        ("", "true", None, offline),
        ("", "1", None, offline),
        ("[global]\noffline = true\n", "off", None, online),
        ("", "true", Some("--fresh"), online),
        (
            "",
            "maybe",
            None,
            "expected one of 1/true/yes/on or 0/false/no/off",
        ),
    ] {
        let directory = tempfile::tempdir()?;
        std::fs::create_dir(directory.path().join(".git"))?;
        std::fs::write(directory.path().join("cooldown.toml"), config)?;
        let output = cooldown()
            .current_dir(directory.path())
            .env("COOLDOWN_OFFLINE", value)
            .env("XDG_CACHE_HOME", directory.path().join("cache"))
            .args(["upgrade", "--dry-run", "--no-global", "--no-progress"])
            .args(flag)
            .output()?;

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(outcome), "{value} {flag:?}: {stderr}");
    }
    Ok(())
}

/// A known word lets `check` go on to look for projects, of which there are none here.
#[test]
fn boolean_variables_take_the_same_words() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    std::fs::create_dir(directory.path().join(".git"))?;
    for variable in [
        "COOLDOWN_ADVISORIES",
        "COOLDOWN_ALLOW_STALE_LOCK",
        "COOLDOWN_DRY_RUN",
        "COOLDOWN_FULL_TRACE",
        "COOLDOWN_LATEST",
        "COOLDOWN_NO_MEMO",
        "COOLDOWN_NO_TRACE",
        "COOLDOWN_OFFLINE",
    ] {
        for (value, exit_code) in [("Yes", 3), ("0", 3), ("maybe", 2)] {
            let output = cooldown()
                .current_dir(directory.path())
                .env(variable, value)
                .args(["check", "--no-global", "--no-progress"])
                .output()?;

            let stderr = String::from_utf8_lossy(&output.stderr);
            let code = output.status.code();
            assert_eq!(code, Some(exit_code), "{variable}={value}: {stderr}");
        }
    }
    Ok(())
}

/// A repository at the home directory bounds the cascade of a project below it, including when
/// `HOME` is spelled through a `..` component, so the intermediate layer between the workdir and
/// the project is collected exactly once.
///
/// The `..` spelling stands in for a symlinked home directory, and on Windows the plain spelling
/// is a second alias of the verbatim form the workdir resolves to, so the test needs no symlink
/// privilege on either platform.
#[test]
fn a_home_repository_root_spelled_differently_collects_every_layer() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let base = directory.path();
    let workdir = base.join("home").join("work");
    let project = workdir.join("apps").join("web");
    std::fs::create_dir_all(&project)?;
    // A configured temp directory may have its own Git ancestor; this fixture owns its boundary.
    std::fs::create_dir(base.join("home").join(".git"))?;
    std::fs::create_dir_all(base.join("other"))?;
    std::fs::write(project.join("mix.exs"), MIX_EXS)?;
    std::fs::write(project.join("mix.lock"), MIX_LOCK)?;
    std::fs::write(
        workdir.join("apps").join("cooldown.toml"),
        "min-age = \"18d\"\n",
    )?;
    std::fs::write(project.join("cooldown.toml"), "min-age = \"21d\"\n")?;
    // The raw temporary directory is not verbatim on Windows, so joining keeps the `..` the child
    // process must see.
    let home = base.join("other").join("..").join("home");

    let cache = tempfile::tempdir()?;
    let output = cooldown()
        .current_dir(&workdir)
        .env("HOME", &home)
        .env("XDG_CACHE_HOME", cache.path())
        .args(["config", "--json", "--no-progress", "--no-global"])
        .output()?;
    let config: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|err| {
        eyre::eyre!(
            "cooldown config printed no JSON envelope ({err}); stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    })?;

    // Both files below the root apply, nearest last, each named relative to the home root.
    let layers: Vec<_> = config
        .pointer("/items/0/layers")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert_eq!(
        layers,
        [
            "default",
            "repo:work/apps/cooldown.toml",
            "repo:work/apps/web/cooldown.toml"
        ],
        "config envelope: {config:#}"
    );
    Ok(())
}

/// Refuse the whole selection before any project runs, even with no Go requirements to move.
#[test]
fn offline_changes_depend_on_the_selected_projects() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    std::fs::create_dir(root.join(".git"))?;
    std::fs::create_dir(root.join("garden"))?;
    std::fs::write(root.join("garden/go.mod"), "module example.org/garden\n")?;
    std::fs::create_dir(root.join("orchard"))?;
    std::fs::write(root.join("orchard/requirements.txt"), "")?;

    std::fs::create_dir(root.join("meadow"))?;
    std::fs::write(
        root.join("meadow/pyproject.toml"),
        indoc! {r#"
            [project]
            name = "meadow"
            version = "1.0.0"
        "#},
    )?;
    std::fs::write(root.join("meadow/uv.lock"), "version = 1\n")?;
    std::fs::write(
        root.join("cooldown.toml"),
        indoc! {r#"
            min-age = "14d"

            [global]
            offline = true
        "#},
    )?;
    let native = root.join("uv.toml");
    let original = indoc! {r#"
        exclude-newer = "1 day"
    "#};
    std::fs::write(&native, original)?;

    for (command, selection, expected) in [
        ("upgrade", &["--offline", "--tool", "go"][..], 2),
        ("upgrade", &["--sync", "--tool", "uv,go"], 2),
        ("fix", &["--offline"], 2),
        ("upgrade", &["--offline", "--tool", "pip"], 0),
        ("upgrade", &["--offline", "--dir", "orchard"], 0),
        ("sync", &["--tool", "uv"], 0),
    ] {
        let output = cooldown()
            .current_dir(root)
            .env("XDG_CACHE_HOME", root.join("cache"))
            .args([command, "--no-global", "--no-progress"])
            .args(selection)
            .output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(expected),
            "{selection:?}: {stderr}"
        );
        if command == "sync" {
            assert!(std::fs::read_to_string(&native)?.contains("14 days"));
        } else {
            assert_eq!(std::fs::read_to_string(&native)?, original);
        }
        if expected == 2 {
            assert!(
                stderr.contains("--offline") && stderr.contains("Go project"),
                "{stderr}"
            );
        }
    }
    Ok(())
}
