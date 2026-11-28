mod detect;
mod options;
mod policy;
mod recovery;

pub(in crate::cli) use recovery::{PreparedRecovery, configure_recovery_help, prepare_recovery};

use super::{CliOverrides, Command, GlobalArgs};
use crate::app::{
    Baseline, Clock, FixedClock, MemberExcludes, Progress, RunScope, SystemClock, Workspace,
};
use crate::discovery;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::CoreError;
use cooldown_registry::HttpOptions;
use std::collections::BTreeMap;
use std::time::Duration;

pub(crate) struct PreparedRun {
    pub(crate) repo_root: Utf8PathBuf,
    pub(crate) ws: Workspace,
    pub(crate) opts: crate::app::RunOpts,
}

/// The workspace-backed command properties setup needs before dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SetupCommand {
    Outdated,
    Upgrade,
    Fix,
    Check,
    Baseline,
    Explain,
    Config,
    Sync,
}

impl SetupCommand {
    pub(crate) const fn for_command(command: &Command) -> Option<Self> {
        match command {
            Command::Outdated { .. } => Some(Self::Outdated),
            Command::Upgrade { .. } => Some(Self::Upgrade),
            Command::Fix { .. } => Some(Self::Fix),
            Command::Check { .. } => Some(Self::Check),
            Command::Baseline { .. } => Some(Self::Baseline),
            Command::Explain { .. } => Some(Self::Explain),
            Command::Config { .. } => Some(Self::Config),
            Command::Sync => Some(Self::Sync),
            Command::Init | Command::Schema | Command::Recover | Command::Prune { .. } => None,
        }
    }

    const fn key(self) -> &'static str {
        match self {
            Self::Outdated => "outdated",
            Self::Upgrade => "upgrade",
            Self::Fix => "fix",
            Self::Check => "check",
            Self::Baseline => "baseline",
            Self::Explain => "explain",
            Self::Config => "config",
            Self::Sync => "sync",
        }
    }

    const fn adopts_versions(self) -> bool {
        matches!(self, Self::Upgrade | Self::Fix)
    }

    const fn defaults_to_major(self) -> bool {
        matches!(self, Self::Outdated)
    }

    /// Whether the command runs the upgrade search that `fast` may shorten.
    const fn shortens_search(self) -> bool {
        matches!(self, Self::Upgrade)
    }

    const fn is_check(self) -> bool {
        matches!(self, Self::Check)
    }
}

pub(crate) async fn prepare_run(
    global: &GlobalArgs,
    overrides: &CliOverrides,
    command: SetupCommand,
) -> Result<PreparedRun, CoreError> {
    let workdir = detect::workdir(global)?;
    reject_managed_workdir(&detect::raw_dir(global)?)?;
    let repo_root = discovery::find_repo_root(&workdir);
    let scan_root = scan_root_for(&workdir, &repo_root);
    // A workdir below the scan root — `-C <dir>`, or simply running from inside a subdirectory —
    // is the run's selection: detection never prunes it (a config `exclude-folders` trims the
    // default scan, and naming a path outranks a glob), and the dependency rows are scoped to it.
    // Otherwise a run would report an empty, healthy-looking result because an ancestor config
    // excluded the very directory it was pointed at.
    let scope = RunScope::new(&scan_root, &workdir);
    let configs =
        discovery::ConfigSources::load(&repo_root, global.config.as_deref(), global.no_global)?;
    let scan = configs.scan_config()?;
    let mut cfg = scan.resolved(command.key());
    // CLI `--exclude-folders`/`--exclude-packages`/`--include-hidden` are the highest-precedence
    // layer: they replace the resolved `[global]`/`[<command>]` lists (per-tool `[tool.*]` excludes,
    // carried on `scan`, still apply). Applied to the resolved `cfg` — not the shared `scan` — so it cannot leak across other
    // commands' resolution; both detection and member-filtering read the override from `cfg`.
    cfg.override_excludes(&global.exclude_folders, &global.exclude_packages)?;
    cfg.override_include_hidden(&global.include_hidden)?;
    if let Some(selected) = scope.selected() {
        reject_excluded_selection(selected, &global.exclude_folders)?;
    }
    let invocation = options::resolve_invocation(global, overrides, &cfg, command)?;
    options::reject_offline_dry_run(command, invocation.dry_run(), invocation.offline())?;
    options::reject_offline_lock(invocation.lock(), invocation.offline())?;
    if let Some(selected) = scope.selected() {
        note_overridden_excludes(
            invocation.progress(),
            selected,
            cfg.exclude_folders.patterns(),
            &scan.tool_exclude_folder_patterns(),
            invocation.tools(),
        )?;
    }
    invocation.progress().phase("discovering projects");
    // Version-adopting commands revalidate npm package documents so the mutable `latest`
    // dist-tag ceiling reflects the registry's current state (read-only commands accept the
    // bounded listing-TTL staleness; `--fresh` upgrades every command to live reads). `sync`
    // adopts no versions — it only writes native policy files, never fetching a package
    // document — so it stays on the cached path. With the ceiling switched off
    // (`--no-respect-dist-tags`, `respect-dist-tags = false`) the tag is never read, so paying a
    // conditional request per npm-family package would buy nothing.
    let adopting = command.adopts_versions();
    let (adapters, http) = detect::adapter_set(
        HttpOptions {
            offline: invocation.offline(),
            fresh: invocation.fresh(),
            // The resolve knob caps both the fan-out width and the per-host in-flight requests, so
            // raising `--concurrency` actually widens the registry fetch (the per-host semaphore,
            // not the fan-out, is otherwise the binding cap since every dep of one tool hits one host).
            per_host_concurrency: invocation.concurrency().max(1),
            request_timeout: Duration::from_secs(30),
            ..Default::default()
        },
        global.rejection_memo_enabled(invocation.fresh()),
        adopting && invocation.respect_dist_tags(),
    )?;
    let selected_dir = scope.selected_dir();
    let detected = detect::detect_projects(
        &adapters,
        &scan_root,
        selected_dir.as_deref(),
        &scan,
        &cfg,
        invocation.tools(),
        invocation.respect_gitignore(),
    )?;
    let projects = detected.projects;
    invocation
        .progress()
        .phase(format!("loading policy for {} projects", projects.len()));
    let shared = policy::build_shared_layers(&configs, &invocation)?;
    // The evaluation clock is a port (`Clock`): real runs read the system clock, while `--now`
    // (debug builds only) injects a fixed instant so the README screenshots regenerate reproducibly.
    // Sample it once here so every dependency in the run is judged against the same "now" — and so
    // each project's resolution cutoff (`now - window`) is computed against the same instant.
    let now = match global.now_override()? {
        Some(instant) => FixedClock::new(instant).now(),
        None => SystemClock.now(),
    };
    let assembly = policy::ProjectAssembly {
        adapters: &adapters,
        repo_root: &repo_root,
        scan_root: &scan_root,
        configs: &configs,
        shared: &shared,
        invocation: &invocation,
        no_native: global.no_native,
        now,
    };
    let ctxs = policy::assemble_projects(&assembly, projects).await?;
    invocation
        .progress()
        .phase("loading baseline and run scope");
    // The repo-root cascades let `sync` resolve a repo-wide window once for repo-scoped adapters
    // (uv's root `uv.toml`, Cargo's root `.cargo/config.toml`) without borrowing any project's
    // layers.
    let repo_cascades = policy::repo_cascades(&assembly, &ctxs).await?;

    let baseline = Baseline::load(&repo_root.join(crate::app::baseline::BASELINE_FILE))?;
    let ws = Workspace::new(
        adapters,
        ctxs,
        now,
        baseline,
        repo_root.clone(),
        repo_cascades.shared,
    )
    .with_repo_tool_layers(repo_cascades.per_tool)
    // The OSV feed shares the adapters' HTTP client (cache, per-host budget, offline/fresh
    // modes).
    // Wiring it unconditionally is harmless: nothing is fetched unless a project's
    // `[advisories]` policy enables the feed.
    .with_advisory_source(std::sync::Arc::new(cooldown_registry::OsvSource::new(http)))
    // A `-C` into a directory another project resolves has to run that project, so selection
    // needs to know which directories those are and which project holds each one's lock.
    .with_covered_dirs(detected.covered);
    let mut opts = invocation.into_run_opts();
    opts.scope = scope;
    // The scan-exclude globs also filter workspace-member dependencies (folders by member
    // location, packages by member name), so the same resolved lists travel into the run.
    opts.excludes = MemberExcludes::compile(
        cfg.exclude_folders.patterns(),
        cfg.exclude_packages.patterns(),
        &scan.tool_exclude_folder_patterns(),
        &scan.tool_exclude_package_patterns(),
    )?;
    Ok(PreparedRun {
        repo_root,
        ws,
        opts,
    })
}

/// A `--exclude-folders` glob typed on the same command line as the selection it would prune is
/// a contradiction, not a precedence question: refuse it rather than pick a winner.
/// Config excludes are ambient defaults the selection outranks; a CLI exclude is the same kind of
/// explicit request as the selection itself.
fn reject_excluded_selection(
    rel: &Utf8Path,
    cli_exclude_folders: &[String],
) -> Result<(), CoreError> {
    let cli = crate::scan::FolderExcludeSet::compile(cli_exclude_folders)?;
    if cli.excludes_path(rel, None) {
        return Err(CoreError::Config(format!(
            "{rel} is selected (by --dir or the working directory) but --exclude-folders \
             excludes it; drop one of the two"
        )));
    }
    Ok(())
}

/// Tells the user, on the progress channel, when the selection is scanned despite an
/// `exclude-folders` entry that names it or a directory above it, so a report from an excluded
/// tree is never a mystery.
/// The base list is the effective one, after a CLI `--exclude-folders` replaced the config's,
/// and only the per-tool lists of tools the run selected count (all of them when `tools` is
/// empty), since a list for a tool the run never detects prunes nothing.
fn note_overridden_excludes(
    progress: &Progress,
    rel: &Utf8Path,
    base_folders: &[String],
    tool_folders: &BTreeMap<String, Vec<String>>,
    tools: &[cooldown_core::ToolId],
) -> Result<(), CoreError> {
    let selected_tool =
        |tool: &String| tools.is_empty() || tools.iter().any(|t| t.as_str() == tool);
    let overridden = std::iter::once(base_folders)
        .chain(
            tool_folders
                .iter()
                .filter(|(tool, _)| selected_tool(tool))
                .map(|(_, patterns)| patterns.as_slice()),
        )
        .map(crate::scan::FolderExcludeSet::compile)
        .collect::<Result<Vec<_>, _>>()?
        .iter()
        .any(|set| set.excludes_path(rel, None));
    if overridden {
        progress.phase(format!(
            "scanning {rel}: it was selected explicitly, although exclude-folders lists it"
        ));
    }
    Ok(())
}

/// Refuses a run from inside a package manager's fetched or built tree, such as Mix's `deps`.
///
/// A fetched checkout can carry its own `.git` and lock, so the run would otherwise scan it, and
/// upgrade it, as a project of its own.
/// The path is followed as the filesystem resolves it, one entry at a time: an entry counts
/// where it sits, so a linked `deps` beside `mix.exs` counts although it leads elsewhere, and
/// `..` leaves for the directory that holds where the path has led, which counts only by what
/// sits above it on disk.
fn reject_managed_workdir(dir: &camino::Utf8Path) -> Result<(), CoreError> {
    let resolve = |path: &camino::Utf8Path| {
        path.canonicalize_utf8()
            .map_err(|error| CoreError::Config(format!("--dir {dir}: {error}")))
    };
    let managed_above = |path: &camino::Utf8Path| {
        path.ancestors()
            .find(|tree| crate::scan::is_managed_tree(tree))
            .map(camino::Utf8Path::to_owned)
    };
    let mut current = Utf8PathBuf::new();
    let mut inside: Option<Utf8PathBuf> = None;
    for component in dir.components() {
        match component {
            camino::Utf8Component::CurDir => {}
            camino::Utf8Component::ParentDir => {
                current.pop();
                inside = managed_above(&current);
            }
            camino::Utf8Component::Normal(name) => {
                let entry = current.join(name);
                current = resolve(&entry)?;
                inside = inside
                    .or_else(|| crate::scan::is_managed_tree(&entry).then_some(entry))
                    .or_else(|| managed_above(&current));
            }
            root => current.push(root),
        }
    }
    match inside {
        Some(tree) => Err(CoreError::Config(format!(
            "{dir} is inside {tree}, where a package manager keeps fetched dependencies or \
             build output, which cooldown never scans; run it from the project that owns {tree}"
        ))),
        None => Ok(()),
    }
}

fn repo_root_is_anchored(repo_root: &camino::Utf8Path) -> bool {
    repo_root.join(".git").exists() || repo_root.join(discovery::CONFIG_FILE).is_file()
}

fn scan_root_for(workdir: &camino::Utf8Path, repo_root: &camino::Utf8Path) -> Utf8PathBuf {
    if repo_root_is_anchored(repo_root) && workdir.starts_with(repo_root) {
        repo_root.to_owned()
    } else {
        workdir.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8Path;

    fn utf8(path: &std::path::Path) -> Utf8PathBuf {
        Utf8PathBuf::from_path_buf(path.to_path_buf()).expect("utf8 path")
    }

    #[test]
    fn package_dir_inside_repo_scans_from_repo_root() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let root = utf8(tempdir.path());
        std::fs::create_dir(root.join(".git")).expect("git dir");
        let workdir = root.join("packages/a");
        std::fs::create_dir_all(&workdir).expect("workdir");

        assert_eq!(scan_root_for(&workdir, &root), root);
    }

    #[test]
    fn unanchored_package_dir_keeps_scanning_from_workdir() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let root = utf8(tempdir.path());
        let workdir = root.join("packages/a");
        std::fs::create_dir_all(&workdir).expect("workdir");

        assert_eq!(scan_root_for(&workdir, Utf8Path::new("/")), workdir);
    }

    /// Prepares `command` (`check`, `sync`, …) for the repository at `root` as the CLI would,
    /// without the global config.
    async fn prepare(
        root: &Utf8Path,
        command: &str,
        setup: SetupCommand,
    ) -> color_eyre::eyre::Result<PreparedRun> {
        use crate::cli::args::{Cli, CliOverrides};
        use clap::FromArgMatches as _;

        let matches = Cli::command().try_get_matches_from([
            "cooldown",
            "--dir",
            root.as_str(),
            "--no-global",
            command,
        ])?;
        let cli = Cli::from_arg_matches(&matches)?;
        let overrides = CliOverrides::from_matches(&matches);
        Ok(prepare_run(&cli.global, &overrides, setup).await?)
    }

    /// A Git dependency Mix fetched into `deps/` with its own `mix.lock` is neither detected
    /// beside its owner nor scanned when a run starts inside it (#213).
    #[tokio::test]
    async fn a_fetched_mix_dependency_is_never_a_project() -> color_eyre::eyre::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let root = crate::test_support::canonical_root(&tempdir)?;
        let fetched = root.join("deps/nimble_options");
        std::fs::create_dir_all(fetched.join(".git"))?;
        std::fs::create_dir(root.join(".git"))?;
        for dir in [&root, &fetched] {
            std::fs::write(dir.join("mix.exs"), "")?;
            std::fs::write(dir.join("mix.lock"), "%{}\n")?;
        }

        let prepared = prepare(&root, "check", SetupCommand::Check).await?;
        let roots: Vec<_> = prepared
            .ws
            .projects()
            .iter()
            .map(|project| project.project.root.clone())
            .collect();
        assert_eq!(roots, std::slice::from_ref(&root));

        let Err(error) = prepare(&fetched, "check", SetupCommand::Check).await else {
            color_eyre::eyre::bail!("a run inside deps/ must be refused");
        };
        // Stepping back out of `deps` names the project itself.
        prepare(&root.join("deps/.."), "check", SetupCommand::Check).await?;
        assert!(
            error.to_string().contains("which cooldown never scans"),
            "{error}"
        );
        Ok(())
    }

    /// A run named through a linked `deps` is refused too, although the link resolves to a
    /// directory beside no `mix.exs`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_linked_mix_deps_is_refused_as_named() -> color_eyre::eyre::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let root = crate::test_support::canonical_root(&tempdir)?;
        let project = root.join("app");
        let cache = root.join("cache");
        std::fs::create_dir_all(cache.join("nimble_options/.git"))?;
        std::fs::create_dir_all(project.join(".git"))?;
        std::fs::write(project.join("mix.exs"), "")?;
        std::os::unix::fs::symlink(&cache, project.join("deps"))?;

        // `..` steps back from where the link led, as the filesystem resolves it, to a directory
        // above no managed tree.
        prepare(&project.join("deps/.."), "check", SetupCommand::Check).await?;

        let named = project.join("deps/nimble_options");
        let Err(error) = prepare(&named, "check", SetupCommand::Check).await else {
            color_eyre::eyre::bail!("a run named inside a linked deps/ must be refused");
        };
        assert!(
            error.to_string().contains("which cooldown never scans"),
            "{error}"
        );
        Ok(())
    }

    /// Every uv package is a `pypi` package, so a `pypi` floor binds the resolver cutoffs cooldown
    /// passes to uv, the default and a named package's shorter window alike, just as it binds the
    /// windows `sync` writes.
    /// A bare `uv lock` under the synced config then records the cutoffs cooldown's own lock check
    /// passes.
    #[tokio::test]
    async fn a_registry_floor_binds_the_resolver_cutoffs() -> color_eyre::eyre::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let root = utf8(tempdir.path());
        std::fs::create_dir(root.join(".git"))?;
        std::fs::write(
            root.join("pyproject.toml"),
            indoc::indoc! {r#"
                [project]
                name = "app"
                version = "0.1.0"
            "#},
        )?;
        std::fs::write(root.join("uv.lock"), "version = 1\n")?;
        std::fs::write(
            root.join("cooldown.toml"),
            indoc::indoc! {r#"
                min-age = "14d"

                [registry.pypi]
                floor = "30d"

                [package.requests]
                min-age = "7d"
            "#},
        )?;

        let prepared = prepare(&root, "check", SetupCommand::Check).await?;

        let [project] = prepared.ws.projects() else {
            color_eyre::eyre::bail!("expected one uv project");
        };
        assert_eq!(project.project.exclude_newer.as_deref(), Some("30 days"));
        assert_eq!(
            project.project.exclude_newer_package.get("requests"),
            Some(&cooldown_core::WindowSpec::MinAge(
                jiff::SignedDuration::from_hours(24 * 30)
            ))
        );
        Ok(())
    }

    /// The issue's policy: Cargo's native age governs exactly crates.io, whose every release
    /// cooldown gates for the registry's 30-day floor, so `sync` writes 30 days rather than the
    /// bare 14 and has nothing left to report.
    #[tokio::test]
    async fn cargo_sync_writes_the_crates_io_floor() -> color_eyre::eyre::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let root = utf8(tempdir.path());
        std::fs::create_dir(root.join(".git"))?;
        std::fs::create_dir(root.join("src"))?;
        std::fs::write(root.join("src/lib.rs"), "")?;
        std::fs::write(
            root.join("Cargo.toml"),
            indoc::indoc! {r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"
            "#},
        )?;
        std::fs::write(
            root.join("Cargo.lock"),
            indoc::indoc! {r#"
                version = 4

                [[package]]
                name = "app"
                version = "0.1.0"
            "#},
        )?;
        std::fs::write(
            root.join("cooldown.toml"),
            indoc::indoc! {r#"
                min-age = "14d"

                [registry."crates.io"]
                floor = "30d"
            "#},
        )?;
        let prepared = prepare(&root, "sync", SetupCommand::Sync).await?;

        let out = prepared.ws.sync(&prepared.opts).await;

        assert_eq!(out.summary.written, 1, "{:?}", out.items);
        let config = std::fs::read_to_string(root.join(".cargo/config.toml"))?;
        assert!(
            config.contains(r#"min-publish-age = "30 days""#),
            "unexpected cargo config after sync:\n{config}"
        );
        // The floor is written, so no notice calls it unrepresented.
        assert!(
            out.warnings
                .iter()
                .all(|warning| !warning.message.contains("registry=crates.io")),
            "{:?}",
            out.warnings
        );
        Ok(())
    }
}
