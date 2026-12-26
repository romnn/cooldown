//! Shared, tool-agnostic harness for the temp-dir convergence integration tests.
//!
//! Each test creates a fresh temp dir, writes a minimal project fixture on the fly (a fresh temp
//! dir is the same deterministic starting state every run — no checked-in repos, no stale-lock
//! drift), seeds a starting lock with the ecosystem's own package manager, runs the real
//! `cooldown` binary against it, and parses the `--json` envelope.
//!
//! The fixtures pin the resolution clock to a fixed instant via the cooldown `--freeze <DATE>`
//! cutoff (an absolute exclude-newer), so the underlying resolver replays the registry's publish
//! history as of that instant — append-mostly in practice; an unpublish/yank of a fixture dep is
//! one live mutation that could shift it, and the npm family's mutable `latest` dist-tag is the
//! other, which frozen suites decouple via [`Fixture::tag_independent`]. Tests assert invariants
//! (convergence, no-silent-change, cross-command agreement), never hard-coded versions.
//!
//! Cargo has no publish-date cutoff, only a publish age, so `--freeze` bounds only what cooldown
//! adopts: a precise pin still lets cargo float a dependency to whatever crates.io published since.
//! A cargo fixture therefore carries a [`CargoAsOf`], which bounds every cargo process it starts
//! and every cargo process cooldown starts for it to the releases published by a fixed instant.
//! A command that must see the live registry says so through [`Fixture::run_unbounded`].
//!
//! Everything here is ecosystem-agnostic. [`Fixture`] only knows how to write files, run an
//! arbitrary tool (so each ecosystem can seed its own lock — `uv lock`, `cargo generate-lockfile`,
//! `go mod tidy`, `pnpm install --lockfile-only`, …), drive `cooldown`, and parse the returned
//! [`Envelope`]. The lock-diff helper [`changed_packages`] is parameterized by a [`PinParser`] so
//! each lock format plugs in its own pin extraction; [`toml_lock_pins`] covers the TOML
//! `[[package]]` shape shared by `uv.lock` and `Cargo.lock`. Adding a new ecosystem is "write a
//! fixture generator + a pin parser, then reuse the same invariant assertions on the returned
//! [`Envelope`]", not a rewrite.

#![allow(
    dead_code,
    reason = "the harness is shared across per-ecosystem integration test files; not every helper is used by every file, and not every ecosystem is covered yet"
)]

use indoc::formatdoc;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use color_eyre::eyre;
use cooldown_adapter_util::{program_on_path, resolve_program};
use pnpm_pool::PnpmPool;

mod pnpm_pool;

const TOOL_ATTEMPTS: usize = 3;

/// The note an assertion on registry state that neither a horizon nor `--freeze` can pin carries
/// in its failure message: a yank or an unpublish rewrites the history a fixture replays.
pub const REGISTRY_HISTORY: &str = "registry history changed (yank/unpublish?)";

/// The crates.io horizons of a cargo fixture: the instants whose published releases cargo may see.
///
/// Both are distinct from the `--freeze` policy a test hands cooldown, which decides what cooldown
/// may adopt, while a horizon decides what cargo can resolve at all.
/// The run horizon must not precede any release cooldown pins, since cargo refuses a precise pin
/// to a version newer than its horizon.
#[derive(Debug, Clone, Copy)]
pub struct CargoAsOf {
    /// The horizon of the cargo commands the fixture runs itself, which seed its starting lock.
    pub seed: &'static str,
    /// The horizon of the cargo commands cooldown runs against the fixture.
    pub run: &'static str,
}

/// The cargo publish age that bounds a cargo process to the crates.io releases published by
/// `as_of`.
///
/// Cargo's `min-publish-age` takes an age, not an instant, so the age is recomputed for every
/// process and rounded up to whole minutes, which keeps the horizon at or before `as_of` when the
/// process starts.
/// Every cargo process cooldown starts inherits the age, so its horizon trails `as_of` by the time
/// the run has taken.
/// Cargo exempts the versions a lock already carries.
fn cargo_as_of_age(as_of: &str) -> String {
    let instant: jiff::Timestamp = as_of
        .parse()
        .unwrap_or_else(|err| panic!("cargo as-of `{as_of}` is not an RFC 3339 instant: {err}"));
    let age = jiff::Timestamp::now().duration_since(instant).as_secs();
    assert!(age >= 0, "cargo as-of `{as_of}` lies in the future");
    let minutes = (age + 59) / 60;
    format!("{minutes} minutes")
}

/// The environment that bounds a cargo process the fixture runs itself to `as_of`.
///
/// The resolver switch is pinned to `deny` so an ambient `allow` cannot lift the horizon.
fn cargo_as_of_env(as_of: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "CARGO_REGISTRY_GLOBAL_MIN_PUBLISH_AGE",
            cargo_as_of_age(as_of),
        ),
        ("CARGO_RESOLVER_INCOMPATIBLE_PUBLISH_AGE", "deny".to_owned()),
    ]
}

/// Which registry horizon a command a fixture runs itself resolves against.
#[derive(Debug, Clone, Copy)]
enum Horizon {
    /// The fixture's seed horizon, when it has one.
    Seed,
    /// The live registry.
    Unbounded,
}

/// A throwaway project tree under a temp dir, plus the means to run `cooldown` against it.
///
/// Every fixture also owns a private pnpm cache and store, which every process it starts resolves
/// through, so concurrent tests never share pnpm's mutable metadata cache, and a private Poetry
/// cache, so the virtualenv Poetry creates for each throwaway project never lands in the user's.
/// It also owns a private Bundler home and gem install path, so the registry index Bundler caches
/// and anything Bundler installs or checks out never land in the user's home or the Ruby's own gem
/// dir, and a private Mix home, Mix archive dir and Hex home, so the Hex archive and the registry
/// and package caches Hex keeps never land in the user's home or the Elixir install.
/// It also owns a private Maven user home, so any `settings.xml` Maven reads is never the user's.
/// Maven downloads plugins and dependencies into a local repository every fixture shares (see
/// [`Fixture::maven_repository`]), and Gradle resolves through a user home every fixture shares
/// (see [`Fixture::gradle_user_home`]); neither is ever the user's.
/// It also owns a private pixi home and cache, so the repodata, packages and PyPI metadata pixi
/// caches and any global environment or config it keeps never land in the user's home.
/// It also owns a cache home, which a Yarn Classic suite hands Yarn Classic and cooldown (see
/// [`Fixture::yarn_cache_home`]).
/// A fixture built with [`Fixture::pnpm`] also starts its cache seeded from a [`PnpmPool`] of the
/// metadata earlier fixtures fetched.
pub struct Fixture {
    dir: tempfile::TempDir,
    /// The fixture's private pnpm cache and store, its private Poetry cache, its private Bundler
    /// home and gem install path, its private Mix and Hex homes, its private Maven user home and
    /// Gradle project state, its private pixi home and cache, and the cache home of a Yarn Classic
    /// suite.
    ///
    /// It is a sibling of the project tree rather than inside it, so cooldown's project discovery
    /// never walks into the cache or the store.
    /// It lives in the system temp dir beside the machine-wide pool, so the two can share hard
    /// links.
    tool_home: tempfile::TempDir,
    /// The pool that seeds the private pnpm cache and collects its new entries, for a fixture
    /// that drives pnpm.
    pnpm_pool: Option<PnpmPool>,
    tag_independent: bool,
    cargo_as_of: Option<CargoAsOf>,
    /// The cache home cooldown itself runs with, for a fixture that shares
    /// [`jvm_cache_home`](Self::jvm_cache_home).
    cooldown_cache_home: Option<PathBuf>,
}

impl Fixture {
    /// Creates an empty cargo fixture whose cargo processes resolve against `as_of`, rather than
    /// the live crates.io index.
    ///
    /// A cargo fixture has to be built here: [`run_tool`](Self::run_tool) refuses to run `cargo`
    /// in a fixture without a horizon.
    pub fn cargo(as_of: CargoAsOf) -> Self {
        let mut fixture = Self::new();
        fixture.cargo_as_of = Some(as_of);
        fixture
    }

    /// Create an empty fixture rooted at a fresh temp dir.
    pub fn new() -> Self {
        Self::stamp_git(Self::new_non_git())
    }

    /// Creates an empty fixture like [`new`](Self::new) for a test that drives Gradle or Maven.
    ///
    /// cooldown runs with [`jvm_cache_home`](Self::jvm_cache_home) as its cache home, so its
    /// registry responses outlive the run as Gradle's and Maven's caches do, and a later run reuses
    /// every response that is still fresh instead of asking Maven Central again.
    pub fn jvm() -> Self {
        let mut fixture = Self::new();
        fixture.cooldown_cache_home = Some(Self::jvm_cache_home());
        fixture
    }

    /// The cache home (`XDG_CACHE_HOME`) of cooldown in every [`jvm`](Self::jvm) fixture.
    ///
    /// Only cooldown's own launches use it: the variable would also move the caches of the tools
    /// other suites drive.
    pub fn jvm_cache_home() -> PathBuf {
        Path::new(env!("CARGO_TARGET_TMPDIR")).join("cooldown-it-jvm-cache")
    }

    /// Creates an empty fixture like [`new`](Self::new) for a test that drives pnpm.
    ///
    /// Its private pnpm cache starts with every entry of the machine-wide [`PnpmPool`], and each
    /// command it runs adds the entries it fetched, so later fixtures need not fetch them again.
    /// A pnpm test built with [`new`](Self::new) is just as isolated but fetches all of its
    /// metadata, which for the larger graphs takes minutes.
    pub fn pnpm() -> Self {
        Self::stamp_git(Self::create(Some(PnpmPool::shared())))
    }

    /// Creates a fixture like [`pnpm`](Self::pnpm) that uses the pool at `pool` instead of the
    /// machine-wide one, for a test that observes the pool itself.
    pub fn pnpm_with_pool(pool: &Path) -> Self {
        Self::stamp_git(Self::create(Some(PnpmPool::at(pool))))
    }

    fn stamp_git(fixture: Self) -> Self {
        // Anchor discovery when an ambient ancestor belongs to another Git repository.
        std::fs::create_dir(fixture.dir.path().join(".git")).expect("create fixture Git anchor");
        // The valid Git metadata gives mutation fixtures an external recovery trust domain.
        std::fs::write(
            fixture.dir.path().join(".git/HEAD"),
            "ref: refs/heads/main\n",
        )
        .expect("write fixture Git HEAD");
        fixture
    }

    /// Create an empty fixture WITHOUT the Git anchor: a plain non-Git project directory, so
    /// cooldown's coordination namespace falls back to the repo-root `.cooldown/locks` directory
    /// instead of a Git common directory. This relies on the ambient temp dir having no Git
    /// ancestor of its own (true for standard system temp dirs) — with one, discovery would anchor
    /// there, which is exactly what [`Fixture::new`]'s stamp defends against. Tests that model a
    /// Git checkout (or run `git init` themselves) keep using [`Fixture::new`].
    pub fn new_non_git() -> Self {
        Self::create(None)
    }

    fn create(pnpm_pool: Option<PnpmPool>) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("cooldown-it-")
            .tempdir()
            .expect("create temp dir");
        let tool_home = tempfile::Builder::new()
            .prefix("cooldown-it-tools-")
            .tempdir()
            .expect("create tool temp dir");
        let fixture = Self {
            dir,
            tool_home,
            pnpm_pool,
            tag_independent: false,
            cargo_as_of: None,
            cooldown_cache_home: None,
        };
        if let Some(pool) = &fixture.pnpm_pool {
            pool.seed(&fixture.pnpm_cache_dir());
        }
        fixture
    }

    /// Decouple every `cooldown` run from the registry's mutable `latest` dist-tag by passing
    /// `--no-respect-dist-tags`. The frozen npm-family suites opt in: their publish-history replay
    /// is stable, but the tag is live state a maintainer can move at any time, and only the
    /// dedicated dist-tag probe should couple to it.
    pub fn tag_independent(mut self) -> Self {
        self.tag_independent = true;
        self
    }

    /// The project root.
    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    /// The pnpm cache directory every process of this fixture uses.
    pub fn pnpm_cache_dir(&self) -> PathBuf {
        self.tool_home.path().join("cache")
    }

    /// The pnpm store directory every process of this fixture uses.
    pub fn pnpm_store_dir(&self) -> PathBuf {
        self.tool_home.path().join("store")
    }

    /// The Maven user home every process of this fixture uses, which holds its `.m2` directory.
    ///
    /// A Maven suite asks for it as it builds each fixture, so that it refuses a temp dir path or
    /// [shared repository](Self::maven_repository) path with whitespace, which `mvn` would split in
    /// `MAVEN_OPTS`, while other suites run on such a host.
    pub fn maven_user_home(&self) -> PathBuf {
        let home = self.tool_home.path().join("maven");
        for path in [&home, &Self::maven_repository()] {
            assert!(
                !path.to_string_lossy().contains(char::is_whitespace),
                "mvn would split {} in MAVEN_OPTS",
                path.display()
            );
        }
        home
    }

    /// The local repository every Maven process of every fixture downloads into and resolves
    /// from.
    ///
    /// Maven's plugins and their dependencies run to hundreds of files, which a private
    /// repository per fixture fetched from Maven Central again for every test, enough for Central
    /// to throttle a run; a shared one lets each test reuse what earlier tests downloaded.
    /// It lives in Cargo's scratch dir for integration tests, so it outlives a run without
    /// filling the system temp dir.
    pub fn maven_repository() -> PathBuf {
        Path::new(env!("CARGO_TARGET_TMPDIR")).join("cooldown-it-maven-repository")
    }

    /// The Gradle user home (`GRADLE_USER_HOME`) every Gradle process of every fixture uses.
    ///
    /// Gradle keeps its dependency cache there, so each test reuses the modules earlier tests
    /// downloaded, as with the [shared Maven repository](Self::maven_repository), and Gradle locks
    /// the cache for the concurrent builds of parallel tests itself.
    /// State that belongs to one build, such as its project cache, goes in the fixture's own
    /// [`gradle_scratch`](Self::gradle_scratch) instead.
    pub fn gradle_user_home() -> PathBuf {
        Path::new(env!("CARGO_TARGET_TMPDIR")).join("cooldown-it-gradle-home")
    }

    /// A directory of this fixture's own for the Gradle state of its builds, such as a project
    /// cache or an init script, which no other fixture sees.
    pub fn gradle_scratch(&self) -> PathBuf {
        self.tool_home.path().join("gradle")
    }

    /// The Mix archive dir (`MIX_ARCHIVES`) every process of this fixture loads archives such as
    /// Hex from.
    pub fn mix_archives(&self) -> PathBuf {
        self.tool_home.path().join("mix-archives")
    }

    /// The gem install path (`BUNDLE_PATH`) every process of this fixture uses.
    pub fn bundle_path(&self) -> PathBuf {
        self.tool_home.path().join("gems")
    }

    /// The cache home a Yarn Classic suite points `XDG_CACHE_HOME` at, below which Yarn Classic
    /// keeps its default cache folder (otherwise `~/.cache/yarn` on Linux), the one a landing lets
    /// Yarn write.
    ///
    /// The variable stays out of [`tool_env`](Self::tool_env) because it moves every other cache
    /// that follows the XDG layout too, cooldown's own included.
    pub fn yarn_cache_home(&self) -> PathBuf {
        self.tool_home.path().join("xdg-cache")
    }

    /// The environment that points every pnpm, Poetry and Bundler a fixture process starts at the
    /// fixture's own caches.
    ///
    /// Concurrent pnpm processes sharing one metadata cache race on its entries, which surfaces as
    /// `ERR_PNPM_CACHE_MISSING_AFTER_304`, and a damaged entry fails every later test resolving
    /// that package.
    /// pnpm 11 reads its settings from `pnpm_config_*` variables and ignores `npm_config_*` ones.
    /// Poetry keeps a virtualenv per project in its cache, and every fixture is a new project.
    /// Bundler keeps its registry index cache and user config under `BUNDLE_USER_HOME` (otherwise
    /// `~/.bundle`), and installs gems and checks Git sources out into `BUNDLE_PATH` (otherwise the
    /// Ruby's own gem dir).
    /// Mix installs archives such as Hex into `MIX_ARCHIVES`, which mise points into the Elixir
    /// install it shares between projects, and keeps its own config under `MIX_HOME` (otherwise
    /// `~/.mix`); Hex keeps its registry and package caches and its config under `HEX_HOME`
    /// (otherwise `~/.hex`).
    /// Maven reads `settings.xml` from, and downloads into, `.m2` under the JVM's `user.home`,
    /// which `mvn` takes from `MAVEN_OPTS`.
    /// Moving `user.home` moves both, and Maven 4's `maven.user.home` defaults to the same place,
    /// while `maven.repo.local` then moves the repository alone to the
    /// [shared one](Self::maven_repository).
    /// The `aether.syncContext` properties make the Maven processes of parallel tests lock the
    /// shared repository's files against each other, which Maven 3 only does within one process
    /// by default.
    /// Resolver deletes a lock file when it opens it by default, so a second process could lock a
    /// new file of the same name rather than the one the first holds, and on Windows give up on a
    /// file still being deleted; `deleteLockFiles=false` keeps every lock file in place.
    /// `mvn` splits `MAVEN_OPTS` on whitespace, which [`maven_user_home`](Self::maven_user_home)
    /// refuses for a Maven suite.
    /// `mvn` also puts `MAVEN_ARGS` on every command line, where an inherited value could name
    /// another settings file or local repository, so it is emptied, and `MAVEN_SKIP_RC` keeps it
    /// from sourcing a `~/.mavenrc` that could set either.
    /// Gradle keeps its caches, and reads `gradle.properties` and init scripts, under
    /// `GRADLE_USER_HOME` (otherwise `~/.gradle`), here the [shared one](Self::gradle_user_home).
    /// Gradle leaves a daemon running for hours after each build, so every test would leave one
    /// behind; `GRADLE_OPTS` turns the daemon off, and replacing an inherited value also drops any
    /// `-Dgradle.user.home` that would move the home elsewhere.
    /// pixi keeps its global environments and config under `PIXI_HOME` (otherwise `~/.pixi`), and
    /// its repodata, package and uv caches under `PIXI_CACHE_DIR` (otherwise `~/.cache/rattler`),
    /// which it requires to be absolute.
    /// `PIXI_NO_CONFIG` keeps it from reading the system and user config files `PIXI_HOME` does
    /// not move, such as `~/.config/pixi/config.toml`, which could set a mirror or a cutoff.
    /// The variables are inert for every other tool, so each fixture sets them whatever it drives.
    fn tool_env(&self) -> [(&'static str, OsString); 16] {
        let home = self.tool_home.path();
        let mut maven_opts = OsString::from("-Duser.home=");
        maven_opts.push(home.join("maven"));
        maven_opts.push(" -Dmaven.repo.local=");
        maven_opts.push(Self::maven_repository());
        maven_opts.push(
            " -Daether.syncContext.named.factory=file-lock \
             -Daether.syncContext.named.nameMapper=file-gav \
             -Daether.named.file-lock.deleteLockFiles=false",
        );
        [
            ("pnpm_config_cache_dir", self.pnpm_cache_dir().into()),
            ("pnpm_config_store_dir", self.pnpm_store_dir().into()),
            ("POETRY_CACHE_DIR", home.join("poetry").into()),
            ("BUNDLE_USER_HOME", home.join("bundle").into()),
            ("BUNDLE_PATH", self.bundle_path().into()),
            ("MIX_HOME", home.join("mix").into()),
            ("MIX_ARCHIVES", self.mix_archives().into()),
            ("HEX_HOME", home.join("hex").into()),
            ("MAVEN_OPTS", maven_opts),
            ("MAVEN_ARGS", OsString::new()),
            ("MAVEN_SKIP_RC", "1".into()),
            ("GRADLE_USER_HOME", Self::gradle_user_home().into()),
            ("GRADLE_OPTS", "-Dorg.gradle.daemon=false".into()),
            ("PIXI_HOME", home.join("pixi").into()),
            ("PIXI_CACHE_DIR", home.join("pixi-cache").into()),
            ("PIXI_NO_CONFIG", "1".into()),
        ]
    }

    /// The cache home of cooldown's own launches, for a fixture that has one.
    fn cooldown_cache_env(&self) -> Option<(&'static str, &Path)> {
        self.cooldown_cache_home
            .as_deref()
            .map(|home| ("XDG_CACHE_HOME", home))
    }

    /// Publishes the private pnpm cache's new entries to the pool once a command has exited.
    fn harvest_pnpm_cache(&self) {
        if let Some(pool) = &self.pnpm_pool {
            pool.harvest(&self.pnpm_cache_dir());
        }
    }

    /// Write a file (creating parent dirs) relative to the project root.
    pub fn write(&self, rel: &str, contents: &str) -> &Self {
        let path = self.dir.path().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        std::fs::write(&path, contents).expect("write fixture file");
        self
    }

    /// Read a project-root-relative file to bytes (for byte-identical lock comparisons).
    pub fn read_bytes(&self, rel: &str) -> Vec<u8> {
        std::fs::read(self.dir.path().join(rel)).expect("read fixture file")
    }

    /// Run a raw command in the project root, returning its captured output. Used to drive the real
    /// package manager when seeding a starting lock (e.g. `uv lock --exclude-newer …`).
    ///
    /// In a cargo fixture the command resolves against the seed horizon of its [`CargoAsOf`].
    pub fn run_tool(&self, program: &str, args: &[&str], envs: &[(&str, &str)]) -> CapturedOutput {
        self.run_tool_result(program, args, envs, None, Horizon::Seed)
            .unwrap_or_else(|error| panic!("spawn {program}: {error}"))
    }

    /// Runs a raw command against the live registry, deliberately outside any fixture horizon.
    ///
    /// `reason` says why the command must see the live registry, such as a relock that verifies a
    /// lock against what the registry serves today; it is echoed to the test log.
    pub fn run_unbounded(
        &self,
        reason: &str,
        program: &str,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> CapturedOutput {
        eprintln!("running {program} {} unbounded: {reason}", args.join(" "));
        self.run_tool_result(program, args, envs, None, Horizon::Unbounded)
            .unwrap_or_else(|error| panic!("spawn {program}: {error}"))
    }

    fn run_tool_result(
        &self,
        program: &str,
        args: &[&str],
        envs: &[(&str, &str)],
        phase: Option<&str>,
        horizon: Horizon,
    ) -> eyre::Result<CapturedOutput> {
        let captured = self.run_tool_attempts(program, args, envs, phase, horizon);
        self.harvest_pnpm_cache();
        captured
    }

    fn run_tool_attempts(
        &self,
        program: &str,
        args: &[&str],
        envs: &[(&str, &str)],
        phase: Option<&str>,
        horizon: Horizon,
    ) -> eyre::Result<CapturedOutput> {
        let bound = match (horizon, self.cargo_as_of) {
            (Horizon::Seed, Some(as_of)) => cargo_as_of_env(as_of.seed),
            (Horizon::Seed, None) => {
                assert!(
                    program != "cargo",
                    "a cargo fixture must be built with `Fixture::cargo` so its seed resolves as of \
                     a fixed instant; use `run_unbounded` for a deliberate live command"
                );
                Vec::new()
            }
            (Horizon::Unbounded, _) => Vec::new(),
        };
        let executable = resolve_program(program);
        let mut attempt = 1;
        loop {
            let mut command = Command::new(&executable);
            command
                .current_dir(self.dir.path())
                .args(args)
                .envs(self.tool_env());
            for (key, value) in &bound {
                command.env(key, value);
            }
            for (key, value) in envs {
                command.env(key, value);
            }
            let output = match phase {
                Some(phase) => traced_output(&mut command, phase)?,
                None => command.output()?,
            };
            let captured = CapturedOutput::from(program, args, output);
            if captured.status.success()
                || !captured.is_transient_tool_failure()
                || attempt == TOOL_ATTEMPTS
            {
                return Ok(captured);
            }
            eprintln!(
                "retrying transient tool failure ({}/{TOOL_ATTEMPTS}): {}",
                attempt + 1,
                captured.label
            );
            std::thread::sleep(Duration::from_millis(
                500 * u64::try_from(attempt).unwrap_or(1),
            ));
            attempt += 1;
        }
    }

    /// Runs a raw command while identifying its phase and retaining its captured diagnostics.
    pub fn run_tool_traced(
        &self,
        phase: &str,
        program: &str,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> eyre::Result<CapturedOutput> {
        eprintln!(
            "starting integration phase `{phase}`: {program} {}",
            args.join(" ")
        );
        let started = Instant::now();
        let captured = self.run_tool_result(program, args, envs, Some(phase), Horizon::Seed)?;
        trace_captured_phase(phase, started, &captured);
        Ok(captured)
    }

    /// Run the built `cooldown` binary against the fixture with the given args, capturing output.
    /// `CARGO_BIN_EXE_cooldown` is injected by Cargo for integration tests.
    pub fn cooldown(&self, args: &[&str]) -> CapturedOutput {
        self.cooldown_in(None, args)
    }

    /// Runs `cooldown` pinned to the project-root-relative `dir` (the root itself when `None`) —
    /// what a `-C <dir>` or a `cd <dir>` invocation sees.
    /// The harness always pins `--dir` last so detection is deterministic regardless of ambient
    /// state, which is also why a caller cannot pass its own `-C`: this is the way to run from a
    /// subdirectory.
    pub fn cooldown_in(&self, dir: Option<&str>, args: &[&str]) -> CapturedOutput {
        self.cooldown_in_env(dir, args, &[])
    }

    /// [`cooldown_in`](Self::cooldown_in) with `envs` added to the binary's environment, for a
    /// setting the caller's own environment may or may not carry.
    ///
    /// In a cargo fixture the cargo processes cooldown starts resolve against the run horizon of
    /// its [`CargoAsOf`].
    pub fn cooldown_in_env(
        &self,
        dir: Option<&str>,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> CapturedOutput {
        let exe = env!("CARGO_BIN_EXE_cooldown");
        let pinned = dir.map_or_else(
            || self.dir.path().to_path_buf(),
            |dir| self.dir.path().join(dir),
        );
        let output = Command::new(exe)
            .env("COOLDOWN_NO_TRACE", "true")
            // A release list that a test caches is one asked for without a token.
            .env_remove("GITHUB_TOKEN")
            .current_dir(self.dir.path())
            .envs(self.tool_env())
            .envs(self.run_horizon())
            .envs(self.cooldown_cache_env())
            .envs(envs.iter().copied())
            .args(args)
            .args(self.tag_independent.then_some("--no-respect-dist-tags"))
            .arg("--dir")
            .arg(pinned)
            .output()
            .expect("spawn cooldown binary");
        self.harvest_pnpm_cache();
        CapturedOutput::from("cooldown", args, output)
    }

    /// Runs cooldown while identifying its phase and retaining its captured diagnostics.
    pub fn cooldown_traced(&self, phase: &str, args: &[&str]) -> eyre::Result<CapturedOutput> {
        eprintln!(
            "starting integration phase `{phase}`: cooldown {}",
            args.join(" ")
        );
        let started = Instant::now();
        let exe = env!("CARGO_BIN_EXE_cooldown");
        let mut command = Command::new(exe);
        command.env("COOLDOWN_NO_TRACE", "true");
        command
            .current_dir(self.dir.path())
            .envs(self.tool_env())
            .envs(self.run_horizon())
            .envs(self.cooldown_cache_env())
            .args(args)
            .args(self.tag_independent.then_some("--no-respect-dist-tags"))
            .arg("--dir")
            .arg(self.dir.path());
        let output = traced_output(&mut command, phase);
        self.harvest_pnpm_cache();
        let captured = CapturedOutput::from("cooldown", args, output?);
        trace_captured_phase(phase, started, &captured);
        Ok(captured)
    }

    /// Run a `cooldown` subcommand with `--json` and parse the envelope. Panics with the captured
    /// stderr if the binary did not emit valid JSON, so a resolver/setup failure is legible.
    pub fn cooldown_json(&self, args: &[&str]) -> Envelope {
        self.cooldown_json_in(None, args)
    }

    /// [`cooldown_json`](Self::cooldown_json) pinned to the project-root-relative `dir`; see
    /// [`cooldown_in`](Self::cooldown_in).
    pub fn cooldown_json_in(&self, dir: Option<&str>, args: &[&str]) -> Envelope {
        self.cooldown_json_in_env(dir, args, &[])
    }

    /// [`cooldown_json`](Self::cooldown_json) with `envs` added to the binary's environment; see
    /// [`cooldown_in_env`](Self::cooldown_in_env).
    pub fn cooldown_json_env(&self, args: &[&str], envs: &[(&str, &str)]) -> Envelope {
        self.cooldown_json_in_env(None, args, envs)
    }

    fn cooldown_json_in_env(
        &self,
        dir: Option<&str>,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> Envelope {
        let mut full: Vec<&str> = args.to_vec();
        full.push("--json");
        let captured = self.cooldown_in_env(dir, &full, envs);
        let value: serde_json::Value =
            serde_json::from_slice(&captured.stdout).unwrap_or_else(|err| {
                panic!(
                    "{}",
                    captured.failure(&format!(
                        "cooldown {args:?} (in {dir:?}) did not emit JSON: {err}"
                    ))
                )
            });
        Envelope { value }
    }

    /// Runs a JSON command while identifying its phase and retaining its captured diagnostics.
    pub fn cooldown_json_traced(&self, phase: &str, args: &[&str]) -> eyre::Result<Envelope> {
        let mut full: Vec<&str> = args.to_vec();
        full.push("--json");
        let captured = self.cooldown_traced(phase, &full)?;
        let value: serde_json::Value =
            serde_json::from_slice(&captured.stdout).map_err(|error| {
                eyre::eyre!(
                    captured.failure(&format!("cooldown {args:?} did not emit JSON: {error}"))
                )
            })?;
        Ok(Envelope { value })
    }

    /// The environment that bounds the cargo processes cooldown starts to the run horizon.
    ///
    /// The horizon travels through cooldown's own age override rather than cargo's environment,
    /// because cooldown reads cargo's configured age as policy and lifts it from its own commands.
    /// The resolver switch is pinned to `deny`, as for the fixture's own commands, so an ambient
    /// `allow` cannot lift the horizon.
    fn run_horizon(&self) -> Vec<(&'static str, String)> {
        self.cargo_as_of
            .map(|as_of| {
                vec![
                    ("COOLDOWN_CARGO_MIN_PUBLISH_AGE", cargo_as_of_age(as_of.run)),
                    ("CARGO_RESOLVER_INCOMPATIBLE_PUBLISH_AGE", "deny".to_owned()),
                ]
            })
            .unwrap_or_default()
    }
}

fn traced_output(command: &mut Command, phase: &str) -> eyre::Result<std::process::Output> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| eyre::eyre!("traced command did not expose stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| eyre::eyre!("traced command did not expose stderr"))?;
    let (status, stdout, stderr) = std::thread::scope(|scope| -> eyre::Result<_> {
        let stdout = scope.spawn(|| capture_traced_stream(stdout, phase, "stdout"));
        let stderr = scope.spawn(|| capture_traced_stream(stderr, phase, "stderr"));
        let status = child.wait()?;
        let stdout = stdout
            .join()
            .map_err(|_| eyre::eyre!("traced stdout reader panicked"))??;
        let stderr = stderr
            .join()
            .map_err(|_| eyre::eyre!("traced stderr reader panicked"))??;
        Ok((status, stdout, stderr))
    })?;
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

fn capture_traced_stream(
    mut stream: impl std::io::Read,
    phase: &str,
    name: &str,
) -> std::io::Result<Vec<u8>> {
    let mut captured = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            return Ok(captured);
        }
        let chunk = buffer
            .get(..read)
            .ok_or_else(|| std::io::Error::other("stream read exceeded its buffer"))?;
        captured.extend_from_slice(chunk);
        eprintln!("[{phase} {name}] {}", String::from_utf8_lossy(chunk));
    }
}

fn trace_captured_phase(phase: &str, started: Instant, captured: &CapturedOutput) {
    eprintln!(
        "completed integration phase `{phase}` in {:?}: status={:?}",
        started.elapsed(),
        captured.status.code(),
    );
}

/// Captured stdout/stderr/status of a subprocess run.
pub struct CapturedOutput {
    pub label: String,
    pub status: std::process::ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CapturedOutput {
    fn from(program: &str, args: &[&str], output: std::process::Output) -> Self {
        Self {
            label: format!("{program} {}", args.join(" ")),
            status: output.status,
            stdout: output.stdout,
            stderr: output.stderr,
        }
    }

    pub fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_str(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    /// A failure message: the headline, then both captured streams under their own headers.
    fn failure(&self, headline: &str) -> String {
        formatdoc! {"
            {headline}
            --- stdout ---
            {}
            --- stderr ---
            {}",
            self.stdout_str(),
            self.stderr_str(),
        }
    }

    /// The failure message of a command that exited unsuccessfully.
    fn failed(&self) -> String {
        self.failure(&format!(
            "command failed ({}): status={:?}",
            self.label,
            self.status.code()
        ))
    }

    fn is_transient_tool_failure(&self) -> bool {
        if self.status.success() {
            return false;
        }
        let haystack = [self.stdout_str(), self.stderr_str()]
            .join("\n")
            .to_ascii_lowercase();
        [
            "connection reset",
            "ssl connect error",
            "timed out",
            "timeout",
            "temporary failure",
            "could not resolve host",
            "network is unreachable",
            "socket hang up",
            "econnreset",
            "etimedout",
            "too many requests",
            "http 429",
            "http 502",
            "http 503",
            "http 504",
            "failed to download",
            "download of config.json failed",
            // Erlang's `httpc`, which Mix and Hex download through, on a refused connection or an
            // unresolved host.
            "failed_connect",
        ]
        .iter()
        .any(|needle| haystack.contains(needle))
    }

    /// Assert the command exited successfully, surfacing stderr on failure.
    pub fn expect_success(self) -> Self {
        assert!(self.status.success(), "{}", self.failed());
        self
    }

    /// Returns successful output or an error containing both captured streams.
    pub fn require_success(self) -> eyre::Result<Self> {
        if self.status.success() {
            return Ok(self);
        }
        Err(eyre::eyre!(self.failed()))
    }
}

/// The `from -> to` versions of one reported change row, extracted by
/// [`Envelope::change_for`]/[`Envelope::changes_for`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeVersions {
    /// The version the row moves from.
    pub from: String,
    /// The version the row moves to.
    pub to: String,
}

impl ChangeVersions {
    pub fn new(from: &str, to: &str) -> Self {
        ChangeVersions {
            from: from.to_owned(),
            to: to.to_owned(),
        }
    }
}

/// One warning of a report, extracted by [`Envelope::warnings_of_kind`].
#[derive(Debug)]
pub struct WarningRow {
    /// The package the warning is attached to, if any.
    pub package: Option<String>,
    /// The human-readable message.
    pub message: String,
}

/// One lock-edge row of an `upgrade`/`fix` report (an item carrying an `edge` block), extracted by
/// [`Envelope::edge_rows`].
#[derive(Debug)]
pub struct EdgeRow {
    /// The dependency whose binding moved (the row's package column).
    pub dependency: String,
    /// The dependent package whose edge it is.
    pub dependent: String,
    /// The label of the dependent package's source, when it has one.
    pub dependent_source: Option<String>,
    /// The policy outcome: `restored`, `canonicalized`, `rebound`, `held`, or `unaddressable`.
    pub action: String,
    /// Whether this binding outcome is present in the committed lock.
    pub applied: bool,
    /// The binding version before the move (for `held`, the binding that stays in place).
    pub from: String,
    /// The binding version after the move (for `held`, the withheld correction target).
    pub to: String,
}

#[derive(serde::Deserialize)]
struct RawEdgeRow {
    name: String,
    applied: bool,
    from: String,
    to: String,
    edge: RawEdgeInfo,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEdgeInfo {
    dependent: String,
    dependent_source: Option<String>,
    action: String,
}

/// A parsed `cooldown --json` envelope with typed accessors for the fields the invariants check.
#[derive(Debug)]
pub struct Envelope {
    value: serde_json::Value,
}

impl Envelope {
    /// The envelope's `items`, empty when it has none.
    pub fn items(&self) -> &[serde_json::Value] {
        self.value
            .get("items")
            .and_then(serde_json::Value::as_array)
            .map_or(&[], Vec::as_slice)
    }

    fn summary_u64(&self, key: &str) -> u64 {
        self.value
            .get("summary")
            .and_then(|summary| summary.get(key))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_else(|| panic!("missing summary.{key} in {}", self.value))
    }

    pub fn ok(&self) -> bool {
        self.value
            .get("ok")
            .and_then(serde_json::Value::as_bool)
            .expect("envelope.ok")
    }

    /// `meta.lockStatus` (flattened at the top level): `current`/`stale`/`unknown` after a real
    /// mutation, `None` under `--dry-run`.
    pub fn lock_status(&self) -> Option<&str> {
        self.value
            .get("lockStatus")
            .and_then(serde_json::Value::as_str)
    }

    /// Whether the `--build` step succeeded, or `None` when it did not run.
    pub fn build_ok(&self) -> Option<bool> {
        self.value
            .get("build")
            .and_then(|build| build.get("ok"))
            .and_then(serde_json::Value::as_bool)
    }

    pub fn summary_applied(&self) -> u64 {
        self.summary_u64("applied")
    }

    /// `summary.added`: the releases an `upgrade`/`fix` run added to a lock that no move reports.
    pub fn summary_added(&self) -> u64 {
        self.summary_u64("added")
    }

    /// `summary.removed`: the releases an `upgrade`/`fix` run removed from a lock that no move
    /// reports.
    pub fn summary_removed(&self) -> u64 {
        self.summary_u64("removed")
    }

    pub fn summary_skipped(&self) -> u64 {
        self.summary_u64("skipped")
    }

    pub fn summary_errors(&self) -> u64 {
        // `outdated`/`check` and `upgrade`/`fix` both carry an `errors` count in summary.
        self.summary_u64("errors")
    }

    pub fn summary_violations(&self) -> u64 {
        self.summary_u64("violations")
    }

    pub fn summary_edges_corrected(&self) -> u64 {
        self.summary_u64("edgesCorrected")
    }

    pub fn summary_edges_rebound(&self) -> u64 {
        self.summary_u64("edgesRebound")
    }

    pub fn summary_edges_held(&self) -> u64 {
        self.summary_u64("edgesHeld")
    }

    pub fn summary_edges_unaddressable(&self) -> u64 {
        self.summary_u64("edgesUnaddressable")
    }

    /// `meta.applied` (flattened at the top level): whether any reported mutation is committed.
    pub fn meta_applied(&self) -> bool {
        self.value
            .get("applied")
            .and_then(serde_json::Value::as_bool)
            .expect("envelope.applied")
    }

    /// The number of *direct* dependencies `check` flagged as a cooldown violation (`direct == true`
    /// and `status == "violation"`). A direct violation is always reducible by `fix`, so it must be
    /// zero after a `fix` converges; graph-held transitive violations may remain (the resolver pins
    /// them and `fix` cannot roll them back). Used by the cargo `fix` invariant.
    pub fn summary_direct_violations(&self) -> u64 {
        let count = self
            .items()
            .iter()
            .filter(|item| {
                item.get("direct").and_then(serde_json::Value::as_bool) == Some(true)
                    && item.get("status").and_then(serde_json::Value::as_str) == Some("violation")
            })
            .count();
        u64::try_from(count).unwrap_or(u64::MAX)
    }

    /// Names of every reported item, whatever its status — what a run's scope covered.
    pub fn item_names(&self) -> BTreeSet<String> {
        self.filter_names(|_| true)
    }

    /// `summary.checked`: how many locked dependencies `check` actually evaluated (its items list
    /// only the flagged ones).
    pub fn summary_checked(&self) -> u64 {
        self.summary_u64("checked")
    }

    /// `summary.direct`: how many of the checked dependencies some workspace member declares.
    pub fn summary_direct(&self) -> u64 {
        self.summary_u64("direct")
    }

    /// The `members[].name` of the first item with this `name` at this `current` version — the
    /// "Used by" attribution of one row.
    pub fn item_member_names(&self, name: &str, current: &str) -> Vec<String> {
        self.items()
            .iter()
            .find(|item| {
                item.get("name").and_then(serde_json::Value::as_str) == Some(name)
                    && item.get("current").and_then(serde_json::Value::as_str) == Some(current)
            })
            .and_then(|item| item.get("members"))
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|member| member.get("name").and_then(serde_json::Value::as_str))
            .map(str::to_owned)
            .collect()
    }

    /// The first item as raw JSON, for envelopes whose items are not keyed by a package `name`
    /// (`config`'s per-project rows).
    pub fn first_item(&self) -> Option<serde_json::Value> {
        self.items().first().cloned()
    }

    /// Names of items the mutation actually moved (`applied == true`), leaving out the releases a
    /// lock gained or lost ([`lock_releases`](Self::lock_releases)).
    pub fn applied_names(&self) -> BTreeSet<String> {
        self.filter_names(|item| {
            let ends = |key: &str| item.get(key).is_some_and(serde_json::Value::is_string);
            ends("from")
                && ends("to")
                && item
                    .get("applied")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
        })
    }

    /// The releases an `upgrade`/`fix` report says the lock of `project` gained, as
    /// `+name version`, or lost, as `-name version`, in report order.
    pub fn lock_releases(&self, project: &str) -> Vec<String> {
        self.items()
            .iter()
            .filter(|item| item.get("project").and_then(serde_json::Value::as_str) == Some(project))
            .filter_map(|item| {
                let name = item.get("name")?.as_str()?;
                match (item.get("from")?.as_str(), item.get("to")?.as_str()) {
                    (None, Some(version)) => Some(format!("+{name} {version}")),
                    (Some(version), None) => Some(format!("-{name} {version}")),
                    _ => None,
                }
            })
            .collect()
    }

    /// Names of applied changes reported as version downgrades.
    pub fn downgraded_names(&self) -> BTreeSet<String> {
        self.filter_names(|item| {
            item.get("applied")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
                && item
                    .get("downgrade")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
        })
    }

    /// Names of items `upgrade`/`fix` held back because the whole-graph re-resolve rejected the
    /// move or capped it below its target (skipped with reason `resolver_conflict` or
    /// `graph_ceiling_held`).
    /// This is the "held" set the agreement invariants compare against `outdated`'s `blocked` set.
    pub fn held_conflict_names(&self) -> BTreeSet<String> {
        self.filter_names(|item| {
            let not_applied = !item
                .get("applied")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let reason = item
                .get("skipped")
                .and_then(|skipped| skipped.get("reason"))
                .and_then(serde_json::Value::as_str);
            not_applied && matches!(reason, Some("resolver_conflict" | "graph_ceiling_held"))
        })
    }

    pub fn skipped_reasons_for(&self, name: &str) -> BTreeSet<String> {
        self.items()
            .iter()
            .filter(|item| item.get("name").and_then(serde_json::Value::as_str) == Some(name))
            .filter_map(|item| {
                item.get("skipped")
                    .and_then(|skipped| skipped.get("reason"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .collect()
    }

    /// The named item's skip detail line (serialized as `skipped.message`), when present.
    pub fn skip_detail_for(&self, name: &str) -> Option<String> {
        self.items().iter().find_map(|item| {
            if item.get("name").and_then(serde_json::Value::as_str) != Some(name) {
                return None;
            }
            item.get("skipped")
                .and_then(|skipped| skipped.get("message"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
    }

    pub fn skipped_reasons(&self) -> BTreeSet<String> {
        self.items()
            .iter()
            .filter_map(|item| {
                item.get("skipped")
                    .and_then(|skipped| skipped.get("reason"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .collect()
    }

    /// Names of `outdated` items with the given status string (e.g. `"blocked"`, `"adoptable"`).
    pub fn outdated_with_status(&self, status: &str) -> BTreeSet<String> {
        self.filter_names(|item| {
            item.get("status").and_then(serde_json::Value::as_str) == Some(status)
        })
    }

    /// The named top-level string field of the first item with this `name` (e.g. `"blockedBy"`,
    /// `"adoptableTarget"`, `"current"`), when present.
    /// The projects that reported a row for `name`, in report order — one entry per row, so a
    /// package listed twice because two projects were detected where one was expected shows up.
    /// `project` is run-relative and `/`-separated on every platform.
    pub fn item_projects_for(&self, name: &str) -> Vec<String> {
        self.items()
            .iter()
            .filter(|item| item.get("name").and_then(serde_json::Value::as_str) == Some(name))
            .filter_map(|item| {
                item.get("project")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .collect()
    }

    pub fn item_field_str(&self, name: &str, field: &str) -> Option<String> {
        self.items().iter().find_map(|item| {
            if item.get("name").and_then(serde_json::Value::as_str) != Some(name) {
                return None;
            }
            item.get(field)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
    }

    /// The `security` block of the first item with this `name`, when present — the
    /// advisory-feed annotation (`fixes`, `severity`, `source`, `applied`).
    pub fn security_for(&self, name: &str) -> Option<serde_json::Value> {
        self.items().iter().find_map(|item| {
            if item.get("name").and_then(serde_json::Value::as_str) != Some(name) {
                return None;
            }
            item.get("security").cloned()
        })
    }

    /// The `window.shortenedBy` advisory id of the first item with this `name`, when present —
    /// set only when the advisory security window replaced the ordinary one.
    pub fn shortened_by_for(&self, name: &str) -> Option<String> {
        self.items().iter().find_map(|item| {
            if item.get("name").and_then(serde_json::Value::as_str) != Some(name) {
                return None;
            }
            item.get("window")?
                .get("shortenedBy")?
                .as_str()
                .map(str::to_owned)
        })
    }

    /// `summary.securityRelevant` of a `check` envelope.
    pub fn summary_security_relevant(&self) -> u64 {
        self.summary_u64("securityRelevant")
    }

    /// The `latest.version` of the named `outdated` item, when present.
    pub fn latest_version_for(&self, name: &str) -> Option<String> {
        self.items().iter().find_map(|item| {
            if item.get("name").and_then(serde_json::Value::as_str) != Some(name) {
                return None;
            }
            item.get("latest")?
                .get("version")?
                .as_str()
                .map(str::to_owned)
        })
    }

    /// The skip's `offending` package for the named item, when present.
    pub fn skipped_offending_for(&self, name: &str) -> Option<String> {
        self.items().iter().find_map(|item| {
            if item.get("name").and_then(serde_json::Value::as_str) != Some(name) {
                return None;
            }
            item.get("skipped")?
                .get("offending")?
                .as_str()
                .map(str::to_owned)
        })
    }

    /// The `from -> to` change reported for a named item, if present.
    pub fn change_for(&self, name: &str) -> Option<ChangeVersions> {
        self.items().iter().find_map(|item| {
            if item.get("name").and_then(serde_json::Value::as_str) != Some(name) {
                return None;
            }
            Some(ChangeVersions {
                from: item.get("from")?.as_str()?.to_owned(),
                to: item.get("to")?.as_str()?.to_owned(),
            })
        })
    }

    /// The `from -> to` change applied for a named item, skipping its unapplied rows (a held major,
    /// for instance), if one was applied.
    pub fn applied_change_for(&self, name: &str) -> Option<ChangeVersions> {
        self.items().iter().find_map(|item| {
            if item.get("name").and_then(serde_json::Value::as_str) != Some(name)
                || item.get("applied").and_then(serde_json::Value::as_bool) != Some(true)
            {
                return None;
            }
            Some(ChangeVersions {
                from: item.get("from")?.as_str()?.to_owned(),
                to: item.get("to")?.as_str()?.to_owned(),
            })
        })
    }

    /// Every `from -> to` row reported for a package, preserving report order.
    pub fn changes_for(&self, name: &str) -> Vec<ChangeVersions> {
        self.items()
            .iter()
            .filter(|item| item.get("name").and_then(serde_json::Value::as_str) == Some(name))
            .filter_map(|item| {
                Some(ChangeVersions {
                    from: item.get("from")?.as_str()?.to_owned(),
                    to: item.get("to")?.as_str()?.to_owned(),
                })
            })
            .collect()
    }

    /// Every `from -> to` row reported for a package that is `direct`, a member's own
    /// declaration, preserving report order.
    pub fn direct_changes_for(&self, name: &str) -> Vec<ChangeVersions> {
        self.items()
            .iter()
            .filter(|item| {
                item.get("name").and_then(serde_json::Value::as_str) == Some(name)
                    && item.get("direct").and_then(serde_json::Value::as_bool) == Some(true)
            })
            .filter_map(|item| {
                Some(ChangeVersions {
                    from: item.get("from")?.as_str()?.to_owned(),
                    to: item.get("to")?.as_str()?.to_owned(),
                })
            })
            .collect()
    }

    /// The lock-edge rows of an `upgrade`/`fix` report, in report order.
    /// Empty when no edge binding moved (or the tool has no edge policy).
    pub fn edge_rows(&self) -> Vec<EdgeRow> {
        self.items()
            .iter()
            .filter(|item| item.get("edge").is_some())
            .map(|item| {
                let raw: RawEdgeRow = serde_json::from_value(item.clone())
                    .expect("edge-bearing upgrade row matches the JSON schema");
                EdgeRow {
                    dependency: raw.name,
                    dependent: raw.edge.dependent,
                    dependent_source: raw.edge.dependent_source,
                    action: raw.edge.action,
                    applied: raw.applied,
                    from: raw.from,
                    to: raw.to,
                }
            })
            .collect()
    }

    pub fn warning_kinds(&self) -> BTreeSet<String> {
        self.diagnostic_values("warnings", "kind")
    }

    pub fn error_kinds(&self) -> BTreeSet<String> {
        self.diagnostic_values("errors", "kind")
    }

    pub fn error_messages(&self) -> BTreeSet<String> {
        self.diagnostic_values("errors", "message")
    }

    pub fn warning_messages(&self) -> BTreeSet<String> {
        self.diagnostic_values("warnings", "message")
    }

    /// Every warning of `kind`, in report order and with duplicates kept, so a test can count them.
    pub fn warnings_of_kind(&self, kind: &str) -> Vec<WarningRow> {
        self.value
            .get("warnings")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter(|warning| warning.get("kind").and_then(serde_json::Value::as_str) == Some(kind))
            .map(|warning| {
                let field = |key: &str| {
                    warning
                        .get(key)
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                };
                WarningRow {
                    package: field("package"),
                    message: field("message").unwrap_or_default(),
                }
            })
            .collect()
    }

    pub fn warning_paths(&self) -> BTreeSet<String> {
        self.diagnostic_values("warnings", "path")
    }

    pub fn error_paths(&self) -> BTreeSet<String> {
        self.diagnostic_values("errors", "path")
    }

    /// The projects the errors are attributed to. `project` is the run-relative, `/`-separated
    /// identity of the project (`.` for the scan root), so it is the portable way to assert *which*
    /// project a diagnostic is about — a message quotes a native absolute path instead.
    pub fn error_projects(&self) -> BTreeSet<String> {
        self.diagnostic_values("errors", "project")
    }

    /// The projects the warnings are attributed to; see [`error_projects`](Self::error_projects).
    pub fn warning_projects(&self) -> BTreeSet<String> {
        self.diagnostic_values("warnings", "project")
    }

    fn diagnostic_values(&self, section: &str, key: &str) -> BTreeSet<String> {
        self.value
            .get(section)
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|diagnostic| {
                diagnostic
                    .get(key)
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .collect()
    }

    fn filter_names(&self, pred: impl Fn(&serde_json::Value) -> bool) -> BTreeSet<String> {
        self.items()
            .iter()
            .filter(|item| pred(item))
            .filter_map(|item| {
                item.get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .collect()
    }
}

/// Whether a tool binary is resolvable on `PATH`. Local integration tests skip with a clear
/// message when their package manager is absent; CI treats the same condition as a setup failure.
pub fn tool_on_path(tool: &str) -> bool {
    program_on_path(tool).is_some()
}

/// Emit a skip notice and return early from a local test body when its real package manager is not
/// installed. CI provisions every required tool, so a missing binary there is an infrastructure
/// failure rather than a passing skipped test.
#[macro_export]
macro_rules! skip_if_missing {
    ($tool:expr, $return:expr) => {
        let tool = $tool;
        if !$crate::support::tool_on_path(tool) {
            assert!(
                std::env::var_os("CI").is_none(),
                "`{tool}` not found on PATH even though CI must provision every integration tool"
            );
            eprintln!(
                "skipping: `{}` not found on PATH (provision it via the repo `mise.toml`)",
                tool
            );
            return $return;
        }
    };
    ($tool:expr) => {
        $crate::skip_if_missing!($tool, ());
    };
}

/// Copies the tree at `from` to `to`, links as links.
pub fn copy_tree(from: &Path, to: &Path) -> eyre::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if file_type.is_symlink() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(std::fs::read_link(entry.path())?, &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Extracts the `name -> pinned version` map from a lock file's raw bytes. Each lock format has its
/// own shape, so each ecosystem supplies a parser (e.g. [`toml_lock_pins`] for `uv.lock` /
/// `Cargo.lock`). Used by [`changed_packages`] to diff two locks without depending on the format.
pub type PinParser = fn(&[u8]) -> BTreeMap<String, String>;

/// Every file of the project outside `.git`, by `/`-separated relative path, with its bytes.
pub fn project_files(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).expect("read project directory") {
            let path = entry.expect("read directory entry").path();
            if path.file_name().is_some_and(|name| name == ".git") {
                continue;
            }
            if path.is_dir() {
                walk(root, &path, files);
            } else {
                let relative = path.strip_prefix(root).expect("path below the root");
                let relative: Vec<String> = relative
                    .components()
                    .map(|component| component.as_os_str().to_string_lossy().into_owned())
                    .collect();
                files.insert(
                    relative.join("/"),
                    std::fs::read(&path).expect("read project file"),
                );
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(root, root, &mut files);
    files
}

/// The set of packages whose pinned version *moved* between two lock files — i.e. present in both
/// locks at a different version, parsed via the ecosystem's `pins` strategy.
///
/// Packages that leave or join the graph are deliberately excluded: a removal/addition is a
/// graph-shape consequence of a reported direct move (e.g. a dependency dropping one of its own
/// deps removes that transitive package from the lock), not a silent *version* change. The
/// invariant under test is that no surviving package's version moves without appearing in the
/// report.
pub fn changed_packages(before: &[u8], after: &[u8], pins: PinParser) -> BTreeSet<String> {
    let before_pins = pins(before);
    let after_pins = pins(after);
    let mut changed = BTreeSet::new();
    for (name, before_version) in &before_pins {
        if let Some(after_version) = after_pins.get(name)
            && before_version != after_version
        {
            changed.insert(name.clone());
        }
    }
    changed
}

/// A [`PinParser`] for TOML lock files that emit each package as a `[[package]]` block with a
/// `name = "…"` line followed (within the same block) by a `version = "…"` line. This is the shape
/// of both `uv.lock` and `Cargo.lock`, so both ecosystems share it. A line-based scan is enough to
/// detect every moved pin without a TOML dependency in the test.
pub fn toml_lock_pins(lock: &[u8]) -> BTreeMap<String, String> {
    let text = String::from_utf8_lossy(lock);
    let mut pins = BTreeMap::new();
    let mut current_name: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(value) = toml_field(trimmed, "name") {
            current_name = Some(value);
        } else if let Some(value) = toml_field(trimmed, "version")
            && let Some(name) = current_name.take()
        {
            pins.insert(name, value);
        }
    }
    pins
}

/// Every `(name, version)` node of a TOML lockfile, as a set.
/// Unlike [`toml_lock_pins`] this keeps a crate that is locked at two versions as two entries, so
/// a set difference between two locks names exactly the nodes that were added, removed, or moved.
pub fn toml_lock_entries(lock: &[u8]) -> BTreeSet<(String, String)> {
    let text = String::from_utf8_lossy(lock);
    let mut entries = BTreeSet::new();
    let mut current_name: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(value) = toml_field(trimmed, "name") {
            current_name = Some(value);
        } else if let Some(value) = toml_field(trimmed, "version")
            && let Some(name) = current_name.take()
        {
            entries.insert((name, value));
        }
    }
    entries
}

/// A [`PinParser`] for `go.mod`: the `module path → version` map of every `require` directive,
/// handling both the single-line form (`require path v1.2.3`) and the grouped `require ( … )` block.
/// A trailing `// indirect` (or any `//` comment) is stripped. This is the `go.mod` analogue of
/// [`toml_lock_pins`], so the Go convergence test can diff two `go.mod` files via [`changed_packages`]
/// without a TOML dependency.
pub fn go_mod_pins(go_mod: &[u8]) -> BTreeMap<String, String> {
    let text = String::from_utf8_lossy(go_mod);
    let mut pins = BTreeMap::new();
    let mut in_block = false;
    for raw in text.lines() {
        let line = match raw.find("//") {
            Some(index) => &raw[..index],
            None => raw,
        }
        .trim();
        if line.is_empty() {
            continue;
        }
        if in_block {
            if line == ")" {
                in_block = false;
            } else if let Some(require) = go_require_pair(line) {
                pins.insert(require.path, require.version);
            }
        } else if line == "require (" {
            in_block = true;
        } else if let Some(rest) = line.strip_prefix("require ")
            && let Some(require) = go_require_pair(rest.trim())
        {
            pins.insert(require.path, require.version);
        }
    }
    pins
}

/// A [`PinParser`] for `pnpm-lock.yaml`: the `name -> newest pinned version` map of every key in the
/// top-level `packages:` section. Each key is `name@version` (scoped names keep their leading `@`),
/// optionally followed by a `(peer@x)` peer-disambiguation suffix that is stripped. A name can appear
/// at several versions (duplicate graph copies); the newest is kept so a moved direct declaration is
/// not masked by a stale transitive copy — matching the adapter's own `locked_versions`. This is the
/// `pnpm-lock.yaml` analogue of [`toml_lock_pins`], so the pnpm convergence test can diff two locks
/// via [`changed_packages`] without a YAML dependency.
pub fn pnpm_lock_pins(lock: &[u8]) -> BTreeMap<String, String> {
    let text = String::from_utf8_lossy(lock);
    let mut pins: BTreeMap<String, String> = BTreeMap::new();
    let mut in_packages = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(stripped) = line.strip_prefix("  ") {
            if !in_packages || stripped.starts_with(' ') {
                continue; // outside the section, or a nested field of a package entry
            }
            let key = stripped
                .trim()
                .trim_end_matches(':')
                .trim_matches('\'')
                .trim_matches('"');
            // Drop the `(peer@x)` suffix pnpm appends to disambiguate peer resolutions.
            let key = key.split('(').next().unwrap_or(key);
            let Some(at) = key.rfind('@').filter(|&index| index > 0) else {
                continue;
            };
            let (name, version) = (key[..at].to_string(), key[at + 1..].to_string());
            match pins.entry(name) {
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    if pnpm_version_gt(&version, slot.get()) {
                        *slot.get_mut() = version;
                    }
                }
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(version);
                }
            }
        } else {
            in_packages = line.starts_with("packages:");
        }
    }
    pins
}

/// A coarse "is `a` a newer version than `b`" for keeping the newest duplicate copy in
/// [`pnpm_lock_pins`]. Compares dot-separated numeric components left to right; a non-numeric
/// component (a prerelease tag) compares as lower. Exact precision is not needed — the diff only asks
/// whether a name's newest copy *changed*, and both locks parse identically.
fn pnpm_version_gt(a: &str, b: &str) -> bool {
    let parts = |v: &str| -> Vec<i64> {
        v.split(['.', '-', '+'])
            .map(|component| component.parse::<i64>().unwrap_or(-1))
            .collect()
    };
    parts(a) > parts(b)
}

/// A [`PinParser`] for `deno.lock`: the `name -> newest pinned version` map unioning the top-level
/// `jsr` and `npm` objects, each keyed `name@version` (scoped names keep their leading `@`). A name
/// can appear at several versions (duplicate graph copies); the newest is kept so a moved direct
/// declaration is not masked by a stale transitive copy — matching the adapter's own `locked_versions`.
/// `deno.lock` is JSON, so this parses it with `serde_json` (already a test dependency) rather than a
/// line scan, the `deno.lock` analogue of [`pnpm_lock_pins`].
pub fn deno_lock_pins(lock: &[u8]) -> BTreeMap<String, String> {
    let Ok(doc) = serde_json::from_slice::<serde_json::Value>(lock) else {
        return BTreeMap::new();
    };
    let mut pins: BTreeMap<String, String> = BTreeMap::new();
    for section in ["jsr", "npm"] {
        let Some(obj) = doc.get(section).and_then(serde_json::Value::as_object) else {
            continue;
        };
        for key in obj.keys() {
            let Some(at) = key.rfind('@').filter(|&index| index > 0) else {
                continue;
            };
            let (name, version) = (key[..at].to_string(), key[at + 1..].to_string());
            match pins.entry(name) {
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    if pnpm_version_gt(&version, slot.get()) {
                        *slot.get_mut() = version;
                    }
                }
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(version);
                }
            }
        }
    }
    pins
}

/// One `go.mod` require line split into its parts.
struct GoRequire {
    /// The required module path.
    path: String,
    /// The `v`-prefixed pinned version.
    version: String,
}

/// Split a `module/path v1.2.3` line, requiring a `v`-prefixed second field.
fn go_require_pair(line: &str) -> Option<GoRequire> {
    let mut fields = line.split_whitespace();
    let path = fields.next()?;
    let version = fields.next()?;
    version.starts_with('v').then(|| GoRequire {
        path: path.to_string(),
        version: version.to_string(),
    })
}

/// Extract the quoted value of a `key = "value"` line, if the line is exactly that field.
fn toml_field(line: &str, key: &str) -> Option<String> {
    let rest = line.strip_prefix(key)?.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let inner = rest.strip_prefix('"')?;
    let end = inner.find('"')?;
    Some(inner[..end].to_owned())
}
