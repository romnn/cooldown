use camino::Utf8PathBuf;
use clap::parser::ValueSource;
use clap::{ArgMatches, Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};

/// Verbosity for the diagnostic log written to stderr (independent of `--json`/report output).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
pub(in crate::cli) enum LogLevel {
    /// No logging (the default).
    #[default]
    Off,
    /// Fatal-ish conditions only.
    Error,
    /// Recoverable problems and fallbacks.
    Warn,
    /// High-level progress (detection, per-project evaluation).
    Info,
    /// Per-dependency and per-request detail.
    Debug,
    /// Everything, including cache hits and subprocess argv.
    Trace,
}

impl LogLevel {
    /// The `EnvFilter` directive for this level: verbose levels are scoped to cooldown's own crates
    /// so noisy transitive deps (`reqwest`, `hyper`, `rustls`) stay at `warn`.
    pub(in crate::cli) fn directive(self) -> String {
        let level = match self {
            LogLevel::Off => return "off".to_string(),
            LogLevel::Error => "error",
            LogLevel::Warn => "warn",
            LogLevel::Info => "info",
            LogLevel::Debug => "debug",
            LogLevel::Trace => "trace",
        };
        format!(
            "warn,cooldown={level},cooldown_core={level},cooldown_cargo={level},\
cooldown_go={level},cooldown_uv={level},cooldown_registry={level},cooldown_toml_util={level}"
        )
    }
}

/// Whether the pretty (non-`--json`) report is colorized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
pub(in crate::cli) enum ColorMode {
    /// Colorize only when stdout is a terminal and `NO_COLOR` is unset (the default).
    #[default]
    Auto,
    /// Always emit ANSI color — e.g. when piping into an image/screenshot tool.
    Always,
    /// Never emit color.
    Never,
}

impl ColorMode {
    /// Resolve to a concrete on/off. `--json` output is never colorized (the value is moot there,
    /// since the colored TTY table isn't rendered); `Auto` honors the terminal and `NO_COLOR`.
    pub(in crate::cli) fn resolve(self, json: bool) -> bool {
        match self {
            ColorMode::Always => true,
            ColorMode::Never => false,
            ColorMode::Auto => {
                use std::io::IsTerminal;
                let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
                std::io::stdout().is_terminal() && !json && !no_color
            }
        }
    }

    /// Whether an interactive stderr progress display should use color.
    pub(in crate::cli) fn progress_colors(self) -> bool {
        match self {
            ColorMode::Always => true,
            ColorMode::Never => false,
            ColorMode::Auto => std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty()),
        }
    }
}

/// The parsed `cooldown` command line: a subcommand plus the global, mostly-policy flags.
///
/// Use [`Cli::parse_with_overrides`] and pass both returned values to [`run`](crate::cli::run).
#[derive(Debug, Parser)]
#[command(
    name = "cooldown",
    version,
    about = "A unified, language-agnostic dependency-cooldown CLI",
    long_about = "Refuse to adopt any dependency version younger than a minimum release age, across tools, from one policy core."
)]
pub struct Cli {
    #[command(subcommand)]
    pub(in crate::cli) command: Command,
    #[command(flatten)]
    pub(in crate::cli) global: GlobalArgs,
}

impl Cli {
    /// Parses the process arguments with command-specific help and captures explicit overrides.
    ///
    /// The typed CLI and override set come from the same [`ArgMatches`], so configuration
    /// precedence can distinguish user-supplied flags from Clap defaults.
    #[must_use]
    pub fn parse_with_overrides() -> (Self, CliOverrides) {
        let matches = Self::command().get_matches();
        let cli = match <Self as FromArgMatches>::from_arg_matches(&matches) {
            Ok(cli) => cli,
            Err(error) => error.exit(),
        };
        let overrides = CliOverrides::from_matches(&matches);
        (cli, overrides)
    }

    /// Builds the parser command with help scoped to each command's supported options.
    #[must_use]
    pub fn command() -> clap::Command {
        super::setup::configure_recovery_help(<Self as CommandFactory>::command())
    }
}

/// `--transitive <mode>`: how `check`/`fix`/`upgrade` handle too-fresh *transitive* dependencies.
/// Absent, each command acts on them by default (check fails, fix downgrades, upgrade reconciles);
/// these modes relax that. The same spelling across the three commands keeps the surface consistent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "kebab-case")]
pub(crate) enum TransitiveMode {
    /// Relax the too-fresh handling only: `check` reports violations non-fatally, `fix` leaves
    /// too-fresh transitives in place, and `upgrade` still advances matured ones but keeps a
    /// floated-up too-fresh transitive instead of reconciling it.
    Allow,
    /// Don't plan or evaluate transitive deps — a direct-only run (a re-lock can still move them;
    /// such moves stay visible as collateral rows).
    Hide,
}

/// `upgrade`/`fix --cargo-edge-policy <preserve|canonicalize|none>`: how the cargo adapter treats
/// resolved lock **edge bindings** after the whole-graph re-resolve.
/// An incremental re-resolve can silently rebind an edge between two coexisting versions a wide
/// declared range admits — a build-affecting change the per-version report cannot see.
/// `preserve` (the default) restores
/// such churn to the pre-upgrade binding; `canonicalize` prefers the highest satisfying locked
/// version whose declared `rust-version` is workspace-compatible, then falls back to the highest
/// satisfying version when none is compatible (also healing eligible pre-existing bad bindings);
/// `none` only reports.
/// Cargo-specific, so both the flag and the config key are cargo-scoped: in config it lives under
/// `[tool.cargo]` as `edge-policy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
#[value(rename_all = "kebab-case")]
pub(crate) enum EdgePolicyArg {
    /// Restore an eligible crates.io edge rebound between still-coexisting versions (the default).
    #[default]
    Preserve,
    /// Prefer the highest satisfying locked version with a workspace-compatible `rust-version`,
    /// falling back to the highest satisfying version when none is compatible.
    Canonicalize,
    /// Leave bindings as the resolver produced them; rebinds are still reported.
    None,
}

impl EdgePolicyArg {
    /// Map the CLI flag onto the core [`EdgePolicy`](cooldown_core::EdgePolicy).
    pub(in crate::cli) fn policy(self) -> cooldown_core::EdgePolicy {
        match self {
            EdgePolicyArg::Preserve => cooldown_core::EdgePolicy::Preserve,
            EdgePolicyArg::Canonicalize => cooldown_core::EdgePolicy::Canonicalize,
            EdgePolicyArg::None => cooldown_core::EdgePolicy::None,
        }
    }
}

/// `outdated --countdown <latest|soonest>`: which still-cooling upgrade the "Cooldown" column
/// counts down to when several newer versions exist. Display-only — neither value changes what is
/// adoptable, only which candidate's `age/window` the column shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
#[value(rename_all = "kebab-case")]
pub(crate) enum Countdown {
    /// Count down to the newest version maturing — the longest wait.
    Latest,
    /// Count down to the next version to mature — the soonest unlock, which an intermediate release
    /// can reach days before the newest one does (the default).
    #[default]
    Soonest,
}

impl Countdown {
    /// Map the CLI flag onto the core [`CooldownHorizon`](cooldown_core::CooldownHorizon).
    pub(in crate::cli) fn horizon(self) -> cooldown_core::CooldownHorizon {
        match self {
            Countdown::Latest => cooldown_core::CooldownHorizon::Latest,
            Countdown::Soonest => cooldown_core::CooldownHorizon::Soonest,
        }
    }
}

#[derive(Debug, Subcommand)]
pub(in crate::cli) enum Command {
    /// What could update — split into "adoptable now" vs "in cooldown".
    Outdated {
        /// Also report transitive (indirect) deps. By default the rows and the summary line cover only
        /// direct deps.
        #[arg(long)]
        transitive: bool,
        /// Also list up-to-date deps. Hidden by default so the report shows only deps with something
        /// to act on; the summary line still counts every dependency.
        #[arg(long)]
        all: bool,
        /// Hide held rows (exact `==`/`=` pins and commit pins) from the table, leaving only deps
        /// with an actionable update. A held row's `Latest` column still shows what is available.
        #[arg(long = "hide-pinned")]
        hide_pinned: bool,
        /// Which still-cooling upgrade the "Cooldown" column counts down to when several newer
        /// versions exist: `soonest` (the next version to mature, which an intermediate release can
        /// reach days earlier — the default) or `latest` (the newest version). Display-only.
        #[arg(long, value_name = "WHICH", value_enum)]
        countdown: Option<Countdown>,
        /// Exit with this code when adoptable updates exist, for CI gating. Bare `--exit-code` means
        /// 1, or pass `--exit-code=N`; omitting it keeps `outdated` informational (always exit 0).
        #[arg(
            long = "exit-code",
            value_name = "CODE",
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "1"
        )]
        exit_code: Option<u8>,
        /// Refresh lockfiles before reading them (cargo, pnpm; other tools read the existing lock).
        /// Mutates lockfiles; ignored under `--dry-run`, rejected with `--offline`.
        #[arg(long)]
        lock: bool,
        /// Print, below the table, why each blocked row is blocked — the reason the upgrade
        /// resolve gives, as `upgrade --dry-run` would (`blockedReason` in `--json` always
        /// carries it). Off by default because the reasons are sentences too wide for the table.
        #[arg(long)]
        why: bool,
    },
    /// Move direct deps to the newest version older than the cooldown; always re-locks.
    Upgrade {
        /// How to treat *transitive* (indirect) deps. Default: move them too — advance each to its
        /// newest matured version where the tool's engine can pin an undeclared package (cargo,
        /// pnpm, go, uv, bundler, hex; all other tools plan direct deps only), and reconcile any
        /// too-fresh one a re-lock drags in back down, so the new lock is gate-clean. `hide` plans
        /// direct deps only (a re-lock can still move transitives, reported as collateral);
        /// `allow` still advances the graph but leaves a floated-up too-fresh transitive in place
        /// (reported, not rolled back).
        #[arg(long, value_enum, value_name = "MODE")]
        transitive: Option<TransitiveMode>,
        /// Also compile/sync after re-locking.
        #[arg(long)]
        build: bool,
        /// Always rewrite the manifest's version constraint to the adopted version, even for in-range
        /// moves. By default the constraint is left untouched when possible; an opted-in major may
        /// widen an implicit caret/tilde ceiling. This is the only way to cross an explicit `<`/`<=`
        /// upper bound: by default such a bound holds even with `--major`. In a `Cargo.toml`, any
        /// requirement tighter than a caret, such as `~2.6`, is such a bound.
        #[arg(long)]
        rewrite: bool,
        /// How the cargo adapter treats resolved lock *edge bindings* after the re-resolve:
        /// `preserve` restores bindings the resolver churned between coexisting versions
        /// (default), `canonicalize` prefers the highest satisfying workspace-compatible version
        /// and falls back to the highest satisfying version, `none` only reports rebinds.
        /// Config: `[tool.cargo] edge-policy`.
        #[arg(long = "cargo-edge-policy", value_enum, value_name = "POLICY")]
        edge_policy: Option<EdgePolicyArg>,
        /// Trade optimality for speed: skip the slow searches that can only find further
        /// upgrades.
        /// Cargo skips retrying held targets with newly verified companions or at older versions,
        /// and drops every candidate a joint resolve names as a culprit at once.
        /// Every landed version still passes the same policy gates and lock verification, but
        /// fewer upgrades may land, and the run names the held candidates a full run may still
        /// land.
        /// Other tools are unaffected.
        /// Config: `[global]`/`[upgrade] fast`.
        #[arg(long)]
        fast: bool,
        /// Run the full search even when config sets `fast = true` (the inverse of `--fast`).
        #[arg(long = "no-fast", conflicts_with = "fast")]
        no_fast: bool,
        #[command(flatten)]
        mutation: MutationArgs,
    },
    /// Fix cooldown violations: downgrade too-fresh deps to a matured version (never upgrades).
    Fix {
        /// How to treat too-fresh *transitive* deps. Default: downgrade them too, to the newest
        /// matured version the graph still allows. `hide` skips them (direct-only fix); `allow`
        /// leaves them in place but still downgrades direct deps.
        #[arg(long, value_enum, value_name = "MODE")]
        transitive: Option<TransitiveMode>,
        /// Downgrade and rewrite exact-pinned deps too. By default a pinned cooldown violation is
        /// left in place with a warning, since a pin is a deliberate choice.
        #[arg(long = "downgrade-pinned")]
        downgrade_pinned: bool,
        /// How the cargo adapter treats resolved lock *edge bindings* after the re-resolve:
        /// `preserve` restores bindings the resolver churned between coexisting versions
        /// (default), `canonicalize` prefers the highest satisfying workspace-compatible version
        /// and falls back to the highest satisfying version, `none` only reports rebinds.
        /// Config: `[tool.cargo] edge-policy`.
        #[arg(long = "cargo-edge-policy", value_enum, value_name = "POLICY")]
        edge_policy: Option<EdgePolicyArg>,
        #[command(flatten)]
        mutation: MutationArgs,
    },
    /// Exit non-zero if anything resolved is younger than the cooldown (the CI gate).
    Check {
        /// How to treat too-fresh *transitive* deps. Default: fail the gate on them. `allow` keeps
        /// them visible but non-fatal; `hide` skips evaluating transitive deps entirely (direct-only).
        #[arg(long, value_enum, value_name = "MODE")]
        transitive: Option<TransitiveMode>,
        /// Gate every artifact in a universal lock, not just env-relevant ones.
        #[arg(long = "all-artifacts")]
        all_artifacts: bool,
        /// Fail (not just warn) on deps with no publish time.
        #[arg(long = "fail-on-unknown-age")]
        fail_on_unknown_age: bool,
        /// Fail (not just warn) when the enabled advisory feed yields no usable evidence: it is
        /// unreachable, no wired source implements it, or its data is too stale to shorten.
        ///
        /// A tool with no safe single advisory-database ecosystem mapping stays a warning.
        /// By default all of these fail open: the ordinary, stricter window stands.
        #[arg(long = "fail-on-advisory-source")]
        fail_on_advisory_source: bool,
        /// Refresh lockfiles before checking them (cargo, pnpm; other tools read the existing lock).
        /// Mutates lockfiles; ignored under `--dry-run`, rejected with `--offline`.
        #[arg(long)]
        lock: bool,
        #[command(flatten)]
        strict_native: StrictNativeArgs,
    },
    /// Record currently-young deps as acknowledged, so `check` can be adopted cleanly.
    Baseline {
        /// Drop entries whose version has aged past the resolved window or is no longer present.
        #[arg(long)]
        prune: bool,
    },
    /// Why a package is where it is: its verdict (the outdated row, with the reason behind a
    /// blocked one), every member's declaration, and every layer and rule that set its window.
    #[command(visible_alias = "why")]
    Explain {
        /// The package to explain.
        // An id of its own: the global `--package` scope shares the field name, and sharing the
        // id too would scope the run to the explained package.
        #[arg(id = "explained", value_name = "PACKAGE")]
        package: String,
    },
    /// The fully-resolved config, with the origin of each value.
    Config {
        #[command(flatten)]
        strict_native: StrictNativeArgs,
    },
    /// Scaffold a documented starter cooldown.toml (refuses to clobber).
    Init,
    /// Print the machine-readable JSON schema for `--json` output.
    Schema,
    /// Remove old inactive run traces and disposable HTTP cache entries.
    Prune {
        /// Remove artifacts older than this age, preserving active runs.
        #[arg(long, value_name = "DURATION", default_value = "30d")]
        older_than: String,
    },
    /// Recover interrupted Cargo project state without performing any other mutation.
    ///
    /// Recovery currently supports Cargo only.
    /// It uses only project location, tool selection, and reporting options.
    /// Normal policy, registry, sync, stale-lock, and dry-run options are rejected.
    Recover,
    /// Write the resolved policy down into native configs.
    Sync,
}

/// Flags shared by the mutating commands (`upgrade`, `fix`). Flattened into each so the flag is
/// scoped to where it applies (not silently accepted on every command).
#[derive(Debug, Args)]
pub(in crate::cli) struct MutationArgs {
    /// Fail (exit 1) if the mutation cannot complete cleanly.
    #[arg(long)]
    pub(in crate::cli) strict: bool,
    /// Refuse a resolve that increases any package's resolved copy count (Cargo and pnpm): the
    /// candidate whose landing added the copy is held with the versions named and the lock restored.
    /// `[tool.pnpm] single-copy` gates named packages the same way without this flag.
    #[arg(long = "fail-on-new-duplicate")]
    pub(in crate::cli) fail_on_new_duplicate: bool,
}

/// Flags shared by the policy-introspection commands (`check`, `config`). Flattened into each so
/// the strict-native controls are scoped to where they apply.
#[derive(Debug, Args)]
pub(in crate::cli) struct StrictNativeArgs {
    /// Fail when repo policy overrides a stricter native value.
    #[arg(long = "fail-on-stricter-native")]
    pub(in crate::cli) fail_on_stricter_native: bool,
    /// Override a config-set `strict-native` (the only way to turn it off).
    #[arg(long = "no-fail-on-stricter-native")]
    pub(in crate::cli) no_fail_on_stricter_native: bool,
}

#[derive(Debug, Args)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent CLI flags; clap maps each bool to a --flag"
)]
pub(in crate::cli) struct GlobalArgs {
    /// Window: "7d", "2 weeks", "36h", ISO-8601 "P7D" (default 7d).
    #[arg(long, global = true, value_name = "DUR", conflicts_with_all = ["latest", "freeze"])]
    pub(in crate::cli) min_age: Option<String>,
    /// Per-kind window for major jumps.
    #[arg(long = "min-age-major", global = true, value_name = "DUR")]
    pub(in crate::cli) min_age_major: Option<String>,
    /// Per-kind window for minor jumps.
    #[arg(long = "min-age-minor", global = true, value_name = "DUR")]
    pub(in crate::cli) min_age_minor: Option<String>,
    /// Per-kind window for patch jumps.
    #[arg(long = "min-age-patch", global = true, value_name = "DUR")]
    pub(in crate::cli) min_age_patch: Option<String>,
    /// Opt OUT (window = 0) — the explicit, audited escape hatch.
    #[arg(long, global = true, alias = "no-min-age", conflicts_with_all = ["min_age", "freeze"])]
    pub(in crate::cli) latest: bool,
    /// An absolute cutoff instead of a rolling window (reproducible).
    #[arg(long, global = true, value_name = "DATE", conflicts_with_all = ["min_age", "latest"])]
    pub(in crate::cli) freeze: Option<String>,
    /// Exempt matching packages from the cooldown (repeatable, audited).
    #[arg(long, global = true, value_name = "GLOB")]
    pub(in crate::cli) allow: Vec<String>,
    /// Consult the advisory feed (OSV): a candidate that fixes an advisory affecting the
    /// current pin renders as a flagged row ("fixes GHSA-…").
    ///
    /// Config: `[advisories] enabled`.
    #[arg(long, global = true)]
    pub(in crate::cli) advisories: bool,
    /// Don't consult the advisory feed (the inverse of `--advisories`).
    #[arg(long = "no-advisories", global = true, conflicts_with = "advisories")]
    pub(in crate::cli) no_advisories: bool,
    /// The SECURITY window replacing the ordinary one for advisory-fixing versions —
    /// min-clamped, so it only ever shortens.
    ///
    /// Setting it selects the shorten mode and enables the feed.
    /// Config: `[advisories] min-age` + `mode = "shorten"`.
    #[arg(long = "advisory-min-age", global = true, value_name = "DUR")]
    pub(in crate::cli) advisory_min_age: Option<String>,
    /// The minimum normalized advisory severity that earns the security window:
    /// low|moderate|high|critical (default high).
    ///
    /// Setting it enables the feed.
    /// Config: `[advisories] severity`.
    #[arg(long = "advisory-severity", global = true, value_name = "SEV")]
    pub(in crate::cli) advisory_severity: Option<String>,
    /// Allow major version changes. Default: ON for `outdated` (so a new major is discoverable),
    /// OFF for `upgrade`/`check`/etc. (a major bump is usually breaking work you opt into). For
    /// `upgrade`/`fix` it applies to every eligible dependency; narrow it with `--package`.
    /// Explicit manifest upper bounds and configured `max-major` ceilings still hold.
    #[arg(long, global = true)]
    pub(in crate::cli) major: bool,
    /// Stay within the current major (the inverse of `--major`; alias `--minor`). Useful for
    /// clean `outdated` output in CI, where `outdated` otherwise shows cross-major candidates.
    #[arg(
        long = "no-major",
        visible_alias = "minor",
        global = true,
        conflicts_with = "major"
    )]
    pub(in crate::cli) no_major: bool,
    /// Cap npm-family candidates at the registry's `latest` dist-tag (the default). The tag is the
    /// maintainer's own "this is current" pointer, so a stable release above it — a premature or
    /// abandoned major the maintainer kept releasing below — is held, not proposed.
    #[arg(long = "respect-dist-tags", global = true)]
    pub(in crate::cli) respect_dist_tags: bool,
    /// Adopt npm-family releases above the `latest` dist-tag too (the inverse of
    /// `--respect-dist-tags`). The deliberate escape hatch for taking a release the registry's
    /// current `latest` tag points below.
    #[arg(
        long = "no-respect-dist-tags",
        global = true,
        conflicts_with = "respect_dist_tags"
    )]
    pub(in crate::cli) no_respect_dist_tags: bool,
    /// Scope the command to matching packages (repeatable).
    #[arg(long, short = 'p', global = true, value_name = "GLOB")]
    pub(in crate::cli) package: Vec<String>,
    /// Restrict to tool(s) — `cargo`, `go`, `uv`, … (aliases like `rust`/`pnpm` accepted);
    /// repeatable / comma-separated (default: all detected).
    #[arg(
        long,
        global = true,
        value_name = "TOOL",
        value_delimiter = ',',
        env = "COOLDOWN_TOOL"
    )]
    pub(in crate::cli) tool: Vec<String>,
    /// Only the Rust/Cargo tool — skip detecting/enumerating Go, Python, and Node entirely
    /// (shorthand for `--tool cargo`; the right default for a Cargo workspace in a polyglot monorepo).
    #[arg(long, global = true, conflicts_with = "tool")]
    pub(in crate::cli) cargo: bool,
    /// Directories never scanned, `.gitignore`-style — overrides the `[global]`/`[<command>]` config
    /// lists (per-tool `[tool.*]` excludes still apply). Repeatable.
    #[arg(long = "exclude-folders", global = true, value_name = "GLOB")]
    pub(in crate::cli) exclude_folders: Vec<String>,
    /// Workspace members dropped from reports by package-name glob — overrides the
    /// `[global]`/`[<command>]` config lists (per-tool `[tool.*]` excludes still apply). Repeatable.
    #[arg(long = "exclude-packages", global = true, value_name = "GLOB")]
    pub(in crate::cli) exclude_packages: Vec<String>,
    /// Dot-directories scanned after all, `.gitignore`-style (detection skips them by default) —
    /// overrides the `[global]`/`[<command>]` config lists. A dot-directory nested inside one
    /// stays skipped unless it matches too; `.git` is never scanned, and `--exclude-folders` still
    /// prunes. Repeatable.
    #[arg(long = "include-hidden", global = true, value_name = "GLOB")]
    pub(in crate::cli) include_hidden: Vec<String>,
    /// Don't honor `.gitignore` while detecting projects (the rare repo whose lockfiles are
    /// themselves ignored). By default detection skips gitignored paths — correct and faster.
    #[arg(long = "no-gitignore", global = true)]
    pub(in crate::cli) no_gitignore: bool,
    /// Diagnostic log verbosity on stderr (`RUST_LOG` overrides). One of: off, error, warn, info,
    /// debug, trace.
    #[arg(
        long = "log-level",
        global = true,
        value_name = "LEVEL",
        value_enum,
        default_value_t = LogLevel::Off,
        env = "COOLDOWN_LOG"
    )]
    pub(in crate::cli) log_level: LogLevel,
    /// Disable the diagnostic run trace recorded for upgrade, fix, and outdated.
    #[arg(long = "no-trace", global = true, env = "COOLDOWN_NO_TRACE", value_parser = parse_switch)]
    pub(in crate::cli) no_trace: bool,
    /// Record the run trace in full: every release list and filtered release where it occurs, and
    /// native output as it arrives. The default compacts repeated evidence.
    #[arg(
        long = "full-trace",
        global = true,
        env = "COOLDOWN_FULL_TRACE",
        value_parser = parse_switch
    )]
    pub(in crate::cli) full_trace: bool,
    /// Store traces in this directory instead of the user configuration directory.
    #[arg(long = "trace-dir", global = true, env = "COOLDOWN_TRACE_DIR")]
    pub(in crate::cli) trace_dir: Option<Utf8PathBuf>,
    /// Suppress human-facing progress. `--quiet` is an alias for agentic callers that only want the
    /// final report; redirected stderr otherwise receives plain, non-colored progress lines.
    #[arg(long = "no-progress", visible_alias = "quiet", global = true)]
    pub(in crate::cli) no_progress: bool,
    /// List every source package on its own line instead of `first (+N others)`.
    #[arg(long = "list-packages", global = true)]
    pub(in crate::cli) list_packages: bool,
    /// Show the "Used by" column as workspace paths instead of package names.
    #[arg(long = "paths", global = true)]
    pub(in crate::cli) paths: bool,
    /// Add the "Project" column attributing each row to its project. Without the flag it remains
    /// hidden unless otherwise identical rows need project paths to distinguish them. No effect in
    /// a single-root repo (there is no distinct project to show).
    #[arg(long = "show-projects", global = true)]
    pub(in crate::cli) show_projects: bool,
    /// Suppress actionable tips (e.g. the `--major` command `upgrade` prints when it holds back a
    /// cross-major update). The reports and their counts are unaffected.
    #[arg(long = "no-suggestions", global = true)]
    pub(in crate::cli) no_suggestions: bool,
    /// Downgrade a stale/absent lock from failure to a warning and skip that project's dependency
    /// evaluation.
    #[arg(
        long = "allow-stale-lock",
        global = true,
        env = "COOLDOWN_ALLOW_STALE_LOCK",
        value_parser = parse_switch
    )]
    pub(in crate::cli) allow_stale_lock: bool,
    /// Sync the policy into native config (e.g. uv `exclude-newer`) before running this command, so
    /// cooldown.toml stays the source of truth. No-op under `--dry-run`.
    #[arg(long, global = true)]
    pub(in crate::cli) sync: bool,
    /// Resolve and print the plan; never mutate.
    #[arg(
        long = "dry-run",
        short = 'n',
        global = true,
        env = "COOLDOWN_DRY_RUN",
        value_parser = parse_switch
    )]
    pub(in crate::cli) dry_run: bool,
    /// Use the registry cache only and report an error if a required answer is missing.
    /// `upgrade` and `fix` refuse it for a Go project.
    #[arg(long, global = true, env = "COOLDOWN_OFFLINE", value_parser = parse_switch)]
    pub(in crate::cli) offline: bool,
    /// Ignore the HTTP cache and Cargo memos; always hit the registry (use in CI gates).
    #[arg(long, global = true, visible_alias = "no-cache")]
    pub(in crate::cli) fresh: bool,
    /// Disable Cargo's reuse of rejections and command outcomes while retaining HTTP caching.
    #[arg(long, global = true, env = "COOLDOWN_NO_MEMO", value_parser = parse_switch)]
    pub(in crate::cli) no_memo: bool,
    /// How many registry requests to run concurrently — sets both the fan-out width and the
    /// per-host in-flight cap. Higher finishes a large workspace faster; too high can trip a
    /// registry's rate limit. Defaults to 16; also settable per-section in config as `concurrency`.
    #[arg(long, global = true, value_name = "N", env = "COOLDOWN_CONCURRENCY")]
    pub(in crate::cli) concurrency: Option<usize>,
    /// How long a request may keep starting retries against a registry that answers 429 or a 5xx,
    /// from its first refusal ("90s", "10m"). A 429 pauses every request to that host; a 5xx
    /// delays only the refused request. `0` gives up at the first refusal. Defaults to 2 minutes.
    #[arg(
        long,
        global = true,
        value_name = "DUR",
        env = "COOLDOWN_RETRY_FOR",
        value_parser = parse_retry_for
    )]
    pub(in crate::cli) retry_for: Option<std::time::Duration>,
    /// How many ecosystems run at once.
    /// Every detected tool runs in its own lane by default; `1` runs them one after another.
    /// Also settable per-section in config as `jobs`.
    #[arg(long, global = true, value_name = "N", env = "COOLDOWN_JOBS")]
    pub(in crate::cli) jobs: Option<std::num::NonZeroUsize>,
    /// Ignore the native config layer (reproducibility / debugging).
    #[arg(long = "no-native", global = true)]
    pub(in crate::cli) no_native: bool,
    /// Ignore the global config layer.
    #[arg(long = "no-global", global = true)]
    pub(in crate::cli) no_global: bool,
    /// Load one extra, highest-precedence file layer (still below env/flags).
    #[arg(long, global = true, value_name = "PATH", env = "COOLDOWN_CONFIG")]
    pub(in crate::cli) config: Option<Utf8PathBuf>,
    /// Run as if from <path>.
    #[arg(long = "dir", short = 'C', global = true, value_name = "PATH")]
    pub(in crate::cli) dir: Option<Utf8PathBuf>,
    /// Machine-readable output (never changes the exit code).
    #[arg(long, global = true)]
    pub(in crate::cli) json: bool,
    /// When to colorize the pretty report: auto (TTY + `NO_COLOR` unset), always, or never.
    /// `--color always` forces ANSI even when piped (e.g. into a screenshot tool).
    #[arg(
        long,
        global = true,
        value_name = "WHEN",
        value_enum,
        default_value_t = ColorMode::Auto
    )]
    pub(in crate::cli) color: ColorMode,
    /// Evaluate as if the current time were this RFC3339 instant or `YYYY-MM-DD` date, instead of the
    /// system clock. Debug builds only (hidden); it exists to regenerate the README screenshots
    /// reproducibly. Releases dated after it are treated as not-yet-published.
    #[cfg(debug_assertions)]
    #[arg(long, global = true, value_name = "DATE", hide = true)]
    pub(in crate::cli) now: Option<String>,
}

impl GlobalArgs {
    pub(in crate::cli) const fn rejection_memo_enabled(&self, fresh: bool) -> bool {
        !(self.no_memo || fresh)
    }

    /// The evaluation-clock override (`--now`), parsed to an instant. Always `None` in release
    /// builds — the flag exists only in debug builds — so production runs read the system clock.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError`](cooldown_core::CoreError) if the value is not an RFC3339 instant or a
    /// `YYYY-MM-DD` date.
    pub(in crate::cli) fn now_override(
        &self,
    ) -> Result<Option<jiff::Timestamp>, cooldown_core::CoreError> {
        std::cfg_select! {
            debug_assertions => self
                .now
                .as_deref()
                .map(cooldown_core::duration::parse_freeze)
                .transpose(),
            _ => Ok(None),
        }
    }
}

/// The flags the user set *explicitly* (on the command line or via an env var), captured once from
/// the parsed [`ArgMatches`].
///
/// Resolution precedence is `explicit CLI flag > [<command>] config > [global] config > built-in
/// default`; a `None` field here means "not set on the CLI", so the config or default is used. This
/// is the one place that needs `ArgMatches`, because a clap `bool` flag can't otherwise distinguish
/// "passed `--flag`" from "defaulted to false".
#[derive(Debug, Clone, Copy, Default)]
pub struct CliOverrides {
    pub(crate) major: Option<bool>,
    pub(crate) respect_dist_tags: Option<bool>,
    pub(crate) gitignore: Option<bool>,
    pub(crate) all: Option<bool>,
    pub(crate) all_artifacts: Option<bool>,
    pub(crate) allow_stale_lock: Option<bool>,
    pub(crate) fail_on_unknown_age: Option<bool>,
    /// `check --fail-on-advisory-source` — refuse to certify without the advisory feed.
    pub(crate) fail_on_advisory_source: Option<bool>,
    pub(crate) strict: Option<bool>,
    /// `upgrade`/`fix --fail-on-new-duplicate` — refuse a resolve that adds a second copy of any
    /// package.
    pub(crate) fail_on_new_duplicate: Option<bool>,
    pub(crate) build: Option<bool>,
    /// `upgrade --fast` / `--no-fast` — trade optimality for speed, if set on the CLI.
    pub(crate) fast: Option<bool>,
    /// `outdated --transitive` — list indirect deps in the report (a bool; outdated-only).
    pub(crate) transitive: Option<bool>,
    pub(crate) downgrade_pinned: Option<bool>,
    /// `check`/`fix`/`upgrade --transitive <allow|hide>` — the shared transitive-handling mode, if
    /// set on the CLI. Absent, each command acts on transitives by default.
    pub(crate) transitive_mode: Option<TransitiveMode>,
    /// `outdated --exit-code [N]` — the CI gate exit code, if set on the CLI.
    pub(crate) exit_code: Option<u8>,
    /// `outdated --hide-pinned` — CLI-only display filter (not config-backed).
    pub(crate) hide_pinned: Option<bool>,
    /// `outdated --why` — CLI-only display control (not config-backed): print each blocked row's
    /// reason below the table.
    pub(crate) why: Option<bool>,
    /// `outdated --countdown <latest|soonest>` — CLI-only display control (not config-backed);
    /// `None` falls back to [`Countdown::Soonest`].
    pub(crate) countdown: Option<Countdown>,
    /// `upgrade --rewrite` — CLI-only manifest-rewrite control (not config-backed).
    pub(crate) rewrite: Option<bool>,
    /// `upgrade`/`fix --cargo-edge-policy <preserve|canonicalize|none>` — the cargo lock
    /// edge-binding policy, if set on the CLI (`[tool.cargo] edge-policy` supplies the default
    /// otherwise).
    pub(crate) edge_policy: Option<cooldown_core::EdgePolicy>,
    /// `check`/`config --fail-on-stricter-native` — CLI-only (not config-backed).
    pub(crate) fail_on_stricter_native: Option<bool>,
    /// `check`/`config --no-fail-on-stricter-native` — CLI-only override of a config `strict-native`.
    pub(crate) no_fail_on_stricter_native: Option<bool>,
    /// `check`/`outdated --lock` — CLI-only pre-read lock refresh.
    pub(crate) lock: Option<bool>,
    pub(crate) dry_run: Option<bool>,
    pub(crate) offline: Option<bool>,
    pub(crate) fresh: Option<bool>,
    pub(crate) json: Option<bool>,
}

impl CliOverrides {
    /// Capture which flags were given explicitly (on the CLI or via their env var, which can also
    /// turn one off).
    #[must_use]
    pub fn from_matches(matches: &ArgMatches) -> Self {
        let switch = |id: &str| set_on_cli(matches, id).then(|| matches.get_flag(id));
        // A flag decides over a variable, so `--fresh` turns `COOLDOWN_OFFLINE` off.
        let offline_by_variable = matches.value_source("offline") == Some(ValueSource::EnvVariable);
        CliOverrides {
            // `--major` forces cross-major on; `--no-major` (alias `--minor`) forces it off.
            major: if set_on_cli(matches, "major") {
                Some(true)
            } else if set_on_cli(matches, "no_major") {
                Some(false)
            } else {
                None
            },
            // `--respect-dist-tags` forces the npm `latest` cap on; `--no-respect-dist-tags`
            // forces it off.
            respect_dist_tags: if set_on_cli(matches, "respect_dist_tags") {
                Some(true)
            } else if set_on_cli(matches, "no_respect_dist_tags") {
                Some(false)
            } else {
                None
            },
            // `--no-gitignore` is the only CLI control; the default (on) lives in config/built-in.
            gitignore: set_on_cli(matches, "no_gitignore").then_some(false),
            allow_stale_lock: switch("allow_stale_lock"),
            // Per-command flags: probe the owning subcommand directly. The root never registers
            // them, so `set_on_cli`'s root `value_source` would panic on an unknown id.
            all: set_on_subcommand(matches, "outdated", "all").then_some(true),
            all_artifacts: set_on_subcommand(matches, "check", "all_artifacts").then_some(true),
            fail_on_unknown_age: set_on_subcommand(matches, "check", "fail_on_unknown_age")
                .then_some(true),
            fail_on_advisory_source: set_on_subcommand(matches, "check", "fail_on_advisory_source")
                .then_some(true),
            build: set_on_subcommand(matches, "upgrade", "build").then_some(true),
            // `--fast` forces the shortened search on; `--no-fast` forces it off over a config
            // `fast = true`.
            fast: if set_on_subcommand(matches, "upgrade", "fast") {
                Some(true)
            } else if set_on_subcommand(matches, "upgrade", "no_fast") {
                Some(false)
            } else {
                None
            },
            hide_pinned: set_on_subcommand(matches, "outdated", "hide_pinned").then_some(true),
            why: set_on_subcommand(matches, "outdated", "why").then_some(true),
            // `--countdown <latest|soonest>` carries an enum value under `outdated`; absent, the
            // report keeps its `soonest` default.
            countdown: matches
                .subcommand_matches("outdated")
                .and_then(|sub| sub.get_one::<Countdown>("countdown").copied()),
            rewrite: set_on_subcommand(matches, "upgrade", "rewrite").then_some(true),
            // `--cargo-edge-policy <policy>` carries an enum value on the mutating commands; only
            // the active subcommand holds a value, so take it from whichever ran.
            edge_policy: ["upgrade", "fix"]
                .iter()
                .find_map(|command| {
                    matches
                        .subcommand_matches(command)
                        .and_then(|sub| sub.get_one::<EdgePolicyArg>("edge_policy").copied())
                })
                .map(EdgePolicyArg::policy),
            // `--strict` is shared by the mutating commands (flattened into both `upgrade` and `fix`).
            strict: (set_on_subcommand(matches, "upgrade", "strict")
                || set_on_subcommand(matches, "fix", "strict"))
            .then_some(true),
            // `--fail-on-new-duplicate` rides on the same flattened mutation args.
            fail_on_new_duplicate: (set_on_subcommand(matches, "upgrade", "fail_on_new_duplicate")
                || set_on_subcommand(matches, "fix", "fail_on_new_duplicate"))
            .then_some(true),
            // The strict-native pair is shared by `check` and `config`.
            fail_on_stricter_native: (set_on_subcommand(
                matches,
                "check",
                "fail_on_stricter_native",
            ) || set_on_subcommand(
                matches,
                "config",
                "fail_on_stricter_native",
            ))
            .then_some(true),
            no_fail_on_stricter_native: (set_on_subcommand(
                matches,
                "check",
                "no_fail_on_stricter_native",
            ) || set_on_subcommand(
                matches,
                "config",
                "no_fail_on_stricter_native",
            ))
            .then_some(true),
            lock: (set_on_subcommand(matches, "check", "lock")
                || set_on_subcommand(matches, "outdated", "lock"))
            .then_some(true),
            // `outdated --transitive` is a bool (list indirect deps in the report).
            transitive: set_on_subcommand(matches, "outdated", "transitive").then_some(true),
            downgrade_pinned: set_on_subcommand(matches, "fix", "downgrade_pinned").then_some(true),
            // `--transitive <allow|hide>` is the shared enum on `check`/`fix`/`upgrade`; only the
            // active subcommand carries a value, so take it from whichever ran.
            transitive_mode: ["check", "fix", "upgrade"].iter().find_map(|command| {
                matches
                    .subcommand_matches(command)
                    .and_then(|sub| sub.get_one::<TransitiveMode>("transitive").copied())
            }),
            // `--exit-code [N]` carries an optional value under `outdated`.
            exit_code: matches
                .subcommand_matches("outdated")
                .and_then(|sub| sub.get_one::<u8>("exit_code").copied()),
            dry_run: switch("dry_run"),
            offline: if offline_by_variable && set_on_cli(matches, "fresh") {
                Some(false)
            } else {
                switch("offline")
            },
            fresh: switch("fresh"),
            json: switch("json"),
        }
    }
}

/// Whether `id` was set on the command line or via its env var (not by a default). A global arg can
/// land in either the root or the subcommand matches, so check both.
fn set_on_cli(matches: &ArgMatches, id: &str) -> bool {
    fn explicit(source: Option<ValueSource>) -> bool {
        matches!(
            source,
            Some(ValueSource::CommandLine | ValueSource::EnvVariable)
        )
    }
    explicit(matches.value_source(id))
        || matches
            .subcommand()
            .is_some_and(|(_, sub)| explicit(sub.value_source(id)))
}

/// Whether `id` was explicitly set under the `command` subcommand. Used for per-command flags (e.g.
/// `fix --transitive`) that the *root* matches do not know — [`set_on_cli`]'s root `value_source`
/// would panic on an id the root command never registered.
fn set_on_subcommand(matches: &ArgMatches, command: &str, id: &str) -> bool {
    matches.subcommand_matches(command).is_some_and(|sub| {
        matches!(
            sub.value_source(id),
            Some(ValueSource::CommandLine | ValueSource::EnvVariable)
        )
    })
}

/// Parses the value of an environment variable that turns an option on or off.
pub(super) fn parse_switch(value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => Err(format!(
            "expected one of 1/true/yes/on or 0/false/no/off, got {other:?}"
        )),
    }
}

/// Parses `--retry-for` in the spelling of the other duration flags ("90s", "1.5s", "P1D"), keeping
/// subseconds, and a bare `0` as no retry.
fn parse_retry_for(value: &str) -> Result<std::time::Duration, cooldown_core::CoreError> {
    let invalid = |reason: String| {
        cooldown_core::CoreError::Config(format!("invalid duration {value:?}: {reason}"))
    };
    if value.trim() == "0" {
        return Ok(std::time::Duration::ZERO);
    }
    let span: jiff::Span = value
        .trim()
        .parse()
        .map_err(|error| invalid(format!("{error}")))?;
    let duration = span
        .to_duration(jiff::SpanRelativeTo::days_are_24_hours())
        .map_err(|error| invalid(format!("{error}")))?;
    std::time::Duration::try_from(duration).map_err(|_| invalid("it is negative".to_string()))
}

#[cfg(test)]
mod tests {
    use super::{Cli, CliOverrides};
    use clap::Parser;
    use color_eyre::eyre;

    fn overrides(args: &[&str]) -> CliOverrides {
        let matches = Cli::command().get_matches_from(args);
        CliOverrides::from_matches(&matches)
    }

    fn exhaustively_destructure_overrides(overrides: CliOverrides) {
        let CliOverrides {
            major,
            respect_dist_tags,
            gitignore,
            all,
            all_artifacts,
            allow_stale_lock,
            fail_on_unknown_age,
            fail_on_advisory_source,
            strict,
            fail_on_new_duplicate,
            build,
            fast,
            transitive,
            downgrade_pinned,
            transitive_mode,
            exit_code,
            hide_pinned,
            why,
            countdown,
            rewrite,
            edge_policy,
            fail_on_stricter_native,
            no_fail_on_stricter_native,
            lock,
            dry_run,
            offline,
            fresh,
            json,
        } = overrides;
        let _ = (
            major,
            respect_dist_tags,
            gitignore,
            all,
            all_artifacts,
            allow_stale_lock,
            fail_on_unknown_age,
            fail_on_advisory_source,
            strict,
            fail_on_new_duplicate,
            build,
            fast,
            transitive,
            downgrade_pinned,
            transitive_mode,
            exit_code,
            hide_pinned,
            why,
            countdown,
            rewrite,
            edge_policy,
            fail_on_stricter_native,
            no_fail_on_stricter_native,
            lock,
            dry_run,
            offline,
            fresh,
            json,
        );
    }

    #[test]
    fn rejection_memo_flags() -> eyre::Result<()> {
        for (args, enabled) in [
            (vec!["cooldown", "upgrade"], true),
            (vec!["cooldown", "--no-memo", "upgrade"], false),
            (vec!["cooldown", "upgrade", "--no-memo"], false),
            (vec!["cooldown", "upgrade", "--fresh"], false),
            (vec!["cooldown", "upgrade", "--no-cache"], false),
        ] {
            let command = <Cli as clap::CommandFactory>::command()
                .mut_arg("no_memo", |arg| arg.env(None::<&str>));
            let matches =
                crate::cli::setup::configure_recovery_help(command).try_get_matches_from(args)?;
            let cli = <Cli as clap::FromArgMatches>::from_arg_matches(&matches)?;
            assert_eq!(cli.global.rejection_memo_enabled(cli.global.fresh), enabled);
            if cli.global.no_memo {
                assert!(!cli.global.fresh, "--no-memo preserves HTTP caching");
            }
        }
        let cli = Cli::try_parse_from(["cooldown", "upgrade"])?;
        assert!(!cli.global.rejection_memo_enabled(true));
        Ok(())
    }

    #[test]
    fn rejection_memo_environment() -> eyre::Result<()> {
        const CHILD_EXPECTATION: &str = "COOLDOWN_TEST_MEMO_EXPECTATION";
        if let Ok(expected) = std::env::var(CHILD_EXPECTATION) {
            let cli = Cli::try_parse_from(["cooldown", "upgrade"])?;
            assert_eq!(cli.global.rejection_memo_enabled(false), expected == "true");
            assert!(!cli.global.fresh);
            return Ok(());
        }

        // Child processes isolate clap's environment reads from concurrently running tests.
        for (value, enabled) in [("true", "false"), ("false", "true")] {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "cli::args::tests::rejection_memo_environment",
                    "--nocapture",
                ])
                .env("COOLDOWN_NO_MEMO", value)
                .env(CHILD_EXPECTATION, enabled)
                .output()?;
            assert!(
                output.status.success(),
                "environment parse failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }
        Ok(())
    }

    #[test]
    fn unset_flags_have_no_override() {
        let ov = overrides(&["cooldown", "outdated"]);
        assert_eq!(ov.major, None);
        assert_eq!(ov.gitignore, None);
        assert_eq!(ov.all, None);
        assert_eq!(ov.strict, None);
    }

    #[test]
    fn major_and_no_major_map_to_explicit_true_and_false() {
        assert_eq!(
            overrides(&["cooldown", "outdated", "--major"]).major,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "outdated", "--no-major"]).major,
            Some(false)
        );
        assert_eq!(
            overrides(&["cooldown", "outdated", "--minor"]).major,
            Some(false)
        );
        assert_eq!(
            overrides(&["cooldown", "outdated", "--no-gitignore"]).gitignore,
            Some(false)
        );
    }

    #[test]
    fn respect_dist_tags_pair_maps_to_explicit_true_and_false() {
        assert_eq!(
            overrides(&["cooldown", "outdated", "--respect-dist-tags"]).respect_dist_tags,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "outdated", "--no-respect-dist-tags"]).respect_dist_tags,
            Some(false)
        );
        assert_eq!(overrides(&["cooldown", "outdated"]).respect_dist_tags, None);
    }

    #[test]
    fn global_flags_are_detected_before_or_after_the_subcommand() {
        // A genuinely global flag propagates whether it comes before or after the subcommand.
        assert_eq!(
            overrides(&["cooldown", "outdated", "--dry-run"]).dry_run,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "--dry-run", "outdated"]).dry_run,
            Some(true)
        );
    }

    #[test]
    fn per_command_flags_are_captured_from_their_subcommand() {
        assert_eq!(
            overrides(&["cooldown", "outdated", "--all"]).all,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "upgrade", "--strict"]).strict,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "fix", "--strict"]).strict,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "outdated", "--exit-code=2"]).exit_code,
            Some(2)
        );
        assert_eq!(
            overrides(&["cooldown", "check", "--fail-on-stricter-native"]).fail_on_stricter_native,
            Some(true)
        );
        assert_eq!(overrides(&["cooldown", "check", "--lock"]).lock, Some(true));
        assert_eq!(
            overrides(&["cooldown", "outdated", "--lock"]).lock,
            Some(true)
        );
    }

    /// The duplicate-copy gate rides on the flattened mutation args of both mutating commands, and
    /// `--why` is `outdated`'s own; each must be captured from its subcommand.
    #[test]
    fn duplicate_gate_and_why_flags_are_captured_from_their_subcommands() {
        assert_eq!(
            overrides(&["cooldown", "upgrade", "--fail-on-new-duplicate"]).fail_on_new_duplicate,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "fix", "--fail-on-new-duplicate"]).fail_on_new_duplicate,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "outdated", "--why"]).why,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "outdated"]).fail_on_new_duplicate,
            None
        );
    }

    #[test]
    fn every_override_field_is_captured_when_its_flag_is_passed() {
        exhaustively_destructure_overrides(CliOverrides::default());

        assert_eq!(
            overrides(&["cooldown", "outdated", "--major"]).major,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "outdated", "--no-gitignore"]).gitignore,
            Some(false)
        );
        assert_eq!(
            overrides(&["cooldown", "outdated", "--all"]).all,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "check", "--all-artifacts"]).all_artifacts,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "check", "--allow-stale-lock"]).allow_stale_lock,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "check", "--fail-on-unknown-age"]).fail_on_unknown_age,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "check", "--fail-on-advisory-source"]).fail_on_advisory_source,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "upgrade", "--strict"]).strict,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "upgrade", "--build"]).build,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "upgrade", "--fast"]).fast,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "upgrade", "--no-fast"]).fast,
            Some(false)
        );
        assert_eq!(overrides(&["cooldown", "upgrade"]).fast, None);

        assert_eq!(
            overrides(&["cooldown", "outdated", "--transitive"]).transitive,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "fix", "--downgrade-pinned"]).downgrade_pinned,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "check", "--transitive", "allow"]).transitive_mode,
            Some(super::TransitiveMode::Allow)
        );
        assert_eq!(
            overrides(&["cooldown", "outdated", "--exit-code=7"]).exit_code,
            Some(7)
        );
        assert_eq!(
            overrides(&["cooldown", "outdated", "--hide-pinned"]).hide_pinned,
            Some(true)
        );

        assert_eq!(
            overrides(&["cooldown", "outdated", "--countdown", "latest"]).countdown,
            Some(super::Countdown::Latest)
        );
        assert_eq!(
            overrides(&["cooldown", "upgrade", "--rewrite"]).rewrite,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "check", "--fail-on-stricter-native"]).fail_on_stricter_native,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "config", "--no-fail-on-stricter-native"])
                .no_fail_on_stricter_native,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "outdated", "--lock"]).lock,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "check", "--dry-run"]).dry_run,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "check", "--offline"]).offline,
            Some(true)
        );
        assert_eq!(
            overrides(&["cooldown", "check", "--fresh"]).fresh,
            Some(true)
        );
        assert_eq!(overrides(&["cooldown", "check", "--json"]).json, Some(true));
    }

    #[test]
    fn per_command_flags_are_rejected_on_the_wrong_command() {
        // The whole point of scoping: a flag is an error where it does not apply, not silently
        // accepted. `--hide-pinned` belongs to `outdated`, not `check`.
        let parsed = Cli::command().try_get_matches_from(["cooldown", "check", "--hide-pinned"]);
        assert!(parsed.is_err());
        // `--strict` belongs to the mutating commands, not `outdated`.
        let parsed = Cli::command().try_get_matches_from(["cooldown", "outdated", "--strict"]);
        assert!(parsed.is_err());
        // `--lock` belongs to read-only commands that can refresh before reading, not mutating
        // commands that already lock as part of their operation.
        let parsed = Cli::command().try_get_matches_from(["cooldown", "upgrade", "--lock"]);
        assert!(parsed.is_err());
        // `--fast` shortens only `upgrade`'s search; `fix` has no such search to shorten.
        let parsed = Cli::command().try_get_matches_from(["cooldown", "fix", "--fast"]);
        assert!(parsed.is_err());
        // `--fast` and `--no-fast` contradict each other.
        let parsed =
            Cli::command().try_get_matches_from(["cooldown", "upgrade", "--fast", "--no-fast"]);
        assert!(parsed.is_err());
    }

    #[test]
    fn fix_flags_are_explicit_overrides() {
        let ov = overrides(&[
            "cooldown",
            "fix",
            "--transitive",
            "hide",
            "--downgrade-pinned",
        ]);
        assert_eq!(ov.transitive_mode, Some(super::TransitiveMode::Hide));
        assert_eq!(ov.downgrade_pinned, Some(true));
    }

    #[test]
    fn transitive_mode_is_captured_from_check_fix_or_upgrade() {
        assert_eq!(
            overrides(&["cooldown", "check", "--transitive", "allow"]).transitive_mode,
            Some(super::TransitiveMode::Allow)
        );
        assert_eq!(
            overrides(&["cooldown", "upgrade", "--transitive", "hide"]).transitive_mode,
            Some(super::TransitiveMode::Hide)
        );
        // Default (no flag) leaves it unset, so each command applies its own act-on-transitives default.
        assert_eq!(overrides(&["cooldown", "fix"]).transitive_mode, None);
    }

    #[test]
    fn outdated_transitive_is_a_bool_override() {
        assert_eq!(
            overrides(&["cooldown", "outdated", "--transitive"]).transitive,
            Some(true)
        );
        assert_eq!(overrides(&["cooldown", "outdated"]).transitive, None);
    }

    #[test]
    fn outdated_countdown_captures_the_selected_horizon() {
        assert_eq!(
            overrides(&["cooldown", "outdated", "--countdown", "soonest"]).countdown,
            Some(super::Countdown::Soonest)
        );
        assert_eq!(
            overrides(&["cooldown", "outdated", "--countdown", "latest"]).countdown,
            Some(super::Countdown::Latest)
        );
        // Absent, it is unset, so the report keeps its `soonest` default.
        assert_eq!(overrides(&["cooldown", "outdated"]).countdown, None);
    }

    #[test]
    fn parser_accepts_full_command_shape() {
        let cli = Cli::parse_from(["cooldown", "check", "--json"]);
        std::assert_matches!(cli.command, super::Command::Check { .. });
        assert!(cli.global.json);
    }

    /// The package `explain` names is its subject, not a `--package` scope: the run still judges
    /// it among every planned move.
    #[test]
    fn the_explained_package_does_not_scope_the_run() {
        let cli = Cli::parse_from(["cooldown", "explain", "rayon"]);
        std::assert_matches!(&cli.command, super::Command::Explain { package } if package == "rayon");
        assert!(cli.global.package.is_empty(), "{:?}", cli.global.package);

        let cli = Cli::parse_from(["cooldown", "explain", "rayon", "--package", "rayon-*"]);
        std::assert_matches!(&cli.command, super::Command::Explain { package } if package == "rayon");
        assert_eq!(cli.global.package, ["rayon-*"]);
    }

    #[test]
    fn parser_accepts_recovery_only_command() {
        let cli = Cli::parse_from(["cooldown", "recover"]);
        std::assert_matches!(cli.command, super::Command::Recover);
    }

    #[test]
    fn parser_accepts_both_progress_suppression_names() {
        let no_progress = Cli::parse_from(["cooldown", "outdated", "--no-progress"]);
        assert!(no_progress.global.no_progress);

        let quiet = Cli::parse_from(["cooldown", "--quiet", "outdated"]);
        assert!(quiet.global.no_progress);
    }
}
