//! End-to-end convergence tests that drive the REAL `pnpm` resolver against fixtures generated on
//! the fly in temp dirs. These guard the pnpm adapter's whole-graph re-resolve: the adapter pins each
//! eligible importer-declared candidate to cooldown's exact target in one joint importer-filtered
//! update — a candidate no importer declares takes the temporary qualified-override leg instead —
//! then builds the report from the full before/after `pnpm-lock.yaml` diff. So a candidate can
//! never silently move another package, mutually-exclusive peers settle at a single fixed point,
//! and a converged graph re-applies to a byte-stable lock.
//!
//! # The old bug
//!
//! The earlier adapter applied each candidate with its own `pnpm update <name>@<version> --no-save`.
//! For a transitive-only candidate that command moves nothing (pnpm only re-pins *direct*
//! dependencies by name), so a real upgrade silently did nothing; worse, a per-package update that
//! *did* re-resolve could move other packages between candidates without recording it. The whole-graph
//! pass closes both gaps.
//!
//! # Determinism
//!
//! pnpm has no absolute publish-date cutoff — only a *rolling* `minimumReleaseAge` minute count. But
//! the two coincide: excluding releases younger than `now - FREEZE` is exactly excluding releases
//! published after `FREEZE`. So the fixture seeds (and cooldown resolves) with
//! `minimumReleaseAge = now - FREEZE`, which replays the npm registry's publish history as of the
//! freeze instant (append-mostly: only an unpublish of a fixture dep could change it). The minute
//! count drifts by only seconds between the seed and the cooldown run (far below the day-scale
//! window), so the matured set is stable. The registry's other live input — the mutable `latest`
//! dist-tag, which a maintainer can move at any time — is decoupled by running every fixture
//! [`tag_independent`](support::Fixture::tag_independent) (`--no-respect-dist-tags`); only the
//! dedicated `convergence_pnpm_dist_tags` probe couples to it. Assertions check INVARIANTS
//! (convergence, no-silent-change, cross-command agreement), never hard-coded versions.
//!
//! # The conflict
//!
//! Peer-dependency mutual exclusion is the canonical pnpm ping-pong source. The fixture is the
//! `eslint` v8/v9 split: the importer declares `eslint` and `@typescript-eslint/eslint-plugin`, seeded on the
//! v7/eslint-8 line. The newest-within-window `@typescript-eslint/eslint-plugin` (v8) peers on
//! `eslint: ^8.57.0 || ^9.0.0` and pulls `eslint` to v9, while the older toolchain peers on eslint 8 —
//! mutually exclusive peers the whole-graph resolve settles in one pass.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration-test code; a failing assertion or missing fixture SHOULD panic (clippy.toml allows unwrap/expect/panic in tests)"
)]

mod support;

use color_eyre::eyre;
use indoc::{formatdoc, indoc};
use support::{ChangeVersions, Fixture, pnpm_lock_pins};

/// The absolute resolution cutoff. The npm registry's publish history before this instant is
/// append-mostly (only an unpublish of a fixture dep could change it), so the matured-version set
/// is stable across runs. At this instant the eslint v9 / typescript-eslint v8 line is matured and
/// the seed v7/eslint-8 line is upgradable.
const FREEZE: &str = "2024-08-01T00:00:00Z";

/// A later cutoff used only to seed a genuinely too-fresh starting lock for the `fix` test: deps
/// resolved here are newer than `FREEZE`, so evaluating them under it flags them as cooldown
/// violations to mature down.
const FREEZE_LATER: &str = "2024-10-01T00:00:00Z";

/// The conflict fixture manifest. `eslint` spans the v8/v9 boundary and `@typescript-eslint/eslint-plugin`
/// the v7/v8 boundary, so the within-window upgrade pulls the peer-mutually-exclusive newest of each.
/// The caret ranges (`^8.40.0`, `^7.0.0`) seed an old v7/eslint-8 line that is a clear forward move and,
/// being open ranges rather than exact pins, let cooldown actually *plan* the move (an exact pin is
/// `held`, so plan-respecting apply would never touch it). The eslint split is cross-major, so the
/// conflict tests pass `--major` to admit it.
const PACKAGE_JSON: &str = indoc! {r#"
    {
      "name": "cooldown-pnpm-conflict-fixture",
      "version": "0.1.0",
      "private": true,
      "dependencies": {
        "eslint": "^8.40.0",
        "@typescript-eslint/eslint-plugin": "^7.0.0"
      }
    }
"#};

/// pnpm warns (not errors) on peer mismatches by default and auto-installs missing peers, so the joint
/// resolve can settle the eslint split rather than hard-failing on it — the realistic developer
/// configuration this test exercises.
const NPMRC: &str = indoc! {"
    strict-peer-dependencies=false
    auto-install-peers=true
"};

/// The rolling `minimumReleaseAge` (whole minutes) that reproduces an absolute cutoff: everything
/// younger than `now - cutoff` is excluded, i.e. everything published after `cutoff`. The seed and the
/// cooldown run share the same wall clock (seconds apart), so the matured set is stable.
fn minimum_release_age_minutes(cutoff: &str) -> i64 {
    let cutoff: jiff::Timestamp = cutoff.parse().expect("cutoff parses");
    let minutes = jiff::Timestamp::now().duration_since(cutoff).as_secs() / 60;
    assert!(minutes > 0, "cutoff {cutoff} must be in the past");
    minutes
}

/// Seed a `pnpm-lock.yaml` by resolving the fixture under the freeze cutoff's `minimumReleaseAge`, so
/// the starting state itself reproduces from the registry history as of `cutoff` and every seeded
/// entry is already within the window (a plain seed would resolve to *latest* and then trip the
/// window on the first cooldown run).
fn seed_lock(fixture: &Fixture, cutoff: &str) {
    let minutes = minimum_release_age_minutes(cutoff).to_string();
    fixture
        .run_tool(
            "pnpm",
            &[
                "install",
                "--lockfile-only",
                &format!("--config.minimumReleaseAge={minutes}"),
            ],
            &[],
        )
        .expect_success();
}

/// A package window shorter than the native one lands its younger target with pnpm's default
/// `minimumReleaseAgeStrict`, which refuses any young version `--no-save` cannot record.
#[test]
fn upgrade_sync_persists_a_shorter_package_windows_exact_native_exclusion() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    assert_shorter_package_window_persists_exact_native_exclusion(indoc::indoc! {"
        packages: []
    "})
}

/// The same landing with strictness relaxed, where pnpm admits a young version without approval.
#[test]
fn upgrade_sync_persists_a_shorter_package_windows_exact_native_exclusion_without_strictness()
-> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    assert_shorter_package_window_persists_exact_native_exclusion(indoc::indoc! {"
        packages: []
        minimumReleaseAgeStrict: false
    "})
}

fn assert_shorter_package_window_persists_exact_native_exclusion(
    native_config: &str,
) -> eyre::Result<()> {
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write(
        "package.json",
        indoc::indoc! {r#"
            {
              "name": "cooldown-pnpm-shorter-window-fixture",
              "version": "0.1.0",
              "private": true,
              "dependencies": { "lodash": "^4.17.20" }
            }
        "#},
    );
    fixture.write("pnpm-workspace.yaml", native_config);
    seed_lock(&fixture, "2020-09-01T00:00:00Z");
    assert_eq!(
        pnpm_lock_pins(&fixture.read_bytes("pnpm-lock.yaml"))
            .get("lodash")
            .map(String::as_str),
        Some("4.17.20")
    );

    // The rolling native cutoff excludes 4.17.21, published in February 2021.
    // The shorter package window reproduces a March 2021 cutoff on every test run.
    let native_minutes = minimum_release_age_minutes("2020-09-01T00:00:00Z");
    let package_minutes = minimum_release_age_minutes("2021-03-01T00:00:00Z");
    fixture.write(
        "cooldown.toml",
        &indoc::formatdoc! {r#"
            min-age = "{native_minutes}m"

            [package.lodash]
            min-age = "{package_minutes}m"
        "#},
    );
    let upgraded = fixture.cooldown_json_traced(
        "adopt a version inside the native window",
        &["upgrade", "--sync"],
    )?;
    assert!(upgraded.ok(), "upgrade must succeed: {upgraded:#?}");
    assert_eq!(upgraded.summary_applied(), 1);
    assert_pnpm_lock_current(&upgraded);
    let lock_after_upgrade = fixture.read_bytes("pnpm-lock.yaml");
    assert_eq!(
        pnpm_lock_pins(&lock_after_upgrade)
            .get("lodash")
            .map(String::as_str),
        Some("4.17.21")
    );
    let native = String::from_utf8(fixture.read_bytes("pnpm-workspace.yaml"))?;
    assert!(native.contains(&format!("minimumReleaseAge: {native_minutes}")));
    assert!(native.contains("lodash@4.17.21"), "{native}");
    assert!(
        !native
            .lines()
            .any(|line| { matches!(line.trim(), "- lodash" | r#"- "lodash""# | "- 'lodash'") })
    );

    let resynced =
        fixture.cooldown_json_traced("retain the adopted exact permission", &["sync"])?;
    assert!(
        resynced.ok(),
        "sync must retain the admitted pin: {resynced:#?}"
    );
    assert_eq!(native.as_bytes(), fixture.read_bytes("pnpm-workspace.yaml"));

    // A separate pnpm process gets no temporary CLI exclusions from cooldown.
    fixture
        .run_tool_traced(
            "verify native policy accepts the adopted lock",
            "pnpm",
            &["install", "--frozen-lockfile", "--lockfile-only"],
            &[],
        )?
        .require_success()?;
    assert_eq!(lock_after_upgrade, fixture.read_bytes("pnpm-lock.yaml"));
    Ok(())
}

/// The release train behind the young-transitive tests: every `@sentry/utils` release pins the
/// `@sentry/types` published with it exactly, as Next.js pins `@next/env`.
/// The seed holds 5.22.3 (2020-08); the shorter package window admits 5.30.0 (2021-01), whose
/// `@sentry/types@5.30.0` is as young under the native window as the pin itself.
/// `extra_dependencies` adds root dependencies beside the train, and `native` is written to
/// pnpm-workspace.yaml once the lock is seeded, with `{native_minutes}` replaced by the native
/// window.
struct ReleaseTrain<'a> {
    package_rules: &'a str,
    extra_dependencies: &'a str,
    native: &'a str,
}

const UTILS_RULE: &str = indoc::indoc! {r#"
    [package."@sentry/utils"]
    min-age = "{package_minutes}m"
"#};

const TRAIN_RULE: &str = indoc::indoc! {r#"
    [package."@sentry/*"]
    min-age = "{package_minutes}m"
"#};

fn release_train_fixture(train: &ReleaseTrain<'_>) -> (Fixture, i64) {
    let fixture = Fixture::pnpm().tag_independent();
    let extra = train.extra_dependencies;
    fixture.write(
        "package.json",
        &indoc::formatdoc! {r#"
            {{
              "name": "cooldown-pnpm-release-train-fixture",
              "version": "0.1.0",
              "private": true,
              "dependencies": {{ "@sentry/utils": "^5.22.0"{extra} }}
            }}
        "#},
    );
    fixture.write("pnpm-workspace.yaml", "packages: []\n");
    seed_lock(&fixture, "2020-09-01T00:00:00Z");
    let pins = pnpm_lock_pins(&fixture.read_bytes("pnpm-lock.yaml"));
    assert_eq!(
        pins.get("@sentry/utils").map(String::as_str),
        Some("5.22.3")
    );
    assert_eq!(
        pins.get("@sentry/types").map(String::as_str),
        Some("5.22.3")
    );

    let native_minutes = minimum_release_age_minutes("2020-09-01T00:00:00Z");
    let package_minutes = minimum_release_age_minutes("2021-03-01T00:00:00Z");
    fixture.write(
        "pnpm-workspace.yaml",
        &train
            .native
            .replace("{native_minutes}", &native_minutes.to_string()),
    );
    let rules = train
        .package_rules
        .replace("{package_minutes}", &package_minutes.to_string());
    fixture.write(
        "cooldown.toml",
        &indoc::formatdoc! {r#"
            min-age = "{native_minutes}m"

            {rules}
        "#},
    );
    (fixture, native_minutes)
}

/// The native settings `upgrade --sync` starts from before it writes the window.
const NO_NATIVE_WINDOW: &str = "packages: []\n";

/// A persisted native window, as an earlier `sync` or the user left it.
const NATIVE_WINDOW: &str = indoc::indoc! {"
    packages: []
    minimumReleaseAge: {native_minutes}
"};

/// pnpm's frozen verification of the lock with no cooldown argument and a fresh cache, so no
/// verification pnpm recorded earlier stands in for it.
fn assert_bare_pnpm_accepts_the_lock(fixture: &Fixture, phase: &str) -> eyre::Result<()> {
    let cache = tempfile::tempdir()?;
    let cache_dir = format!("--config.cache-dir={}", cache.path().display());
    let lock = fixture.read_bytes("pnpm-lock.yaml");
    fixture
        .run_tool_traced(
            phase,
            "pnpm",
            &[
                "install",
                "--frozen-lockfile",
                "--lockfile-only",
                &cache_dir,
            ],
            &[],
        )?
        .require_success()?;
    assert_eq!(lock, fixture.read_bytes("pnpm-lock.yaml"));
    Ok(())
}

/// A genuine `pnpm install --frozen-lockfile` of the project, `node_modules` included, with no
/// cooldown argument and a fresh cache and store, so no verification or package pnpm kept from
/// earlier stands in for it; it must neither fail nor change the lock or the settings.
fn assert_bare_pnpm_installs(fixture: &Fixture, phase: &str) -> eyre::Result<()> {
    let cache = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let cache_dir = format!("--config.cache-dir={}", cache.path().display());
    let store_dir = format!("--config.store-dir={}", store.path().display());
    let lock = fixture.read_bytes("pnpm-lock.yaml");
    let settings = fixture.read_bytes("pnpm-workspace.yaml");
    fixture
        .run_tool_traced(
            phase,
            "pnpm",
            &["install", "--frozen-lockfile", &cache_dir, &store_dir],
            &[],
        )?
        .require_success()?;
    assert_eq!(lock, fixture.read_bytes("pnpm-lock.yaml"));
    assert_eq!(settings, fixture.read_bytes("pnpm-workspace.yaml"));
    Ok(())
}

/// A shorter package window lands a pin that drags in an equally young exact-pinned sibling when
/// another package rule admits the sibling too, under pnpm's default `minimumReleaseAgeStrict`.
/// The upgrade itself records both young versions exactly, so a bare pnpm accepts the lock before
/// any later `sync`, and every later `sync` and `upgrade` leaves the result as it is.
#[test]
fn upgrade_sync_lands_a_pin_whose_young_transitive_another_rule_admits() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let (fixture, native_minutes) = release_train_fixture(&ReleaseTrain {
        package_rules: TRAIN_RULE,
        extra_dependencies: "",
        native: NO_NATIVE_WINDOW,
    });
    // Scoped to the parent, so the sibling can only land as the pin's collateral.
    assert_release_train_lands(
        &fixture,
        native_minutes,
        &["upgrade", "--sync", "--package", "@sentry/utils"],
    )
}

/// The same landing under a window the workspace already persists, without `--sync`.
#[test]
fn upgrade_lands_a_pin_whose_young_transitive_another_rule_admits_under_a_persisted_window()
-> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let (fixture, native_minutes) = release_train_fixture(&ReleaseTrain {
        package_rules: TRAIN_RULE,
        extra_dependencies: "",
        native: NATIVE_WINDOW,
    });
    assert_release_train_lands(
        &fixture,
        native_minutes,
        &["upgrade", "--package", "@sentry/utils"],
    )
}

fn assert_release_train_lands(
    fixture: &Fixture,
    native_minutes: i64,
    upgrade: &[&str],
) -> eyre::Result<()> {
    let upgraded = fixture
        .cooldown_json_traced("adopt the release train inside the native window", upgrade)?;
    assert!(upgraded.ok(), "upgrade must succeed: {upgraded:#?}");
    assert!(
        upgraded.applied_names().contains("@sentry/utils"),
        "{upgraded:#?}"
    );
    assert_pnpm_lock_current(&upgraded);
    let lock_after_upgrade = fixture.read_bytes("pnpm-lock.yaml");
    let pins = pnpm_lock_pins(&lock_after_upgrade);
    assert_eq!(
        pins.get("@sentry/utils").map(String::as_str),
        Some("5.30.0")
    );
    assert_eq!(
        pins.get("@sentry/types").map(String::as_str),
        Some("5.30.0")
    );

    // Both young versions are exempted exactly, and nothing package-wide.
    let native = String::from_utf8(fixture.read_bytes("pnpm-workspace.yaml"))?;
    assert!(native.contains(&format!("minimumReleaseAge: {native_minutes}")));
    assert!(native.contains(r#""@sentry/utils@5.30.0""#), "{native}");
    assert!(native.contains(r#""@sentry/types@5.30.0""#), "{native}");
    assert!(
        !native.contains(r#""@sentry/*""#),
        "only exact versions are exempted: {native}"
    );

    // pnpm itself accepts the adopted lock before any later `sync` could have helped.
    assert_bare_pnpm_accepts_the_lock(fixture, "verify native policy accepts the adopted lock")?;

    // `sync` keeps every exemption, whether it selects the whole project or only the parent.
    for args in [&["sync"][..], &["sync", "--package", "@sentry/utils"][..]] {
        let resynced = fixture.cooldown_json_traced("retain the adopted permissions", args)?;
        assert!(
            resynced.ok(),
            "sync must retain the admissions: {resynced:#?}"
        );
        assert_eq!(
            native.as_bytes(),
            fixture.read_bytes("pnpm-workspace.yaml"),
            "{args:?}"
        );
    }

    // A second upgrade finds nothing left to do.
    let again = fixture.cooldown_json_traced("upgrade the adopted train again", upgrade)?;
    assert!(again.ok(), "the second upgrade must succeed: {again:#?}");
    assert_eq!(again.summary_applied(), 0, "{again:#?}");
    assert_eq!(lock_after_upgrade, fixture.read_bytes("pnpm-lock.yaml"));
    assert_eq!(native.as_bytes(), fixture.read_bytes("pnpm-workspace.yaml"));

    // The final project installs with a bare pnpm, `node_modules` and all.
    assert_bare_pnpm_installs(fixture, "install the final project with a bare pnpm")
}

/// Asserts that `upgraded` holds `@sentry/utils` at its 5.30.0 target as `transitive_in_cooldown`,
/// naming the young `@sentry/types` sibling.
fn assert_held_by_the_young_sibling(upgraded: &support::Envelope) {
    let held = upgraded
        .items()
        .iter()
        .find(|item| {
            item.get("name").and_then(serde_json::Value::as_str) == Some("@sentry/utils")
                && item.get("to").and_then(serde_json::Value::as_str) == Some("5.30.0")
        })
        .and_then(|item| item.get("skipped"))
        .expect("the held pin explains itself");
    assert_eq!(
        held.get("reason").and_then(serde_json::Value::as_str),
        Some("transitive_in_cooldown"),
        "{held:#?}"
    );
    assert_eq!(
        held.get("offending").and_then(serde_json::Value::as_str),
        Some("@sentry/types"),
        "{held:#?}"
    );
}

/// When no rule admits the young sibling the pin drags in, the pin is held with cooldown's own
/// verdict naming the sibling rather than pnpm's raw strictness error, and nothing is written.
#[test]
fn upgrade_holds_a_pin_whose_young_transitive_no_rule_admits() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let (fixture, _) = release_train_fixture(&ReleaseTrain {
        package_rules: UTILS_RULE,
        extra_dependencies: "",
        native: NO_NATIVE_WINDOW,
    });
    // The window `upgrade --sync` writes first, so the comparison below sees only the upgrade.
    fixture
        .cooldown_traced("persist the native window", &["sync"])?
        .require_success()?;
    let lock_before = fixture.read_bytes("pnpm-lock.yaml");
    let native_before = fixture.read_bytes("pnpm-workspace.yaml");

    let upgraded = fixture.cooldown_json_traced(
        "hold the pin behind its young sibling",
        &["upgrade", "--sync"],
    )?;
    assert!(upgraded.ok(), "upgrade must succeed: {upgraded:#?}");
    assert_eq!(upgraded.summary_applied(), 0, "{upgraded:#?}");
    assert_held_by_the_young_sibling(&upgraded);
    assert_eq!(lock_before, fixture.read_bytes("pnpm-lock.yaml"));
    assert_eq!(native_before, fixture.read_bytes("pnpm-workspace.yaml"));
    let native_after = String::from_utf8(fixture.read_bytes("pnpm-workspace.yaml"))?;
    assert!(
        !native_after.contains("@sentry/"),
        "no young version is exempted: {native_after}"
    );
    Ok(())
}

/// Holding the pin isolates it: an unrelated candidate of the same run, admitted by its own
/// shorter window, still lands with its exact exemption, and the lock stays installable.
#[test]
fn upgrade_lands_an_unrelated_candidate_beside_a_pin_held_by_its_young_transitive()
-> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let rules = formatdoc! {"
        {UTILS_RULE}
        {}", UTILS_RULE.replace(r#""@sentry/utils""#, "lodash")};
    let (fixture, _) = release_train_fixture(&ReleaseTrain {
        package_rules: &rules,
        extra_dependencies: r#", "lodash": "^4.17.19""#,
        native: NATIVE_WINDOW,
    });
    assert_eq!(
        pnpm_lock_pins(&fixture.read_bytes("pnpm-lock.yaml"))
            .get("lodash")
            .map(String::as_str),
        Some("4.17.20")
    );

    let upgraded =
        fixture.cooldown_json_traced("land lodash beside the held release train", &["upgrade"])?;
    assert!(upgraded.ok(), "upgrade must succeed: {upgraded:#?}");
    assert_held_by_the_young_sibling(&upgraded);
    assert_pnpm_lock_current(&upgraded);
    let pins = pnpm_lock_pins(&fixture.read_bytes("pnpm-lock.yaml"));
    assert_eq!(pins.get("lodash").map(String::as_str), Some("4.17.21"));
    assert_eq!(
        pins.get("@sentry/utils").map(String::as_str),
        Some("5.22.3")
    );
    assert_eq!(
        pins.get("@sentry/types").map(String::as_str),
        Some("5.22.3")
    );
    let native = String::from_utf8(fixture.read_bytes("pnpm-workspace.yaml"))?;
    assert!(native.contains(r#""lodash@4.17.21""#), "{native}");
    assert!(!native.contains("@sentry/"), "{native}");
    assert_bare_pnpm_accepts_the_lock(&fixture, "verify native policy accepts the partial upgrade")
}

/// `--transitive allow` leaves a young transitive in place only where pnpm's own gate accepts it,
/// so under a persisted window the pin is still held, by the sibling pnpm would refuse.
#[test]
fn upgrade_transitive_allow_holds_a_pin_whose_young_transitive_pnpm_refuses() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let (fixture, _) = release_train_fixture(&ReleaseTrain {
        package_rules: UTILS_RULE,
        extra_dependencies: "",
        native: NATIVE_WINDOW,
    });
    let lock_before = fixture.read_bytes("pnpm-lock.yaml");
    let native_before = fixture.read_bytes("pnpm-workspace.yaml");

    let upgraded = fixture.cooldown_json_traced(
        "hold the pin behind a sibling pnpm refuses",
        &[
            "upgrade",
            "--transitive",
            "allow",
            "--package",
            "@sentry/utils",
        ],
    )?;
    assert!(upgraded.ok(), "upgrade must succeed: {upgraded:#?}");
    assert_eq!(upgraded.summary_applied(), 0, "{upgraded:#?}");
    assert_held_by_the_young_sibling(&upgraded);
    assert_eq!(lock_before, fixture.read_bytes("pnpm-lock.yaml"));
    assert_eq!(native_before, fixture.read_bytes("pnpm-workspace.yaml"));
    Ok(())
}

/// Persisting an admitted young pin keeps a hand-ordered native exclusion list in pnpm's order:
/// the pin joins its package's first rule in place, the stale version it held is pruned, and the
/// rules after it keep their places, so no other package's exemption changes.
#[test]
fn upgrade_persists_an_admission_into_the_packages_first_native_rule() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write(
        "package.json",
        indoc::indoc! {r#"
            {
              "name": "cooldown-pnpm-ordered-exclusions-fixture",
              "version": "0.1.0",
              "private": true,
              "dependencies": { "lodash": "^4.17.20" }
            }
        "#},
    );
    fixture.write("pnpm-workspace.yaml", "packages: []\n");
    seed_lock(&fixture, "2020-09-01T00:00:00Z");

    let native_minutes = minimum_release_age_minutes("2020-09-01T00:00:00Z");
    let package_minutes = minimum_release_age_minutes("2021-03-01T00:00:00Z");
    fixture.write(
        "pnpm-workspace.yaml",
        &indoc::formatdoc! {r#"
            packages: []
            minimumReleaseAge: {native_minutes}
            minimumReleaseAgeExclude:
              - "lodash@4.17.19"
              - "@types/*"
        "#},
    );
    fixture.write(
        "cooldown.toml",
        &indoc::formatdoc! {r#"
            min-age = "{native_minutes}m"

            [package.lodash]
            min-age = "{package_minutes}m"
        "#},
    );

    let upgraded =
        fixture.cooldown_json_traced("adopt lodash inside the native window", &["upgrade"])?;
    assert!(upgraded.ok(), "upgrade must succeed: {upgraded:#?}");
    assert_eq!(upgraded.summary_applied(), 1, "{upgraded:#?}");
    let native = String::from_utf8(fixture.read_bytes("pnpm-workspace.yaml"))?;
    assert!(
        native.contains(indoc! {r#"
            minimumReleaseAgeExclude:
              - "lodash@4.17.21"
              - "@types/*"
        "#}),
        "{native}"
    );

    // pnpm itself, with no cooldown arguments, accepts the adopted lock under the persisted rules.
    let lock = fixture.read_bytes("pnpm-lock.yaml");
    fixture
        .run_tool_traced(
            "verify native policy accepts the adopted lock",
            "pnpm",
            &["install", "--frozen-lockfile", "--lockfile-only"],
            &[],
        )?
        .require_success()?;
    assert_eq!(lock, fixture.read_bytes("pnpm-lock.yaml"));
    Ok(())
}

fn assert_pnpm_lock_current(report: &support::Envelope) {
    assert_eq!(
        report.lock_status(),
        Some("current"),
        "pnpm should prove pnpm-lock.yaml current for this run"
    );
    assert!(
        !report.warning_kinds().contains("lock_unknown"),
        "successful pnpm mutations must not emit the pre-existing-lock warning"
    );
}

fn conflict_fixture(seed_cutoff: &str) -> Fixture {
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write("package.json", PACKAGE_JSON);
    fixture.write(".npmrc", NPMRC);
    seed_lock(&fixture, seed_cutoff);
    fixture
}

fn add_root_dependency(fixture: &Fixture, name: &str, spec: &str) {
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fixture.read_bytes("package.json")).expect("package.json parses");
    let deps = manifest
        .get_mut("dependencies")
        .and_then(serde_json::Value::as_object_mut)
        .expect("fixture has dependencies");
    deps.insert(
        name.to_string(),
        serde_json::Value::String(spec.to_string()),
    );
    let body = serde_json::to_string_pretty(&manifest).expect("manifest serializes");
    fixture.write("package.json", &format!("{body}\n"));
}

#[test]
fn check_accepts_a_current_pnpm_lock() {
    skip_if_missing!("pnpm");
    let fixture = conflict_fixture(FREEZE);

    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE]);
    assert!(check.ok(), "current pnpm lock should pass check");
    assert_eq!(check.summary_errors(), 0);
    assert!(
        !check.error_kinds().contains("lock_unknown"),
        "pnpm frozen verification must not fall back to unknown lock currency"
    );
    assert!(
        !check.error_kinds().contains("stale_lock"),
        "current pnpm lock must not be reported stale"
    );
}

#[test]
fn check_reports_a_stale_pnpm_lock_from_frozen_verification() {
    skip_if_missing!("pnpm");
    let fixture = conflict_fixture(FREEZE);
    add_root_dependency(&fixture, "is-number", "^7.0.0");

    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE]);
    assert!(!check.ok(), "stale pnpm lock should fail the check gate");
    assert!(
        check.error_kinds().contains("stale_lock"),
        "stale manifest/lock mismatch must be a stale_lock error, got {:?}",
        check.error_kinds()
    );
    assert!(
        !check.error_kinds().contains("lock_unknown"),
        "pnpm should prove staleness, not report unknown lock currency"
    );
    // The error names the lockfile and its project ahead of pnpm's own failure text, so a
    // repository with several locks knows which one pnpm rejected.
    assert!(
        check
            .error_messages()
            .iter()
            .any(|message| message.contains("pnpm-lock.yaml is stale in ")),
        "the stale-lock error must name the project whose lock is stale, got {:?}",
        check.error_messages()
    );
}

/// `--allow-stale-lock` still recognizes the real pnpm's stale-lock refusal: the stale lock is a
/// warning, not a tool error, so cooldown reads pnpm's error code from its actual output.
#[test]
fn check_allow_stale_lock_waives_pnpms_stale_lock_refusal() {
    skip_if_missing!("pnpm");
    let fixture = conflict_fixture(FREEZE);
    add_root_dependency(&fixture, "is-number", "^7.0.0");

    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE, "--allow-stale-lock"]);
    assert!(
        check.ok(),
        "--allow-stale-lock should waive the stale lock: {:?}",
        check.error_kinds()
    );
    assert!(
        check.warning_kinds().contains("stale_lock"),
        "the waived stale lock must stay visible as a warning, got {:?}",
        check.warning_kinds()
    );
    assert!(
        !check.error_kinds().contains("tool_failed"),
        "pnpm's stale-lock refusal is not a tool failure"
    );
}

/// A lock whose recorded settings no longer match the configuration is stale too: pnpm refuses it
/// with `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`, and cooldown reports a stale lock, not a tool error.
#[test]
fn check_reports_a_pnpm_config_mismatch_as_a_stale_lock() {
    skip_if_missing!("pnpm");
    let fixture = conflict_fixture(FREEZE);
    fixture.write(
        "pnpm-workspace.yaml",
        indoc::indoc! {r#"
            packages: []
            overrides:
              is-number: "7.0.0"
        "#},
    );

    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE]);
    assert!(
        !check.ok(),
        "a config-mismatched lock should fail the check gate"
    );
    assert!(
        check.error_kinds().contains("stale_lock") && !check.error_kinds().contains("tool_failed"),
        "an overrides mismatch must be a stale_lock error, got {:?}",
        check.error_kinds()
    );
}

#[test]
fn check_lock_refreshes_a_stale_pnpm_lock_before_evaluation() {
    skip_if_missing!("pnpm");
    let fixture = conflict_fixture(FREEZE);
    let lock_before = fixture.read_bytes("pnpm-lock.yaml");
    add_root_dependency(&fixture, "is-number", "^7.0.0");

    let check = fixture.cooldown_json(&["check", "--lock", "--freeze", FREEZE]);
    assert!(check.ok(), "check --lock should refresh and then evaluate");
    assert_eq!(check.summary_errors(), 0);
    assert!(
        !check.error_kinds().contains("stale_lock")
            && !check.error_kinds().contains("lock_unknown"),
        "refreshed pnpm lock should not emit lock-currency errors: {:?}",
        check.error_kinds()
    );

    let lock_after = fixture.read_bytes("pnpm-lock.yaml");
    assert_ne!(
        lock_before, lock_after,
        "check --lock should rewrite the stale lock"
    );
    let lock_text = String::from_utf8(lock_after).expect("lock is utf8");
    assert!(
        lock_text.contains("is-number"),
        "refreshed lock should include the newly declared dependency"
    );
}

#[test]
fn upgrade_converges_to_a_fixed_point() {
    skip_if_missing!("pnpm");
    let fixture = conflict_fixture(FREEZE);

    // First upgrade: cooldown re-resolves the whole graph under the window in one joint pass, pinning
    // each planned candidate to its target and settling the cross-major eslint peer split (`--major`
    // admits the v8→v9 / v7→v8 moves).
    let first = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert!(
        first.ok(),
        "first upgrade should succeed: {}",
        fixture
            .cooldown(&["upgrade", "--major", "--freeze", FREEZE])
            .stderr_str()
    );
    assert_pnpm_lock_current(&first);
    assert!(
        first.summary_applied() >= 2,
        "first upgrade should apply the matured eslint/typescript-eslint line, got {}",
        first.summary_applied()
    );
    let lock_after_first = fixture.read_bytes("pnpm-lock.yaml");

    // Second upgrade: already at the fixed point, so nothing moves and the lock is byte-identical.
    let second = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert_eq!(
        second.summary_applied(),
        0,
        "second upgrade must be a no-op (fixed point), no ping-pong"
    );
    assert_eq!(
        lock_after_first,
        fixture.read_bytes("pnpm-lock.yaml"),
        "lock must be byte-identical across the two converged runs"
    );
}

/// The releases a pnpm lock records in its `packages:` section, as `(name, version)`.
fn pnpm_releases(lock: &[u8]) -> std::collections::BTreeSet<(String, String)> {
    let text = String::from_utf8_lossy(lock);
    let mut in_packages = false;
    let mut releases = std::collections::BTreeSet::new();
    for line in text.lines() {
        if !line.starts_with(' ') && !line.is_empty() {
            in_packages = line == "packages:";
            continue;
        }
        let Some(key) = line.strip_prefix("  ").filter(|key| !key.starts_with(' ')) else {
            continue;
        };
        if !in_packages {
            continue;
        }
        let key = key.trim_end_matches(':').trim_matches('\'');
        if let Some((name, version)) = key.rsplit_once('@').filter(|(name, _)| !name.is_empty()) {
            releases.insert((name.to_owned(), version.to_owned()));
        }
    }
    releases
}

/// The version each requirement of a pnpm lock's `snapshots:` section binds, by holder snapshot
/// and package name, peer context dropped.
fn snapshot_requirements(lock: &[u8]) -> std::collections::BTreeMap<(String, String), String> {
    let text = String::from_utf8_lossy(lock);
    let mut requirements = std::collections::BTreeMap::new();
    let (mut in_snapshots, mut holder, mut in_group) = (false, None, false);
    for line in text.lines() {
        if !line.starts_with(' ') && !line.is_empty() {
            in_snapshots = line == "snapshots:";
            continue;
        }
        if !in_snapshots || line.is_empty() {
            continue;
        }
        if let Some(key) = line.strip_prefix("  ").filter(|key| !key.starts_with(' ')) {
            holder = Some(key.trim_end_matches(':').trim_matches('\'').to_owned());
            in_group = false;
        } else if let Some(group) = line
            .strip_prefix("    ")
            .filter(|key| !key.starts_with(' '))
        {
            in_group = matches!(group, "dependencies:" | "optionalDependencies:");
        } else if let (Some(holder), true) = (&holder, in_group)
            && let Some((name, version)) = line.trim().split_once(": ")
        {
            let version = version.split('(').next().unwrap_or(version);
            requirements.insert(
                (holder.clone(), name.trim_matches('\'').to_owned()),
                version.to_owned(),
            );
        }
    }
    requirements
}

/// The rows of an upgrade are the importer's own moves and those of the transitives that moved with
/// their every holder, such as eslint's own dependencies: such a holder's requirement goes on in
/// the release the holder moved to.
#[test]
fn upgrade_reports_only_moves_the_lock_proves() {
    skip_if_missing!("pnpm");
    let fixture = conflict_fixture(FREEZE);

    let lock_before = fixture.read_bytes("pnpm-lock.yaml");
    let report = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert!(report.ok(), "upgrade should succeed");
    let lock_after = fixture.read_bytes("pnpm-lock.yaml");

    let (before, after) = (pnpm_releases(&lock_before), pnpm_releases(&lock_after));
    // No package both locks hold binds another version of a requirement: every transitive the
    // joint resolve moved went with a holder that changed version too.
    let (held_before, held_after) = (
        snapshot_requirements(&lock_before),
        snapshot_requirements(&lock_after),
    );
    let surviving_moves: Vec<_> = held_before
        .iter()
        .filter(|(requirement, from)| held_after.get(*requirement).is_some_and(|to| to != *from))
        .collect();
    // The parser reads requirements both locks hold, such as these, before any is found unmoved.
    for (holder, name, version) in [
        ("chalk@4.1.2", "ansi-styles", "4.3.0"),
        ("debug@4.3.6", "ms", "2.1.2"),
    ] {
        let requirement = (holder.to_owned(), name.to_owned());
        for held in [&held_before, &held_after] {
            assert_eq!(
                held.get(&requirement).map(String::as_str),
                Some(version),
                "{holder} requires {name}"
            );
        }
    }
    assert_eq!(surviving_moves, []);
    let rows: Vec<String> = report
        .applied_names()
        .into_iter()
        .flat_map(|name| {
            let changes = report.changes_for(&name);
            changes
                .into_iter()
                .map(move |ChangeVersions { from, to }| format!("{name} {from} {to}"))
        })
        .collect();
    assert_eq!(
        rows,
        [
            "@eslint/eslintrc 2.1.4 3.1.0",
            "@eslint/js 8.57.0 9.8.0",
            "@typescript-eslint/eslint-plugin 7.18.0 8.0.0",
            "@typescript-eslint/scope-manager 7.18.0 8.0.0",
            "@typescript-eslint/type-utils 7.18.0 8.0.0",
            "@typescript-eslint/types 7.18.0 8.0.0",
            "@typescript-eslint/typescript-estree 7.18.0 8.0.0",
            "@typescript-eslint/utils 7.18.0 8.0.0",
            "@typescript-eslint/visitor-keys 7.18.0 8.0.0",
            "eslint 8.57.0 9.8.0",
            "eslint-scope 7.2.2 8.0.2",
            "eslint-visitor-keys 3.4.3 4.0.0",
            "espree 9.6.1 10.1.0",
            "file-entry-cache 6.0.1 8.0.0",
            "flat-cache 3.2.0 4.0.1",
            "globals 13.24.0 14.0.0",
        ]
    );
    // Each release row names a `packages:` entry the lock lost or gained, so a package that kept
    // its version and only binds other peers, as `@eslint-community/eslint-utils` does after the
    // eslint major, is no row.
    let releases = report.lock_releases(".");
    assert!(!releases.is_empty(), "{:?}", report.items());
    for release in &releases {
        let (sign, rest) = release.split_at(1);
        let (name, version) = rest.rsplit_once(' ').expect("a release names its version");
        let release = (name.to_owned(), version.to_owned());
        let (lost, gained) = (before.contains(&release), after.contains(&release));
        assert!(
            if sign == "-" {
                lost && !gained
            } else {
                gained && !lost
            },
            "{sign}{name} {version}"
        );
    }
    assert!(report.warnings_of_kind("unpaired_move").is_empty());
}

#[test]
fn upgrade_advances_a_matured_transitive_no_importer_declares() {
    skip_if_missing!("pnpm");
    // The dompurify/quinn-proto class: `agent-base` is exact-pinned so the direct layer is inert,
    // and no importer declares its transitive `debug` (declared range `^4.3.4`). Seeding under
    // FREEZE locks debug at 4.3.6 (2024-07-27, the newest release then);
    // 4.3.7 (2024-09-06) matures under FREEZE_LATER while 4.4.0 (2024-12-06) stays outside it.
    // `pnpm update debug@…` cannot reach an undeclared package (named selectors match direct
    // dependencies only, `--depth` notwithstanding), so only the temporary qualified-override leg
    // can advance it.
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write(
        "package.json",
        r#"{ "name": "transitive-advance", "private": true, "dependencies": { "agent-base": "7.1.1" } }"#,
    );
    fixture.write(".npmrc", NPMRC);
    seed_lock(&fixture, FREEZE);
    let seeded = String::from_utf8(fixture.read_bytes("pnpm-lock.yaml")).expect("lock is utf-8");
    assert!(
        seeded.contains("debug@4.3.6"),
        "seed sanity: registry history as of FREEZE locks debug at 4.3.6"
    );

    let report = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE_LATER]);
    assert!(report.ok(), "upgrade should succeed");
    assert!(
        report.applied_names().contains("debug"),
        "the transitive advance must be its own applied row, applied={:?}",
        report.applied_names()
    );
    let lock = String::from_utf8(fixture.read_bytes("pnpm-lock.yaml")).expect("lock is utf-8");
    assert!(
        lock.contains("debug@4.3.7"),
        "debug advances to the newest release matured under FREEZE_LATER"
    );
    assert!(
        !lock.contains("overrides:"),
        "the temporary override must not persist in the settled lock"
    );

    // Converged: a second run under the same freeze plans nothing new.
    let second = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE_LATER]);
    assert!(second.ok(), "converged re-run should succeed");
    assert!(
        second.applied_names().is_empty(),
        "a converged graph re-applies to a fixed point, applied={:?}",
        second.applied_names()
    );
}

/// The settlement's self-validation: a transitive advance whose target a dependent's declared
/// range excludes must NOT survive the temporary override — the override-free settlement reverts
/// the pin instead of committing a broken constraint, and the row reports the hold truthfully.
#[test]
fn upgrade_reverts_a_transitive_advance_a_dependents_exact_pin_excludes() {
    skip_if_missing!("pnpm");
    // A first-party `file:` dependency exact-pins `debug 4.3.6`, standing in for the
    // monaco-editor/dompurify shape: no importer declares debug, so the advance rides the
    // qualified-override leg; 4.3.7 matures under FREEZE_LATER, the override forces it, and the
    // settlement must take it back — 4.3.6 is the only version the pinner admits.
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write(
        "package.json",
        r#"{ "name": "settlement-revert", "private": true, "dependencies": { "pinner": "file:./pinner" } }"#,
    );
    fixture.write(
        "pinner/package.json",
        r#"{ "name": "pinner", "version": "1.0.0", "dependencies": { "debug": "4.3.6" } }"#,
    );
    fixture.write(".npmrc", NPMRC);
    seed_lock(&fixture, FREEZE);
    let seeded = String::from_utf8(fixture.read_bytes("pnpm-lock.yaml")).expect("lock is utf-8");
    assert!(
        seeded.contains("debug@4.3.6"),
        "seed sanity: the exact pin locks debug at 4.3.6"
    );

    let report = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE_LATER]);
    assert!(report.ok(), "a held advance is a skip, not an error");
    assert!(
        report.held_conflict_names().contains("debug"),
        "the reverted advance is a held row, held={:?}",
        report.held_conflict_names()
    );
    let detail = report.skip_detail_for("debug").unwrap_or_default();
    assert!(
        detail.contains("settled at 4.3.6"),
        "the hold names where the settlement actually left the copy: {detail}"
    );
    let lock = String::from_utf8(fixture.read_bytes("pnpm-lock.yaml")).expect("lock is utf-8");
    assert!(
        lock.contains("debug@4.3.6") && !lock.contains("debug@4.3.7"),
        "the settlement reverts the out-of-range advance instead of committing it"
    );
    assert!(
        !lock.contains("overrides:"),
        "the temporary override must not persist in the settled lock"
    );

    // Converged: the held advance stays held, nothing oscillates.
    let second = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE_LATER]);
    assert!(second.ok(), "converged re-run should succeed");
    assert!(
        second.applied_names().is_empty(),
        "a held advance must not oscillate into an applied row, applied={:?}",
        second.applied_names()
    );
}

#[test]
fn outdated_agrees_with_upgrade() {
    skip_if_missing!("pnpm");
    let fixture = conflict_fixture(FREEZE);

    // Converge first so `outdated` and `upgrade` describe the same stable state.
    fixture
        .cooldown(&["upgrade", "--major", "--freeze", FREEZE])
        .expect_success();

    let outdated =
        fixture.cooldown_json(&["outdated", "--major", "--freeze", FREEZE, "--transitive"]);
    let blocked = outdated.outdated_with_status("blocked");
    let adoptable = outdated.outdated_with_status("adoptable");

    let upgrade = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE, "--dry-run"]);
    let held = upgrade.held_conflict_names();

    // Everything `upgrade` reports held, `outdated` must mark blocked. (A duplicate graph copy held by
    // an unrelated requirer can leave `blocked` a superset, so this is a subset check, not equality.)
    assert!(
        held.is_subset(&blocked),
        "every held candidate must be blocked by outdated: held={held:?}, blocked={blocked:?}"
    );
    // Nothing `outdated` calls adoptable may be one `upgrade` holds.
    assert!(
        adoptable.is_disjoint(&held),
        "nothing outdated calls adoptable may be held by upgrade: adoptable={adoptable:?}, held={held:?}"
    );
}

#[test]
fn upgrade_dry_run_agrees_with_real_upgrade() {
    skip_if_missing!("pnpm");

    // Real upgrade converges one fixture; the held set on the converged state is the real held set.
    let real_fixture = conflict_fixture(FREEZE);
    real_fixture
        .cooldown(&["upgrade", "--major", "--freeze", FREEZE])
        .expect_success();
    let real = real_fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE, "--dry-run"]);
    let real_held = real.held_conflict_names();

    // Dry-run on a separate converged fixture: the held set must match and the lock is untouched.
    let dry_fixture = conflict_fixture(FREEZE);
    dry_fixture
        .cooldown(&["upgrade", "--major", "--freeze", FREEZE])
        .expect_success();
    let lock_before = dry_fixture.read_bytes("pnpm-lock.yaml");
    let dry = dry_fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE, "--dry-run"]);
    let dry_held = dry.held_conflict_names();
    let lock_after = dry_fixture.read_bytes("pnpm-lock.yaml");

    assert_eq!(
        real_held, dry_held,
        "dry-run held set must equal the real upgrade held set: real={real_held:?}, dry={dry_held:?}"
    );
    assert_eq!(
        lock_before, lock_after,
        "--dry-run must leave the lock byte-identical"
    );
    assert_eq!(
        dry.lock_status(),
        None,
        "--dry-run never re-locks, so lockStatus is null"
    );
}

#[test]
fn fix_matures_too_fresh_deps_and_is_idempotent() {
    skip_if_missing!("pnpm");

    // Seed a genuinely too-fresh lock: resolved at the LATER cutoff, so several deps are newer than
    // FREEZE and are cooldown violations under it.
    let fixture = conflict_fixture(FREEZE_LATER);

    // `fix` matures the too-fresh deps down to versions at or before the freeze cutoff and re-locks.
    let fixed = fixture.cooldown_json(&["fix", "--freeze", FREEZE]);
    assert!(fixed.ok(), "fix should succeed: {fixed:#?}");
    assert_pnpm_lock_current(&fixed);
    assert_eq!(fixed.summary_errors(), 0, "fix should not error");
    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE]);
    assert!(check.ok(), "fix must leave a policy-clean graph");
    assert_eq!(check.summary_violations(), 0);

    let lock_after_fix = fixture.read_bytes("pnpm-lock.yaml");

    // Re-running fix is idempotent: nothing left to mature, lock byte-identical.
    let again = fixture.cooldown_json(&["fix", "--freeze", FREEZE]);
    assert_eq!(
        again.summary_applied(),
        0,
        "second fix must be a no-op (idempotent)"
    );
    assert_eq!(
        lock_after_fix,
        fixture.read_bytes("pnpm-lock.yaml"),
        "second fix must leave the lock byte-identical"
    );
}

fn native_minimum_age_migration_fixture() -> eyre::Result<(Fixture, Vec<u8>)> {
    // Seed without a persistent native policy so the lock can contain versions newer than FREEZE.
    // `nanoid` remains intentionally exempt after sync; the repair must preserve that native
    // exemption while adding exact allowances for the versions it is repairing. TypeScript is
    // pinned to an older, still-in-range version so `outdated` has one independently adoptable
    // candidate to verify against the rejected starting lock.
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write("package.json", PACKAGE_JSON);
    fixture.write(".npmrc", NPMRC);
    add_root_dependency(&fixture, "nanoid", "^3.3.0");
    add_root_dependency(&fixture, "typescript", "^5.0.0");
    let seed_minutes = minimum_release_age_minutes(FREEZE_LATER).to_string();
    fixture
        .run_tool_traced(
            "seed pre-policy lock",
            "pnpm",
            &[
                "install",
                "--lockfile-only",
                &format!("--config.minimumReleaseAge={seed_minutes}"),
            ],
            &[],
        )?
        .require_success()?;
    fixture
        .run_tool_traced(
            "pin independently adoptable TypeScript",
            "pnpm",
            &[
                "update",
                "typescript@5.4.5",
                "--lockfile-only",
                "--no-save",
                &format!("--config.minimumReleaseAge={seed_minutes}"),
            ],
            &[],
        )?
        .require_success()?;
    let minimum_age_minutes = minimum_release_age_minutes(FREEZE);
    // The window shares the `nanoid` rule's layer, where the package selector outranks the bare
    // default; a `--min-age` flag would outrank the exemption, which sync then withholds.
    fixture.write(
        "cooldown.toml",
        &indoc::formatdoc! {r#"
            min-age = "{minimum_age_minutes}m"

            [package.nanoid]
            latest = true
        "#},
    );

    // Activating the native gate after resolution makes pnpm reject the existing lock. This is the
    // migration state `fix` must cross rather than misclassifying every downgrade as a conflict.
    fixture
        .cooldown_traced("activate native minimum age", &["sync", "--tool", "pnpm"])?
        .require_success()?;
    let native_before_fix = fixture.read_bytes("pnpm-workspace.yaml");
    let native = String::from_utf8(native_before_fix.clone())?;
    assert!(
        native.contains(&format!("minimumReleaseAge: {minimum_age_minutes}")),
        "sync must persist the requested native release-age gate: {native}"
    );
    assert!(
        native.contains("minimumReleaseAgeExclude:") && native.contains("nanoid"),
        "sync must persist the package exemption the repair needs to preserve: {native}"
    );
    Ok((fixture, native_before_fix))
}

fn assert_native_gate_rejects_starting_lock(fixture: &Fixture) -> eyre::Result<()> {
    let lock_before_rejection = fixture.read_bytes("pnpm-lock.yaml");
    let rejected = fixture.run_tool_traced(
        "verify the starting lock is rejected",
        "pnpm",
        &["install", "--lockfile-only"],
        &[],
    )?;
    let rejection = formatdoc! {"
        {}
        {}", rejected.stdout_str(), rejected.stderr_str()};
    assert!(
        !rejected.status.success(),
        "the fixture must reproduce pnpm's rejected-lock migration state"
    );
    assert!(
        rejection.contains("[ERR_PNPM_MINIMUM_RELEASE_AGE_VIOLATION]"),
        "pnpm must reject the starting lock for the reason under test: {rejection}"
    );
    assert_eq!(
        lock_before_rejection,
        fixture.read_bytes("pnpm-lock.yaml"),
        "the raw preflight probe must leave the rejected lock unchanged"
    );
    Ok(())
}

/// `outdated` and `fix` recover after `sync` activates pnpm's native release-age gate.
#[test]
fn outdated_and_fix_recover_after_sync_activates_native_minimum_age() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));

    let (fixture, native_before_fix) = native_minimum_age_migration_fixture()?;
    assert_native_gate_rejects_starting_lock(&fixture)?;

    let outdated = fixture.cooldown_json_traced(
        "evaluate outdated from rejected lock",
        &["outdated", "--freeze", FREEZE],
    )?;
    assert!(outdated.ok(), "outdated should complete: {outdated:#?}");
    assert!(
        outdated
            .outdated_with_status("adoptable")
            .contains("typescript"),
        "the rejected baseline must not make the valid TypeScript update look blocked: {outdated:#?}"
    );
    assert!(
        !outdated
            .outdated_with_status("blocked")
            .contains("typescript"),
        "the valid TypeScript update must not be blocked by the starting-lock preflight"
    );

    let fixed =
        fixture.cooldown_json_traced("repair the rejected lock", &["fix", "--freeze", FREEZE])?;
    assert!(
        fixed.ok(),
        "fix should repair the pre-policy lock: {fixed:#?}"
    );
    assert_pnpm_lock_current(&fixed);
    assert!(
        fixed.summary_applied() > 0,
        "the too-new seed must require at least one downgrade"
    );
    for row in fixed
        .items()
        .iter()
        .filter(|row| row.get("skipped").is_some())
    {
        assert!(
            row["skipped"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("the lock does not pair")),
            "only repairs whose bindings changed without a provable continuation may be held: {row}"
        );
    }
    assert_eq!(fixed.summary_errors(), 0, "fix should not error");
    assert_eq!(
        native_before_fix,
        fixture.read_bytes("pnpm-workspace.yaml"),
        "temporary repair overrides must not leak into native config"
    );

    let check =
        fixture.cooldown_json_traced("verify the repaired lock", &["check", "--freeze", FREEZE])?;
    assert!(check.ok(), "the repaired lock should satisfy the policy");
    assert_eq!(check.summary_violations(), 0);
    Ok(())
}

/// The per-package-window fixture's manifest: a single direct `eslint` on the v9 line with a caret
/// range, so the upgrade is free to float it within v9 (an exact pin would be `held`). eslint's dense
/// 2024 release cadence (a minor every ~2 weeks) makes the project-default window and a stricter
/// per-package window admit *different* newest versions, which is the whole point of the test.
const PERPKG_PACKAGE_JSON: &str = indoc! {r#"
    {
      "name": "cooldown-pnpm-perpkg-fixture",
      "version": "0.1.0",
      "private": true,
      "dependencies": {
        "eslint": "^9.0.0"
      }
    }
"#};

/// The seed cutoff for the per-package fixture: old enough that the seeded `eslint` (9.0.0, published
/// 2024-04-05) sits *below* both the project-default and the stricter per-package target, so the
/// upgrade is a clear forward move under either window.
const PERPKG_SEED: &str = "2024-04-10T00:00:00Z";

/// The project-default resolution cutoff for the per-package fixture. eslint 9.5.0 (2024-06-14) is the
/// newest matured under this window, so a uniform run would land 9.5.0 — the version the stricter
/// per-package window must hold the package *below*.
const PERPKG_PROJECT_FREEZE: &str = "2024-07-01T00:00:00Z";

/// The stricter per-package cutoff for `eslint`. It is earlier than the project default, so eslint's
/// own window admits only up to 9.4.0 (2024-05-31) — strictly older than the 9.5.0 the project-default
/// window admits. Expressed in the config as an absolute per-package `freeze`, so the matured target
/// is deterministic regardless of when the test runs.
const PERPKG_STRICT_FREEZE: &str = "2024-06-05T00:00:00Z";

/// The eslint version the stricter per-package window admits (newest matured on or before
/// `PERPKG_STRICT_FREEZE`). The project-default window admits a *newer* one, so landing here proves the
/// per-package target — not the global-window-newest — is what the resolve pinned.
const PERPKG_STRICT_TARGET: &str = "9.4.0";

/// The eslint version the *project-default* window admits — strictly newer than the stricter
/// per-package target. The fix is correct only if the resolve does NOT overshoot onto this version.
const PERPKG_PROJECT_NEWEST: &str = "9.5.0";

/// A pnpm project with a `cooldown.toml` that sets the project-default window (a `freeze`) and gives
/// `eslint` a *stricter* per-package `freeze`. Both rules live in the same config layer, so the
/// eslint-specific selector beats the bare default by specificity — eslint resolves under its stricter
/// window while everything else uses the project default. (The project default is a config `freeze`,
/// not a CLI `--freeze`: a CLI flag is the highest-authority layer and would override the per-package
/// rule, which is exactly the overshoot this test guards against.)
fn perpkg_fixture() -> Fixture {
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write("package.json", PERPKG_PACKAGE_JSON);
    fixture.write(".npmrc", NPMRC);
    let config = indoc::formatdoc! {r#"
        freeze = "{PERPKG_PROJECT_FREEZE}"

        [package."eslint"]
        freeze = "{PERPKG_STRICT_FREEZE}"
    "#};
    fixture.write("cooldown.toml", &config);
    seed_lock(&fixture, PERPKG_SEED);
    fixture
}

#[test]
fn upgrade_honors_a_stricter_per_package_window() {
    skip_if_missing!("pnpm");
    let fixture = perpkg_fixture();

    // The upgrade re-resolves the whole graph, pinning each candidate to its own per-package target.
    // eslint's stricter window admits only 9.4.0, so it must land there — NOT the 9.5.0 the
    // project-default window would admit. A bare `--latest --config.minimumReleaseAge=<global>` resolve
    // (the old behavior) would overshoot eslint onto 9.5.0, leaving it in violation of its own window.
    let upgrade = fixture.cooldown_json(&["upgrade"]);
    assert!(
        upgrade.ok(),
        "upgrade should succeed: {}",
        fixture.cooldown(&["upgrade"]).stderr_str()
    );
    assert_pnpm_lock_current(&upgrade);

    let ChangeVersions { from, to } = upgrade
        .change_for("eslint")
        .expect("eslint should be in the report");
    assert_eq!(from, "9.0.0", "eslint started at the seeded 9.0.0");
    assert_eq!(
        to, PERPKG_STRICT_TARGET,
        "eslint must land at its stricter per-package target {PERPKG_STRICT_TARGET}, not the \
         project-default-window newest {PERPKG_PROJECT_NEWEST}"
    );

    // The committed lock pins exactly the per-package target — the resolve never overshot.
    let lock_pins = pnpm_lock_pins(&fixture.read_bytes("pnpm-lock.yaml"));
    assert_eq!(
        lock_pins.get("eslint").map(String::as_str),
        Some(PERPKG_STRICT_TARGET),
        "the lock must hold eslint at {PERPKG_STRICT_TARGET}"
    );

    // With eslint at its own target and every transitive within the project-default window, the graph
    // is cooldown-clean: `check` reports zero violations. (The old overshoot left eslint one minor
    // too fresh, which `check` would have flagged.)
    let check = fixture.cooldown_json(&["check"]);
    assert_eq!(
        check.summary_violations(),
        0,
        "check must report zero violations after the per-package-correct upgrade"
    );

    // A second upgrade is a fixed point: eslint is already at its target, nothing moves, and the lock
    // is byte-identical — no ping-pong between the per-package target and the global-window-newest.
    let lock_after_first = fixture.read_bytes("pnpm-lock.yaml");
    let second = fixture.cooldown_json(&["upgrade"]);
    assert_eq!(
        second.summary_applied(),
        0,
        "second upgrade must be a no-op (fixed point)"
    );
    assert_eq!(
        lock_after_first,
        fixture.read_bytes("pnpm-lock.yaml"),
        "the lock must be byte-identical across the two converged runs"
    );
}

/// A workspace whose dependency is declared in a member with YAML quoting, spaces, and filter
/// metacharacters in its path (`'app [literal]`), never the root `package.json`. The resolver must
/// select that importer explicitly; a root-only update leaves the candidate in place and makes
/// `outdated` report it falsely `blocked`.
const WORKSPACE_ROOT_PACKAGE_JSON: &str = indoc! {r#"
    {
      "name": "cooldown-pnpm-workspace-root",
      "version": "0.1.0",
      "private": true
    }
"#};

/// A workspace root that alone declares `eslint`, so cooldown must select the root importer without
/// running the update in unrelated members.
const WORKSPACE_ROOT_DEP_PACKAGE_JSON: &str = indoc! {r#"
    {
      "name": "cooldown-pnpm-workspace-root-dep",
      "version": "0.1.0",
      "private": true,
      "dependencies": {
        "eslint": "^9.0.0"
      }
    }
"#};

const WORKSPACE_YAML: &str = indoc! {r#"
    packages:
      - "pkgs/*"
"#};
const COMPLEX_MEMBER_WORKSPACE_YAML: &str = indoc! {r#"
    packages:
      - "*"
"#};

/// The member that actually declares `eslint`. Seeded on the old 9.0.0 line (a clear forward move to
/// the project-default-window newest), declared only here — not in the workspace root.
const WORKSPACE_MEMBER_PACKAGE_JSON: &str = indoc! {r#"
    {
      "name": "@cooldown/app",
      "version": "0.1.0",
      "dependencies": {
        "eslint": "^9.0.0"
      }
    }
"#};

/// An unrelated member held on the `vite` v4 line while v5 is available at the target cutoff. A
/// broad recursive update can force it across the declared range and make the lock inconsistent.
const WORKSPACE_UNRELATED_MEMBER_PACKAGE_JSON: &str = indoc! {r#"
    {
      "name": "@cooldown/unrelated",
      "version": "0.1.0",
      "private": true,
      "dependencies": {
        "vite": "^4.0.0"
      }
    }
"#};

fn workspace_member_fixture() -> Fixture {
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write("package.json", WORKSPACE_ROOT_PACKAGE_JSON);
    fixture.write("pnpm-workspace.yaml", COMPLEX_MEMBER_WORKSPACE_YAML);
    fixture.write("'app [literal]/package.json", WORKSPACE_MEMBER_PACKAGE_JSON);
    fixture.write(".npmrc", NPMRC);
    // Reuse the per-package fixture's eslint timeline: seed at 9.0.0, resolve at the project-default
    // freeze whose newest matured eslint is 9.5.0 — a forward move the upgrade must land.
    seed_lock(&fixture, PERPKG_SEED);
    fixture
}

fn workspace_root_dependency_fixture() -> Fixture {
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write("package.json", WORKSPACE_ROOT_DEP_PACKAGE_JSON);
    fixture.write("pnpm-workspace.yaml", WORKSPACE_YAML);
    fixture.write(
        "pkgs/unrelated/package.json",
        WORKSPACE_UNRELATED_MEMBER_PACKAGE_JSON,
    );
    fixture.write(".npmrc", NPMRC);
    seed_lock(&fixture, PERPKG_SEED);
    fixture
}

#[test]
fn upgrade_moves_a_root_declared_dependency_in_a_workspace() {
    skip_if_missing!("pnpm");
    let fixture = workspace_root_dependency_fixture();

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", PERPKG_PROJECT_FREEZE]);
    assert!(
        upgrade.ok(),
        "upgrade should succeed: {}",
        fixture
            .cooldown(&["upgrade", "--freeze", PERPKG_PROJECT_FREEZE])
            .stderr_str()
    );
    assert_pnpm_lock_current(&upgrade);

    // The adapter must select the root importer explicitly so a successful resolver invocation
    // cannot leave this root-only dependency unchanged.
    assert!(
        upgrade.applied_names().contains("eslint"),
        "root-declared eslint must be upgraded: applied={:?}, held={:?}",
        upgrade.applied_names(),
        upgrade.held_conflict_names()
    );
    let ChangeVersions { from, to } = upgrade
        .change_for("eslint")
        .expect("eslint should be in the report");
    assert_eq!(from, "9.0.0", "eslint started at the seeded 9.0.0");
    assert!(
        to.starts_with("9.") && to != "9.0.0",
        "root eslint must move forward within its major, got {to}"
    );

    // Reading the lock independently proves the reported application reached the root importer.
    let pins = pnpm_lock_pins(&fixture.read_bytes("pnpm-lock.yaml"));
    assert_eq!(
        pins.get("eslint").map(String::as_str),
        Some(to.as_str()),
        "the lock must hold the root's eslint at the reported target {to}"
    );
}

#[test]
fn upgrade_moves_a_member_declared_dependency() {
    skip_if_missing!("pnpm");
    let fixture = workspace_member_fixture();

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", PERPKG_PROJECT_FREEZE]);
    assert!(
        upgrade.ok(),
        "upgrade should succeed: {}",
        fixture
            .cooldown(&["upgrade", "--freeze", PERPKG_PROJECT_FREEZE])
            .stderr_str()
    );

    // eslint is declared only in the complex-path member, never the root. The location-filtered
    // resolve must reach the member and report the lock movement.
    assert!(
        upgrade.applied_names().contains("eslint"),
        "member-declared eslint must be upgraded: applied={:?}, held={:?}",
        upgrade.applied_names(),
        upgrade.held_conflict_names()
    );
    let ChangeVersions { from, to } = upgrade
        .change_for("eslint")
        .expect("eslint should be in the report");
    assert_eq!(from, "9.0.0", "eslint started at the seeded 9.0.0");
    assert!(
        to.starts_with("9.") && to != "9.0.0",
        "member eslint must move forward within its major, got {to}"
    );

    // The committed lock holds exactly the reported target — the resolve reached the member's pin.
    let pins = pnpm_lock_pins(&fixture.read_bytes("pnpm-lock.yaml"));
    assert_eq!(
        pins.get("eslint").map(String::as_str),
        Some(to.as_str()),
        "the lock must hold the member's eslint at the reported target {to}"
    );

    // The landed version is within the cooldown window (not an overshoot): `check` is clean.
    let check = fixture.cooldown_json(&["check", "--freeze", PERPKG_PROJECT_FREEZE]);
    assert_eq!(
        check.summary_violations(),
        0,
        "the member upgrade must leave the graph cooldown-clean"
    );

    // Converged: a second upgrade is a byte-stable no-op.
    let lock_after_first = fixture.read_bytes("pnpm-lock.yaml");
    let second = fixture.cooldown_json(&["upgrade", "--freeze", PERPKG_PROJECT_FREEZE]);
    assert_eq!(
        second.summary_applied(),
        0,
        "second upgrade must be a fixed point"
    );
    assert_eq!(
        lock_after_first,
        fixture.read_bytes("pnpm-lock.yaml"),
        "lock must be byte-identical across the two converged runs"
    );
}

#[test]
fn outdated_does_not_falsely_block_a_member_declared_dependency() {
    skip_if_missing!("pnpm");
    let fixture = workspace_member_fixture();

    let outdated = fixture.cooldown_json(&["outdated", "--freeze", PERPKG_PROJECT_FREEZE]);
    let adoptable = outdated.outdated_with_status("adoptable");
    let blocked = outdated.outdated_with_status("blocked");

    // Policy verification runs in a copied workspace. Its canonical root plus the portable location
    // selector must identify the same member on every platform, so eslint remains adoptable.
    assert!(
        adoptable.contains("eslint"),
        "member-declared eslint must be adoptable: adoptable={adoptable:?}, blocked={blocked:?}"
    );
    assert!(
        !blocked.contains("eslint"),
        "member-declared eslint must NOT be falsely blocked: blocked={blocked:?}"
    );
}

/// An application importer installing `chalk` beside a library importer that declares it only in
/// `peerDependencies`: pnpm auto-installs the peer and records it in the library's lock entry, so
/// both importers declare the name, but `pnpm update` has no install field to advance in the
/// library and leaves it behind.
const PEER_ONLY_APP_PACKAGE_JSON: &str = indoc! {r#"
    {
      "name": "@cooldown/app",
      "version": "0.1.0",
      "private": true,
      "dependencies": {
        "chalk": "^4.1.0"
      }
    }
"#};

const PEER_ONLY_LIB_PACKAGE_JSON: &str = indoc! {r#"
    {
      "name": "@cooldown/lib",
      "version": "0.1.0",
      "peerDependencies": {
        "chalk": "^4.1.0"
      }
    }
"#};

/// A seed between chalk 4.1.0 (2020-11) and 4.1.1 (2021-04), so both importers start on 4.1.0 and
/// the 4.1.2 (2021-07) matured under [`FREEZE`] is a forward move the shared range admits.
const PEER_ONLY_SEED: &str = "2021-01-01T00:00:00Z";

fn peer_only_fixture() -> Fixture {
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write("package.json", WORKSPACE_ROOT_PACKAGE_JSON);
    fixture.write("pnpm-workspace.yaml", WORKSPACE_YAML);
    fixture.write("pkgs/app/package.json", PEER_ONLY_APP_PACKAGE_JSON);
    fixture.write("pkgs/lib/package.json", PEER_ONLY_LIB_PACKAGE_JSON);
    fixture.write(".npmrc", NPMRC);
    seed_lock(&fixture, PEER_ONLY_SEED);
    fixture
}

/// The joint pin lands in the application and leaves the peer-only library behind — a partial
/// landing the adapter rolls back. The row must name the structural cause and its remedy, not only
/// the importer: `--rewrite` is inert here (the range already admits the target), so without the
/// sentence the row is a dead end.
#[test]
fn upgrade_names_a_peer_only_declaration_behind_a_partial_landing() {
    skip_if_missing!("pnpm");
    let fixture = peer_only_fixture();
    let lock_before = fixture.read_bytes("pnpm-lock.yaml");
    assert_eq!(
        pnpm_lock_pins(&lock_before)
            .get("chalk")
            .map(String::as_str),
        Some("4.1.0"),
        "the seed holds both importers on chalk 4.1.0"
    );

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(
        upgrade.ok(),
        "upgrade should succeed: {}",
        fixture
            .cooldown(&["upgrade", "--freeze", FREEZE])
            .stderr_str()
    );
    let reasons = upgrade.skipped_reasons_for("chalk");
    assert!(
        reasons.contains("resolver_conflict"),
        "the partial landing is rolled back as a resolver conflict, got {reasons:?}"
    );
    let detail = upgrade
        .skip_detail_for("chalk")
        .expect("the rollback explains itself");
    assert!(
        detail.contains("left @cooldown/lib at 4.1.0"),
        "the importer left behind is named: {detail}"
    );
    assert!(
        detail.contains(
            "@cooldown/lib declares chalk only in `peerDependencies`, which `pnpm update` cannot advance; declare it in `devDependencies` as well to let it move"
        ),
        "the cause and the remedy are named: {detail}"
    );
    assert_eq!(
        lock_before,
        fixture.read_bytes("pnpm-lock.yaml"),
        "the rollback restores the lock byte for byte"
    );
}

/// A root importer pinning `chalk` exactly beside `log-symbols`, whose next major (6.0.0) requires
/// the chalk v5 line: upgrading `log-symbols` gives the graph a second `chalk` below the importer's
/// view — the copy `single-copy` exists to refuse.
const SINGLE_COPY_PACKAGE_JSON: &str = indoc! {r#"
    {
      "name": "cooldown-pnpm-single-copy-fixture",
      "version": "0.1.0",
      "private": true,
      "dependencies": {
        "chalk": "4.1.2",
        "log-symbols": "^4.1.0"
      }
    }
"#};

const SINGLE_COPY_CONFIG: &str = indoc! {r#"
    [tool.pnpm]
    single-copy = ["chalk"]
"#};

fn single_copy_fixture(config: Option<&str>) -> Fixture {
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write("package.json", SINGLE_COPY_PACKAGE_JSON);
    fixture.write(".npmrc", NPMRC);
    if let Some(config) = config {
        fixture.write("cooldown.toml", config);
    }
    seed_lock(&fixture, FREEZE);
    fixture
}

/// The `chalk@<version>` keys of the lock's `packages:` section, in lock order — one per resolved
/// copy (the `snapshots:` section repeats each key per peer context and is skipped).
fn chalk_package_keys(lock: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(lock);
    let packages = text
        .split("\npackages:\n")
        .nth(1)
        .map(|rest| rest.split("\nsnapshots:\n").next().unwrap_or(rest))
        .unwrap_or_default();
    packages
        .lines()
        .filter_map(|line| line.strip_prefix("  chalk@"))
        .filter_map(|rest| rest.strip_suffix(':'))
        .map(|version| format!("chalk@{version}"))
        .collect()
}

/// `[tool.pnpm] single-copy` turns the second copy into a refusal: the candidate whose landing
/// added it is held with the copy and its requirer named, and the lock is restored — byte for
/// byte, since nothing else in the batch lands.
#[test]
fn single_copy_refuses_a_second_copy_and_restores_the_lock() {
    skip_if_missing!("pnpm");
    for (config, flag, gate) in [
        (Some(SINGLE_COPY_CONFIG), None, "`[tool.pnpm] single-copy`"),
        (
            None,
            Some("--fail-on-new-duplicate"),
            "`--fail-on-new-duplicate`",
        ),
    ] {
        let fixture = single_copy_fixture(config);
        let lock_before = fixture.read_bytes("pnpm-lock.yaml");
        assert_eq!(
            chalk_package_keys(&lock_before),
            vec!["chalk@4.1.2"],
            "the seed holds one chalk copy"
        );
        let mut args = vec!["upgrade", "--major", "--freeze", FREEZE];
        args.extend(flag);

        let upgrade = fixture.cooldown_json(&args);
        assert!(
            upgrade.ok(),
            "upgrade should succeed: {}",
            fixture.cooldown(&args).stderr_str()
        );
        assert!(
            !upgrade.applied_names().contains("log-symbols"),
            "the candidate that adds the copy must not land: applied={:?}",
            upgrade.applied_names()
        );
        let reasons = upgrade.skipped_reasons_for("log-symbols");
        assert!(
            reasons.contains("resolver_conflict"),
            "gate {gate}: the refusal is a held row, got {reasons:?}"
        );
        let detail = upgrade
            .skip_detail_for("log-symbols")
            .expect("the refusal explains itself");
        assert!(
            detail.contains("second copy of chalk") && detail.contains(gate),
            "the copy and the option responsible are named: {detail}"
        );
        assert!(
            detail.contains("; 5.") && detail.contains(" required by log-symbols@6."),
            "the requirer is named: {detail}"
        );
        assert!(
            !upgrade.warning_kinds().contains("duplicate_copy"),
            "a refused copy is not also reported as committed: {:?}",
            upgrade.warning_messages()
        );
        assert_eq!(
            lock_before,
            fixture.read_bytes("pnpm-lock.yaml"),
            "gate {gate}: the refused settlement is restored byte for byte"
        );

        // `outdated` predicts the refusal: the row is blocked and carries the same reason.
        if config.is_some() {
            let outdated = fixture.cooldown_json(&["outdated", "--major", "--freeze", FREEZE]);
            assert!(
                outdated
                    .outdated_with_status("blocked")
                    .contains("log-symbols"),
                "outdated must predict the refusal, got adoptable={:?}",
                outdated.outdated_with_status("adoptable")
            );
            let reason = outdated
                .item_field_str("log-symbols", "blockedReason")
                .expect("the blocked row carries its reason");
            assert!(
                reason.contains("second copy of chalk") && reason.contains(gate),
                "{reason}"
            );
            assert_eq!(
                lock_before,
                fixture.read_bytes("pnpm-lock.yaml"),
                "outdated never writes the lock"
            );
        }
    }
}

/// Without a gate the second copy is the resolver's legitimate answer to `log-symbols`' range: it
/// is committed and reported as a `duplicate_copy` warning that names the requirer, so the reader
/// need not grep the `snapshots:` section for it.
#[test]
fn a_second_copy_is_committed_with_a_warning_naming_its_requirer() {
    skip_if_missing!("pnpm");
    let fixture = single_copy_fixture(None);

    let upgrade = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert!(
        upgrade.ok(),
        "upgrade should succeed: {}",
        fixture
            .cooldown(&["upgrade", "--major", "--freeze", FREEZE])
            .stderr_str()
    );
    assert!(
        upgrade.applied_names().contains("log-symbols"),
        "log-symbols lands: applied={:?}, held={:?}",
        upgrade.applied_names(),
        upgrade.held_conflict_names()
    );
    let keys = chalk_package_keys(&fixture.read_bytes("pnpm-lock.yaml"));
    assert!(
        keys.len() == 2
            && keys.contains(&"chalk@4.1.2".to_string())
            && keys.iter().any(|key| key.starts_with("chalk@5.")),
        "the lock gained a chalk v5 copy beside the pinned v4: {keys:?}"
    );
    assert!(
        upgrade.warning_kinds().contains("duplicate_copy"),
        "the second copy is reported under its own kind: {:?}",
        upgrade.warning_kinds()
    );
    assert!(
        upgrade.warning_messages().iter().any(|message| {
            message.starts_with("chalk resolved at one version (4.1.2)")
                && message.contains("; 5.")
                && message.contains(" required by log-symbols@6.")
        }),
        "the warning names the copy and its requirer: {:?}",
        upgrade.warning_messages()
    );
}

/// Two members that declare the SAME dependency at DIFFERENT majors. pnpm keeps both lines (like
/// cargo, unlike uv's single flat environment), so the whole-graph resolve must preserve them:
/// exact-pinning one target across the workspace would collapse every other copy onto it.
const MULTI_VERSION_A_PACKAGE_JSON: &str = indoc! {r#"
    {
      "name": "@cooldown/app-v4",
      "version": "0.1.0",
      "dependencies": {
        "chalk": "^4.1.0"
      }
    }
"#};

const MULTI_VERSION_B_PACKAGE_JSON: &str = indoc! {r#"
    {
      "name": "@cooldown/app-v5",
      "version": "0.1.0",
      "dependencies": {
        "chalk": "^5.0.0"
      }
    }
"#};

/// An early seed so the chalk v5 line has a clear within-window forward move (the v4 line is already at
/// its final 4.1.2). Both majors are present in the seed lock.
const MULTI_VERSION_SEED: &str = "2022-06-01T00:00:00Z";

fn multi_version_fixture() -> Fixture {
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write("package.json", WORKSPACE_ROOT_PACKAGE_JSON);
    fixture.write("pnpm-workspace.yaml", WORKSPACE_YAML);
    fixture.write("pkgs/a/package.json", MULTI_VERSION_A_PACKAGE_JSON);
    fixture.write("pkgs/b/package.json", MULTI_VERSION_B_PACKAGE_JSON);
    fixture.write(".npmrc", NPMRC);
    seed_lock(&fixture, MULTI_VERSION_SEED);
    fixture
}

/// Whether the lock holds at least one `chalk` package key on the given major line (`"4."`/`"5."`).
fn lock_has_chalk_major(lock: &[u8], major_prefix: &str) -> bool {
    String::from_utf8_lossy(lock).lines().any(|line| {
        line.trim_start()
            .starts_with(&format!("chalk@{major_prefix}"))
    })
}

#[test]
fn upgrade_preserves_distinct_versions_across_members() {
    skip_if_missing!("pnpm");
    let fixture = multi_version_fixture();

    // Sanity: the seed holds both major lines.
    let seed_lock = fixture.read_bytes("pnpm-lock.yaml");
    assert!(
        lock_has_chalk_major(&seed_lock, "4."),
        "seed must hold a chalk v4 line"
    );
    assert!(
        lock_has_chalk_major(&seed_lock, "5."),
        "seed must hold a chalk v5 line"
    );

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(
        upgrade.ok(),
        "upgrade should succeed: {}",
        fixture
            .cooldown(&["upgrade", "--freeze", FREEZE])
            .stderr_str()
    );

    // BOTH lines must survive: the v4 importer keeps a chalk v4, the v5 importer a chalk v5. The
    // pre-fix exact-pin (`pnpm update chalk@<a> chalk@<b> --no-save`) collapsed every copy onto a
    // single target, erasing one line.
    let after = fixture.read_bytes("pnpm-lock.yaml");
    assert!(
        lock_has_chalk_major(&after, "4."),
        "chalk v4 line must survive the upgrade"
    );
    assert!(
        lock_has_chalk_major(&after, "5."),
        "chalk v5 line must survive the upgrade"
    );
}

/// Seeds the chalk v4 line before chalk 5.0.0 was published, so every importer, the open `>=`
/// range included, resolves the single 4.1.2 copy.
const CARET_SPELLING_SEED: &str = "2021-10-01T00:00:00Z";

/// Three members declare `chalk` on one resolved line under different spellings: two carets
/// whose implicit ceilings exclude chalk 5, and an open range that admits it.
fn caret_spelling_fixture() -> Fixture {
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write("package.json", WORKSPACE_ROOT_PACKAGE_JSON);
    fixture.write("pnpm-workspace.yaml", WORKSPACE_YAML);
    fixture.write(
        "pkgs/a/package.json",
        indoc::indoc! {r#"
            {
              "name": "@cooldown/caret-new",
              "version": "0.1.0",
              "dependencies": { "chalk": "^4.1.0", "ms": "^2.1.0" }
            }
        "#},
    );
    fixture.write(
        "pkgs/b/package.json",
        indoc::indoc! {r#"
            {
              "name": "@cooldown/caret-old",
              "version": "0.1.0",
              "dependencies": { "chalk": "^4.0.0" }
            }
        "#},
    );
    fixture.write(
        "pkgs/c/package.json",
        indoc::indoc! {r#"
            {
              "name": "@cooldown/open",
              "version": "0.1.0",
              "dependencies": { "chalk": ">=4.0.0" }
            }
        "#},
    );
    fixture.write(".npmrc", NPMRC);
    seed_lock(&fixture, CARET_SPELLING_SEED);
    fixture
}

fn chalk_range(fixture: &Fixture, member: &str) -> String {
    let manifest: serde_json::Value =
        serde_json::from_slice(&fixture.read_bytes(&format!("pkgs/{member}/package.json")))
            .expect("member manifest parses");
    manifest
        .get("dependencies")
        .and_then(|dependencies| dependencies.get("chalk"))
        .and_then(serde_json::Value::as_str)
        .expect("chalk is declared")
        .to_string()
}

/// `--major` without `--rewrite` lands a cross-major target across differently spelled carets as
/// it would under one shared range: one chalk 5 line in every member, each caret widened to the
/// target, and the declarations that needed no widen left byte-identical.
#[test]
fn upgrade_major_converges_differently_spelled_carets_without_rewrite() {
    skip_if_missing!("pnpm");
    let fixture = caret_spelling_fixture();
    let seed = fixture.read_bytes("pnpm-lock.yaml");
    assert!(lock_has_chalk_major(&seed, "4.") && !lock_has_chalk_major(&seed, "5."));
    let open_manifest = fixture.read_bytes("pkgs/c/package.json");

    // `outdated` calls the move adoptable rather than blocked, agreeing with the upgrade below.
    let outdated = fixture.cooldown_json(&["outdated", "--major", "--freeze", FREEZE]);
    assert!(
        outdated.outdated_with_status("adoptable").contains("chalk"),
        "{outdated:#?}"
    );
    assert!(!outdated.outdated_with_status("blocked").contains("chalk"));

    let upgrade = fixture.cooldown_json(&[
        "upgrade",
        "--major",
        "--package",
        "chalk",
        "--freeze",
        FREEZE,
    ]);
    assert!(upgrade.ok(), "{upgrade:#?}");
    assert_eq!(
        upgrade.applied_names(),
        std::collections::BTreeSet::from(["chalk".to_string()]),
        "{upgrade:#?}"
    );

    let after = fixture.read_bytes("pnpm-lock.yaml");
    assert!(lock_has_chalk_major(&after, "5.") && !lock_has_chalk_major(&after, "4."));
    let target = pnpm_lock_pins(&after)
        .get("chalk")
        .cloned()
        .expect("chalk is locked");
    assert_eq!(chalk_range(&fixture, "a"), format!("^{target}"));
    assert_eq!(chalk_range(&fixture, "b"), format!("^{target}"));
    assert_eq!(fixture.read_bytes("pkgs/c/package.json"), open_manifest);
    let member_a: serde_json::Value =
        serde_json::from_slice(&fixture.read_bytes("pkgs/a/package.json")).expect("parses");
    assert_eq!(
        member_a
            .get("dependencies")
            .and_then(|dependencies| dependencies.get("ms")),
        Some(&serde_json::Value::from("^2.1.0")),
        "a sibling stays as written"
    );

    // A converged workspace re-applies to a byte-stable lock.
    let again = fixture.cooldown_json(&[
        "upgrade",
        "--major",
        "--package",
        "chalk",
        "--freeze",
        FREEZE,
    ]);
    assert!(again.ok(), "{again:#?}");
    assert_eq!(again.summary_applied(), 0, "{again:#?}");
    assert_eq!(fixture.read_bytes("pnpm-lock.yaml"), after);
}

/// An explicit `<5` bound in one member caps the `--major` target at planning, so the caret beside
/// it is never widened past the bound.
#[test]
fn upgrade_major_respects_an_explicit_bound_beside_a_caret() {
    skip_if_missing!("pnpm");
    let fixture = caret_spelling_fixture();
    fixture.write(
        "pkgs/c/package.json",
        indoc::indoc! {r#"
            {
              "name": "@cooldown/open",
              "version": "0.1.0",
              "dependencies": { "chalk": ">=4.0.0 <5" }
            }
        "#},
    );
    seed_lock(&fixture, CARET_SPELLING_SEED);
    let seed = fixture.read_bytes("pnpm-lock.yaml");

    let upgrade = fixture.cooldown_json(&[
        "upgrade",
        "--major",
        "--package",
        "chalk",
        "--freeze",
        FREEZE,
    ]);
    assert!(upgrade.ok(), "{upgrade:#?}");
    assert_eq!(upgrade.summary_applied(), 0, "{upgrade:#?}");
    // The planner holds the cross-major target at the bound; the split hold never sees it.
    let reasons = upgrade.skipped_reasons_for("chalk");
    assert!(reasons.contains("declared_bound_held"), "{upgrade:#?}");
    assert!(!reasons.contains("multi_version_held"), "{upgrade:#?}");
    assert_eq!(fixture.read_bytes("pnpm-lock.yaml"), seed);
    assert_eq!(chalk_range(&fixture, "a"), "^4.1.0");
    assert_eq!(chalk_range(&fixture, "b"), "^4.0.0");
}

/// One workspace member declaring `chalk` at a caret in `dependencies` and at `second` in
/// `devDependencies`, seeded under `seed`.
/// pnpm resolves and records only the `dependencies` declaration, so the lock alone shows a plain
/// caret.
fn two_field_fixture(second: &str, seed: &str) -> Fixture {
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write("package.json", WORKSPACE_ROOT_PACKAGE_JSON);
    fixture.write("pnpm-workspace.yaml", WORKSPACE_YAML);
    fixture.write(
        "pkgs/a/package.json",
        &indoc::formatdoc! {r#"
            {{
              "name": "@cooldown/two-fields",
              "version": "0.1.0",
              "dependencies": {{ "chalk": "^4.1.0" }},
              "devDependencies": {{ "chalk": "{second}" }}
            }}
        "#},
    );
    fixture.write(".npmrc", NPMRC);
    seed_lock(&fixture, seed);
    fixture
}

fn member_chalk_range(fixture: &Fixture, field: &str) -> String {
    let manifest: serde_json::Value =
        serde_json::from_slice(&fixture.read_bytes("pkgs/a/package.json"))
            .expect("member manifest parses");
    manifest
        .get(field)
        .and_then(|section| section.get("chalk"))
        .and_then(serde_json::Value::as_str)
        .expect("chalk is declared")
        .to_string()
}

/// An explicit `<5` bound in `devDependencies` caps the `--major` target at planning although the
/// caret in `dependencies` of the same manifest, the one pnpm records, would take the widen.
#[test]
fn upgrade_major_respects_an_explicit_bound_in_a_second_install_field() {
    skip_if_missing!("pnpm");
    let fixture = two_field_fixture(">=4.0.0 <5", CARET_SPELLING_SEED);
    let seed = fixture.read_bytes("pnpm-lock.yaml");
    let manifest = fixture.read_bytes("pkgs/a/package.json");
    assert!(lock_has_chalk_major(&seed, "4.") && !lock_has_chalk_major(&seed, "5."));

    let upgrade = fixture.cooldown_json(&[
        "upgrade",
        "--major",
        "--package",
        "chalk",
        "--freeze",
        FREEZE,
    ]);

    assert!(upgrade.ok(), "{upgrade:#?}");
    assert_eq!(upgrade.summary_applied(), 0, "{upgrade:#?}");
    assert!(
        upgrade
            .skipped_reasons_for("chalk")
            .contains("declared_bound_held"),
        "{upgrade:#?}"
    );
    assert_eq!(fixture.read_bytes("pnpm-lock.yaml"), seed);
    assert_eq!(fixture.read_bytes("pkgs/a/package.json"), manifest);
}

/// Before chalk 4.1.1, so the seed resolves chalk 4.1.0 and an in-line 4.1.2 target is matured
/// under [`FREEZE`].
const HIDDEN_PIN_SEED: &str = "2021-01-01T00:00:00Z";

/// An exact pin in `devDependencies` holds an in-line move the recorded caret admits, naming the
/// pin, while `--rewrite`, planned through the real planner, rewrites the pin and lands it.
#[test]
fn upgrade_holds_a_hidden_exact_pin_until_rewrite() {
    skip_if_missing!("pnpm");
    assert_hidden_pin_holds_until_rewrite("4.1.0", "");
}

/// A spaced `= v` pin is held up front like a bare one, rather than widened to a caret and refused
/// after the resolve, and `--rewrite` keeps it an `=` equality.
#[test]
fn upgrade_holds_a_spaced_hidden_exact_pin_until_rewrite() {
    skip_if_missing!("pnpm");
    assert_hidden_pin_holds_until_rewrite("= v4.1.0", "=");
}

/// Runs the hidden-pin upgrade against a `devDependencies` pin spelled `pin` of chalk 4.1.0,
/// expecting the authorized rewrite to write `rewritten` before the target, and a second run to
/// change nothing.
fn assert_hidden_pin_holds_until_rewrite(pin: &str, rewritten: &str) {
    let fixture = two_field_fixture(pin, HIDDEN_PIN_SEED);
    let seed = fixture.read_bytes("pnpm-lock.yaml");
    let manifest = fixture.read_bytes("pkgs/a/package.json");
    assert_eq!(
        pnpm_lock_pins(&seed).get("chalk").map(String::as_str),
        Some("4.1.0")
    );

    let held = fixture.cooldown_json(&["upgrade", "--package", "chalk", "--freeze", FREEZE]);
    assert!(held.ok(), "{held:#?}");
    assert_eq!(held.summary_applied(), 0, "{held:#?}");
    assert!(
        held.skipped_reasons_for("chalk").contains("pin_held"),
        "{held:#?}"
    );
    let detail = held.skip_detail_for("chalk").unwrap_or_default();
    assert!(
        detail.contains(&format!("the exact pin {pin} excludes")),
        "{detail}"
    );
    assert!(detail.contains("--rewrite"), "{detail}");
    assert_eq!(fixture.read_bytes("pnpm-lock.yaml"), seed);
    assert_eq!(fixture.read_bytes("pkgs/a/package.json"), manifest);

    let rewritten_run = fixture.cooldown_json(&[
        "upgrade",
        "--rewrite",
        "--package",
        "chalk",
        "--freeze",
        FREEZE,
    ]);
    assert!(rewritten_run.ok(), "{rewritten_run:#?}");
    assert_eq!(
        rewritten_run.applied_names(),
        std::collections::BTreeSet::from(["chalk".to_string()]),
        "{rewritten_run:#?}"
    );
    let target = pnpm_lock_pins(&fixture.read_bytes("pnpm-lock.yaml"))
        .get("chalk")
        .cloned()
        .expect("chalk is locked");
    assert_ne!(target, "4.1.0");
    assert_eq!(
        member_chalk_range(&fixture, "devDependencies"),
        format!("{rewritten}{target}")
    );
    assert_eq!(
        member_chalk_range(&fixture, "dependencies"),
        format!("^{target}")
    );

    // Convergence: neither a plain run nor the authorized rewrite moves the rewritten pin again.
    let lock_after = fixture.read_bytes("pnpm-lock.yaml");
    let manifest_after = fixture.read_bytes("pkgs/a/package.json");
    for args in [
        &["upgrade", "--package", "chalk", "--freeze", FREEZE][..],
        &[
            "upgrade",
            "--rewrite",
            "--package",
            "chalk",
            "--freeze",
            FREEZE,
        ][..],
    ] {
        let second = fixture.cooldown_json(args);
        assert!(second.ok(), "{args:?}: {second:#?}");
        assert_eq!(second.summary_applied(), 0, "{args:?}: {second:#?}");
        assert_eq!(fixture.read_bytes("pnpm-lock.yaml"), lock_after, "{args:?}");
        assert_eq!(
            fixture.read_bytes("pkgs/a/package.json"),
            manifest_after,
            "{args:?}"
        );
    }
}

/// A cutoff after chalk 4.1.1 and before 4.1.2, so a 4.1.2 seed is too fresh and 4.1.1 is the
/// matured downgrade.
const HIDDEN_PIN_FIX_FREEZE: &str = "2021-06-01T00:00:00Z";

/// A plain `fix` holds a downgrade off a too-fresh exact pin in `devDependencies`, naming
/// `--downgrade-pinned`, and fails under `--strict`; `--downgrade-pinned` then rewrites the pin,
/// lands the downgrade, and passes.
#[test]
fn fix_downgrades_a_hidden_exact_pin_only_with_downgrade_pinned() {
    skip_if_missing!("pnpm");
    assert_hidden_pin_downgrades_only_with_downgrade_pinned("4.1.2", "");
}

/// A `v`-prefixed pin is held and downgraded like a bare one, and `--downgrade-pinned` rewrites it
/// to the bare matured version.
#[test]
fn fix_downgrades_a_v_prefixed_hidden_exact_pin_only_with_downgrade_pinned() {
    skip_if_missing!("pnpm");
    assert_hidden_pin_downgrades_only_with_downgrade_pinned("v4.1.2", "");
}

/// Runs the hidden-pin `fix` against a too-fresh `devDependencies` pin spelled `pin` of chalk
/// 4.1.2, expecting `--downgrade-pinned` to write `rewritten` before the matured version, and a
/// second strict run to pass without changes.
fn assert_hidden_pin_downgrades_only_with_downgrade_pinned(pin: &str, rewritten: &str) {
    let fixture = two_field_fixture(pin, CARET_SPELLING_SEED);
    let seed = fixture.read_bytes("pnpm-lock.yaml");
    let manifest = fixture.read_bytes("pkgs/a/package.json");
    assert_eq!(
        pnpm_lock_pins(&seed).get("chalk").map(String::as_str),
        Some("4.1.2")
    );

    // The held downgrade leaves the violation in place, so a strict `fix` fails.
    let held = fixture.cooldown_json(&["fix", "--strict", "--freeze", HIDDEN_PIN_FIX_FREEZE]);
    assert!(!held.ok(), "{held:#?}");
    assert_eq!(held.summary_applied(), 0, "{held:#?}");
    assert!(
        held.skipped_reasons_for("chalk").contains("pin_held"),
        "{held:#?}"
    );
    let detail = held.skip_detail_for("chalk").unwrap_or_default();
    assert!(
        detail.contains(&format!("the exact pin {pin} excludes 4.1.1")),
        "{held:#?}"
    );
    assert!(detail.contains("--downgrade-pinned"), "{detail}");
    assert!(!detail.contains("--rewrite"), "{detail}");
    assert_eq!(fixture.read_bytes("pnpm-lock.yaml"), seed);
    assert_eq!(fixture.read_bytes("pkgs/a/package.json"), manifest);

    let fixed = fixture.cooldown_json(&[
        "fix",
        "--strict",
        "--downgrade-pinned",
        "--freeze",
        HIDDEN_PIN_FIX_FREEZE,
    ]);
    assert!(fixed.ok(), "{fixed:#?}");
    assert_eq!(
        pnpm_lock_pins(&fixture.read_bytes("pnpm-lock.yaml"))
            .get("chalk")
            .map(String::as_str),
        Some("4.1.1"),
        "{fixed:#?}"
    );
    assert_eq!(
        member_chalk_range(&fixture, "devDependencies"),
        format!("{rewritten}4.1.1")
    );
    assert_eq!(member_chalk_range(&fixture, "dependencies"), "^4.1.0");

    // Convergence: the downgraded pin passes a second strict run untouched, with or without the
    // authority that rewrote it.
    let lock_after = fixture.read_bytes("pnpm-lock.yaml");
    let manifest_after = fixture.read_bytes("pkgs/a/package.json");
    for args in [
        &["fix", "--strict", "--freeze", HIDDEN_PIN_FIX_FREEZE][..],
        &[
            "fix",
            "--strict",
            "--downgrade-pinned",
            "--freeze",
            HIDDEN_PIN_FIX_FREEZE,
        ][..],
    ] {
        let second = fixture.cooldown_json(args);
        assert!(second.ok(), "{args:?}: {second:#?}");
        assert_eq!(second.summary_applied(), 0, "{args:?}: {second:#?}");
        assert_eq!(fixture.read_bytes("pnpm-lock.yaml"), lock_after, "{args:?}");
        assert_eq!(
            fixture.read_bytes("pkgs/a/package.json"),
            manifest_after,
            "{args:?}"
        );
    }
}

/// The version importer `importer` of `lock` resolves `name` to, as its `version:` line records
/// it.
fn importer_version(lock: &[u8], importer: &str, name: &str) -> Option<String> {
    let text = String::from_utf8_lossy(lock);
    let mut lines = text
        .lines()
        .skip_while(|line| *line != format!("  {importer}:"))
        .skip(1)
        .take_while(|line| line.is_empty() || line.starts_with("    "));
    lines.find(|line| line.trim() == format!("{name}:"))?;
    lines
        .find_map(|line| line.trim().strip_prefix("version: "))
        .map(str::to_string)
}

/// The excluded member of [`excluded_pin_fixture`]: `chalk` pinned exactly in `devDependencies`
/// beside the caret pnpm records.
const EXCLUDED_PINNED_PACKAGE_JSON: &str = indoc::indoc! {r#"
    {
      "name": "@cooldown/pinned",
      "version": "0.1.0",
      "dependencies": { "chalk": "^4.1.0" },
      "devDependencies": { "chalk": "4.1.0" }
    }
"#};

/// An excluded member that declares `chalk` only at the caret the managed member shares, so
/// nothing but its range constrains its copy.
#[cfg(unix)]
const EXCLUDED_RANGE_PACKAGE_JSON: &str = indoc::indoc! {r#"
    {
      "name": "@cooldown/ranged",
      "version": "0.1.0",
      "dependencies": { "chalk": "^4.1.0" }
    }
"#};

/// A workspace whose excluded member `pkgs/a` has `excluded_manifest`, while the managed member
/// `pkgs/b` declares `chalk` and `ansi-regex` at carets with matured in-range moves.
/// Both members start on `chalk@4.1.0`, and every locked version predates [`FREEZE`], so pnpm's
/// native age gate admits the starting lock.
fn excluded_member_fixture(excluded_manifest: &str) -> Fixture {
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write("package.json", WORKSPACE_ROOT_PACKAGE_JSON);
    fixture.write("pnpm-workspace.yaml", WORKSPACE_YAML);
    fixture.write(".npmrc", NPMRC);
    fixture.write("pkgs/a/package.json", excluded_manifest);
    fixture.write(
        "pkgs/b/package.json",
        &excluded_fixture_managed_manifest(""),
    );
    seed_lock(&fixture, HIDDEN_PIN_SEED);
    fixture
}

/// The managed member of [`excluded_member_fixture`], with `extra` appended to its dependencies.
fn excluded_fixture_managed_manifest(extra: &str) -> String {
    indoc::formatdoc! {r#"
        {{
          "name": "@cooldown/managed",
          "version": "0.1.0",
          "dependencies": {{ "chalk": "^4.1.0", "ansi-regex": "^5.0.0"{extra} }}
        }}
    "#}
}

/// Adds a TypeScript published after [`FREEZE`] to the managed member of
/// [`excluded_member_fixture`] and locks it, so pnpm's native age gate refuses the windowed update
/// and cooldown repairs through workspace-wide overrides.
fn lock_a_fresh_typescript(fixture: &Fixture) -> eyre::Result<()> {
    fixture.write(
        "pkgs/b/package.json",
        &excluded_fixture_managed_manifest(r#", "typescript": "^5.0.0""#),
    );
    let seed_minutes = minimum_release_age_minutes(FREEZE_LATER).to_string();
    fixture
        .run_tool_traced(
            "lock a too-fresh TypeScript",
            "pnpm",
            &[
                "install",
                "--lockfile-only",
                &format!("--config.minimumReleaseAge={seed_minutes}"),
            ],
            &[],
        )?
        .require_success()?;
    Ok(())
}

/// A workspace whose excluded member `pkgs/a` pins `chalk` exactly in `devDependencies` beside the
/// caret pnpm records, while the managed member `pkgs/b` declares `chalk` and `ansi-regex` at
/// carets with matured in-range moves.
/// `pkgs/b` also locks a TypeScript published after [`FREEZE`], so the windowed update refuses
/// the starting lock and cooldown repairs through workspace-wide overrides, which reach every
/// importer's `chalk`, the excluded pin's included.
fn excluded_pin_fixture() -> eyre::Result<Fixture> {
    let fixture = excluded_member_fixture(EXCLUDED_PINNED_PACKAGE_JSON);
    lock_a_fresh_typescript(&fixture)?;
    Ok(fixture)
}

/// A resolve that moves an excluded member's manifest-only exact pin is refused, though no planned
/// change names that member and pnpm records only its caret: the recovery holds the candidate
/// whose resolve moved it, naming the pin, and lands the unrelated sibling with the pin kept.
#[test]
fn upgrade_refuses_a_resolve_that_moves_an_excluded_members_exact_pin() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let fixture = excluded_pin_fixture()?;
    let seed = fixture.read_bytes("pnpm-lock.yaml");
    let pinned_manifest = fixture.read_bytes("pkgs/a/package.json");
    assert_eq!(
        importer_version(&seed, "pkgs/a", "chalk").as_deref(),
        Some("4.1.0")
    );
    assert_eq!(
        importer_version(&seed, "pkgs/b", "chalk").as_deref(),
        Some("4.1.0")
    );

    let upgrade = fixture.cooldown_json_traced(
        "upgrade beside the excluded pin",
        &[
            "upgrade",
            "--exclude-folders",
            "pkgs/a",
            "--package",
            "chalk",
            "--package",
            "ansi-regex",
            "--freeze",
            FREEZE,
        ],
    )?;

    assert!(upgrade.ok(), "{upgrade:#?}");
    assert_eq!(
        upgrade.applied_names(),
        std::collections::BTreeSet::from(["ansi-regex".to_string()]),
        "{upgrade:#?}"
    );
    assert!(
        upgrade
            .skipped_reasons_for("chalk")
            .contains("resolver_conflict"),
        "{upgrade:#?}"
    );
    let detail = upgrade.skip_detail_for("chalk").unwrap_or_default();
    assert!(
        detail.contains(
            "chalk resolves to 4.1.2 for pkgs/a/package.json, whose devDependencies pins 4.1.0"
        ),
        "{detail}"
    );
    let settled = fixture.read_bytes("pnpm-lock.yaml");
    assert_eq!(
        importer_version(&settled, "pkgs/a", "chalk").as_deref(),
        Some("4.1.0"),
        "the excluded pin keeps its copy"
    );
    assert_ne!(
        importer_version(&settled, "pkgs/b", "ansi-regex").as_deref(),
        Some("5.0.0"),
        "the unrelated sibling lands"
    );
    assert_eq!(fixture.read_bytes("pkgs/a/package.json"), pinned_manifest);
    Ok(())
}

/// A logging `pnpm` for `COOLDOWN_PNPM`: it records each invocation cooldown makes, then runs the
/// real pnpm with the same arguments and hands back its output and exit code.
///
/// The record is what proves which path moved a copy: a final lock looks the same whether the
/// filtered update or the override repair produced it.
/// A pnpm killed by a signal comes back as the shell's numeric exit code (128 plus the signal), so
/// the wrapper is no evidence for how cooldown classifies a terminated tool.
#[cfg(unix)]
struct LoggedPnpm {
    dir: tempfile::TempDir,
}

/// One pnpm invocation as [`LoggedPnpm`] recorded it.
#[cfg(unix)]
#[derive(Debug)]
struct Invocation {
    args: String,
    /// Whether `pnpm-workspace.yaml` carried an `overrides:` key when pnpm started.
    overrides: bool,
    /// Whether pnpm's output carried its minimum-release-age rejection code.
    age_rejected: bool,
    exit_code: i32,
}

#[cfg(unix)]
impl Invocation {
    fn succeeded(&self) -> bool {
        self.exit_code == 0
    }
}

/// The [`LoggedPnpm`] script.
/// It buffers each invocation's output in fresh temp files, so concurrent invocations cannot
/// interleave, and writes the log line once pnpm has exited.
#[cfg(unix)]
const LOGGED_PNPM_SCRIPT: &str = indoc::indoc! {r#"
    #!/bin/sh
    here=$(dirname "$0")
    real=$(cat "$here/real-pnpm")
    overrides=no
    if grep -qs '^overrides:' pnpm-workspace.yaml; then overrides=yes; fi
    out=$(mktemp)
    err=$(mktemp)
    "$real" "$@" >"$out" 2>"$err"
    status=$?
    age=no
    if grep -qs 'ERR_PNPM_MINIMUM_RELEASE_AGE_VIOLATION' "$out" "$err"; then age=yes; fi
    cat "$out"
    cat "$err" >&2
    rm -f "$out" "$err"
    printf '%s\t%s\t%s\t%s\n' "$overrides" "$age" "$status" "$*" >> "$here/invocations.log"
    exit "$status"
"#};

#[cfg(unix)]
impl LoggedPnpm {
    fn new() -> eyre::Result<Self> {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir()?;
        let real = cooldown_adapter_util::resolve_program("pnpm");
        // The script reads every path from beside itself rather than having one spliced into its
        // source, so no character in a path can break its quoting.
        std::fs::write(
            dir.path().join("real-pnpm"),
            real.as_os_str().as_encoded_bytes(),
        )?;
        let script = dir.path().join("pnpm");
        std::fs::write(&script, LOGGED_PNPM_SCRIPT)?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        Ok(LoggedPnpm { dir })
    }

    fn path(&self) -> String {
        self.dir.path().join("pnpm").display().to_string()
    }

    /// The recorded invocations in completion order, configuration queries left out.
    fn invocations(&self) -> eyre::Result<Vec<Invocation>> {
        let text = std::fs::read_to_string(self.dir.path().join("invocations.log"))?;
        let invocations = text
            .lines()
            .map(|line| {
                let mut fields = line.splitn(4, '\t');
                let (Some(overrides), Some(age_rejected), Some(exit_code), Some(args)) =
                    (fields.next(), fields.next(), fields.next(), fields.next())
                else {
                    eyre::bail!("malformed invocation record: {line}");
                };
                Ok(Invocation {
                    args: args.to_string(),
                    overrides: overrides == "yes",
                    age_rejected: age_rejected == "yes",
                    exit_code: exit_code.parse()?,
                })
            })
            .collect::<eyre::Result<Vec<_>>>()?;
        Ok(invocations
            .into_iter()
            .filter(|invocation| !invocation.args.starts_with("config "))
            .collect())
    }
}

/// The `upgrade` both excluded-move cases run: `chalk` only, with `pkgs/a` excluded.
#[cfg(unix)]
const EXCLUDED_CHALK_UPGRADE: &[&str] = &[
    "upgrade",
    "--exclude-folders",
    "pkgs/a",
    "--package",
    "chalk",
    "--freeze",
    FREEZE,
];

/// The control for the repair case below: with an age-valid starting lock the filtered update
/// succeeds, moves only the importer it selects, and no repair runs, so the excluded member's
/// range-only copy stays at 4.1.0 and nothing reports an excluded move.
///
/// This pins down this fixture's behavior under the pinned pnpm, not a promise that a filtered
/// update can never touch another importer's lock entries.
#[cfg(unix)]
#[test]
fn a_filtered_update_leaves_an_excluded_members_range_only_copy_in_place() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let fixture = excluded_member_fixture(EXCLUDED_RANGE_PACKAGE_JSON);
    let pnpm = LoggedPnpm::new()?;
    let excluded_manifest = fixture.read_bytes("pkgs/a/package.json");
    let seed = fixture.read_bytes("pnpm-lock.yaml");
    for importer in ["pkgs/a", "pkgs/b"] {
        assert_eq!(
            importer_version(&seed, importer, "chalk").as_deref(),
            Some("4.1.0"),
            "{importer} starts on 4.1.0"
        );
    }

    let upgrade =
        fixture.cooldown_json_env(EXCLUDED_CHALK_UPGRADE, &[("COOLDOWN_PNPM", &pnpm.path())]);

    // The executed path: one successful update filtered to the managed member, and no repair.
    let invocations = pnpm.invocations()?;
    let updates: Vec<&Invocation> = invocations
        .iter()
        .filter(|invocation| invocation.args.contains(" update "))
        .collect();
    let [update] = updates.as_slice() else {
        eyre::bail!("one filtered update: {invocations:#?}");
    };
    assert!(update.succeeded() && !update.age_rejected, "{update:?}");
    assert!(update.args.contains("--filter ./pkgs/b"), "{update:?}");
    assert!(!update.args.contains("pkgs/a"), "{update:?}");
    assert!(
        invocations
            .iter()
            .all(|invocation| !invocation.args.contains("--resolution-only")),
        "{invocations:#?}"
    );

    // The managed member lands while the excluded copy keeps its version unreported.
    assert!(upgrade.ok(), "{upgrade:#?}");
    assert_eq!(
        upgrade.applied_names(),
        std::collections::BTreeSet::from(["chalk".to_string()]),
        "{upgrade:#?}"
    );
    let Some(ChangeVersions { from, to: target }) = upgrade.applied_change_for("chalk") else {
        eyre::bail!("chalk is applied with its versions: {upgrade:#?}");
    };
    assert_eq!(from, "4.1.0", "{upgrade:#?}");
    let settled = fixture.read_bytes("pnpm-lock.yaml");
    assert_eq!(
        importer_version(&settled, "pkgs/b", "chalk"),
        Some(target),
        "the managed member takes the target"
    );
    assert_eq!(
        importer_version(&settled, "pkgs/a", "chalk").as_deref(),
        Some("4.1.0"),
        "the excluded member keeps its copy"
    );
    assert!(
        upgrade.warnings_of_kind("excluded_moved").is_empty(),
        "{upgrade:#?}"
    );
    assert_eq!(fixture.read_bytes("pkgs/a/package.json"), excluded_manifest);
    Ok(())
}

/// The path that moves an excluded member's copy is cooldown's override repair, not the filtered
/// update.
/// A too-fresh TypeScript makes pnpm's native age gate refuse the windowed update, so cooldown
/// re-resolves the whole workspace under a temporary `chalk@^4.0.0` override that also matches the
/// excluded member's `^4.1.0`.
/// That range-only copy follows to the target under one `excluded_moved` warning naming it, with
/// its manifest untouched, and a second run neither moves it again nor repeats the warning.
#[cfg(unix)]
#[test]
fn the_override_repair_moves_an_excluded_members_range_only_copy_with_a_warning() -> eyre::Result<()>
{
    skip_if_missing!("pnpm", Ok(()));
    let fixture = excluded_member_fixture(EXCLUDED_RANGE_PACKAGE_JSON);
    lock_a_fresh_typescript(&fixture)?;
    let pnpm = LoggedPnpm::new()?;
    let excluded_manifest = fixture.read_bytes("pkgs/a/package.json");
    let seed = fixture.read_bytes("pnpm-lock.yaml");
    for importer in ["pkgs/a", "pkgs/b"] {
        assert_eq!(
            importer_version(&seed, importer, "chalk").as_deref(),
            Some("4.1.0"),
            "{importer} starts on 4.1.0"
        );
    }

    let upgrade =
        fixture.cooldown_json_env(EXCLUDED_CHALK_UPGRADE, &[("COOLDOWN_PNPM", &pnpm.path())]);

    // The executed path: the filtered update is refused by the age gate, then the repair's
    // resolution-only install runs under the temporary overrides and its settlement without them.
    let invocations = pnpm.invocations()?;
    let Some((update_at, update)) = invocations
        .iter()
        .enumerate()
        .find(|(_, invocation)| invocation.args.contains(" update "))
    else {
        eyre::bail!("an update: {invocations:#?}");
    };
    let Some((repair_at, repair)) = invocations
        .iter()
        .enumerate()
        .find(|(_, invocation)| invocation.args.contains("--resolution-only"))
    else {
        eyre::bail!("a resolution-only repair: {invocations:#?}");
    };
    let Some(settlement) = invocations.iter().skip(repair_at + 1).find(|invocation| {
        invocation.args.starts_with("install ") && invocation.args.contains("--trust-lockfile")
    }) else {
        eyre::bail!("a settlement after the repair: {invocations:#?}");
    };
    assert!(update_at < repair_at, "{invocations:#?}");
    assert!(update.args.contains("--filter ./pkgs/b"), "{update:?}");
    assert!(!update.args.contains("pkgs/a"), "{update:?}");
    assert!(
        !update.succeeded() && update.age_rejected,
        "the native age gate refuses the windowed update: {update:?}"
    );
    assert!(
        repair.succeeded() && repair.overrides,
        "the repair resolves under the temporary overrides: {repair:?}"
    );
    assert!(
        settlement.succeeded() && !settlement.overrides,
        "the settlement sees the restored configuration: {settlement:?}"
    );

    // Both copies land on the target, the excluded one reported once under its importer.
    assert!(upgrade.ok(), "{upgrade:#?}");
    assert_eq!(
        upgrade.applied_names(),
        std::collections::BTreeSet::from(["chalk".to_string()]),
        "{upgrade:#?}"
    );
    let Some(ChangeVersions { from, to: target }) = upgrade.applied_change_for("chalk") else {
        eyre::bail!("chalk is applied with its versions: {upgrade:#?}");
    };
    assert_eq!(from, "4.1.0", "{upgrade:#?}");
    let settled = fixture.read_bytes("pnpm-lock.yaml");
    for importer in ["pkgs/a", "pkgs/b"] {
        assert_eq!(
            importer_version(&settled, importer, "chalk"),
            Some(target.clone()),
            "{importer} takes the target"
        );
    }
    let excluded_moves = upgrade.warnings_of_kind("excluded_moved");
    let [moved] = excluded_moves.as_slice() else {
        eyre::bail!("one excluded move: {upgrade:#?}");
    };
    assert_eq!(moved.package.as_deref(), Some("chalk"), "{moved:?}");
    assert!(
        moved
            .message
            .contains(&format!("chalk in pkgs/a (4.1.0 → {target})")),
        "{moved:?}"
    );

    // The exclusion is honored where cooldown writes: no excluded manifest edit, and no temporary
    // override left in the workspace configuration.
    assert_eq!(fixture.read_bytes("pkgs/a/package.json"), excluded_manifest);
    let workspace =
        String::from_utf8_lossy(&fixture.read_bytes("pnpm-workspace.yaml")).into_owned();
    assert!(!workspace.contains("overrides:"), "{workspace}");

    // A second run finds nothing to move and leaves the lock byte-identical.
    let again =
        fixture.cooldown_json_env(EXCLUDED_CHALK_UPGRADE, &[("COOLDOWN_PNPM", &pnpm.path())]);
    assert!(again.ok(), "{again:#?}");
    assert!(again.applied_names().is_empty(), "{again:#?}");
    assert!(
        again.warnings_of_kind("excluded_moved").is_empty(),
        "{again:#?}"
    );
    assert_eq!(fixture.read_bytes("pnpm-lock.yaml"), settled);
    Ok(())
}

/// `sync` bakes the cooldown.toml policy into pnpm's native config: the default `min-age` becomes
/// `minimumReleaseAge`, AND every `[package."…"] latest` selector becomes an entry in
/// `minimumReleaseAgeExclude` — so a package cooldown's own policy exempts is also exempt from pnpm's
/// rolling gate (otherwise the native window would keep quarantining a `latest`-pinned package, the
/// `@typescript/native-preview` nightly problem). `sync` writes the native YAML directly (no resolver
/// run), but the fixture still needs the pnpm project marker for discovery.
#[test]
fn sync_writes_minimum_release_age_exclude_for_latest_packages() {
    skip_if_missing!("pnpm");
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write(
        "package.json",
        indoc! {r#"
            {
              "name": "cooldown-sync-fixture",
              "version": "0.1.0",
              "private": true
            }
        "#},
    );
    fixture.write("pnpm-workspace.yaml", "packages: []\n");
    fixture.write("pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
    fixture.write(
        "cooldown.toml",
        indoc! {r#"
            min-age = "14d"

            [package."@typescript/native-preview"]
            latest = true
        "#},
    );

    let report = fixture.cooldown_json(&["sync", "--tool", "pnpm"]);
    assert!(
        report.ok(),
        "sync should succeed: {}",
        fixture.cooldown(&["sync", "--tool", "pnpm"]).stderr_str()
    );

    let yaml = String::from_utf8(fixture.read_bytes("pnpm-workspace.yaml")).expect("utf8");
    assert!(
        yaml.contains("minimumReleaseAge: 20160"),
        "the default 14d window is synced as minutes: {yaml}"
    );
    assert!(
        yaml.contains("minimumReleaseAgeExclude:") && yaml.contains("@typescript/native-preview"),
        "the latest-exempt package is written to the native exemption list: {yaml}"
    );
}

/// `sync` writes only the selectors pnpm's `minimumReleaseAgeExclude` matcher reads exactly as
/// cooldown does.
/// A brace selector, which pnpm would read as literal text exempting nothing, is left out and
/// reported as a `stricter_native` warning attributed to the project, in the JSON envelope and
/// in the text report alike.
#[test]
fn sync_reports_selectors_pnpm_would_match_differently() {
    skip_if_missing!("pnpm");
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write(
        "package.json",
        indoc! {r#"
            {
              "name": "cooldown-sync-fixture",
              "version": "0.1.0",
              "private": true
            }
        "#},
    );
    fixture.write("pnpm-workspace.yaml", "packages: []\n");
    fixture.write("pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
    fixture.write(
        "cooldown.toml",
        indoc::indoc! {r#"
            min-age = "14d"

            [package."*-plugin"]
            latest = true

            [package."@types/{node,react}"]
            latest = true
        "#},
    );

    let report = fixture.cooldown_json(&["sync", "--tool", "pnpm"]);
    assert!(report.ok(), "sync should succeed: {report:?}");
    assert_eq!(
        report.warning_kinds(),
        std::collections::BTreeSet::from(["stricter_native".to_string()]),
        "{report:?}"
    );
    assert!(
        report
            .warning_messages()
            .iter()
            .any(|message| message.contains("`@types/{node,react}`")),
        "the warning names the omitted selector: {report:?}"
    );
    assert_eq!(
        report.warning_projects(),
        std::collections::BTreeSet::from([".".to_string()]),
        "{report:?}"
    );

    let yaml = String::from_utf8(fixture.read_bytes("pnpm-workspace.yaml")).expect("utf8");
    assert!(
        yaml.contains(indoc! {r#"
            minimumReleaseAgeExclude:
              - "*-plugin"
        "#}),
        "the pnpm-safe selector is written: {yaml}"
    );
    assert!(
        !yaml.contains("{node,react}"),
        "the brace selector is left out: {yaml}"
    );

    // The unchanged second sync reports the omission in the text report too.
    let text = fixture.cooldown(&["sync", "--tool", "pnpm"]);
    let output = format!("{}{}", text.stdout_str(), text.stderr_str());
    assert!(
        output.contains("1 unchanged")
            && output.contains("warning [stricter_native]: selector `@types/{node,react}`"),
        "the text report carries the warning: {output}"
    );
}

/// The minimal pnpm project `sync` discovers, with `workspace` as its `pnpm-workspace.yaml` and
/// `config` as its `cooldown.toml`; `sync` writes the native YAML without running the resolver.
fn sync_fixture(workspace: &str, config: &str) -> Fixture {
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write(
        "package.json",
        indoc::indoc! {r#"
            {
              "name": "cooldown-sync-fixture",
              "version": "0.1.0",
              "private": true
            }
        "#},
    );
    fixture.write("pnpm-workspace.yaml", workspace);
    fixture.write("pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
    fixture.write("cooldown.toml", config);
    fixture
}

/// A `latest` glob whose majors cooldown still holds to 30 days is withheld from pnpm's
/// `minimumReleaseAgeExclude`, since a package-wide entry would let pnpm install a brand-new
/// major.
/// The broad entry an earlier sync wrote gives way to an explicit empty list, so exclusions pnpm
/// inherits stay masked, a `stricter_native` warning names the selector, and a second sync is
/// unchanged.
#[test]
fn sync_withholds_a_partially_exempt_latest_glob() {
    skip_if_missing!("pnpm");
    let fixture = sync_fixture(
        indoc::indoc! {r#"
            packages: []
            minimumReleaseAgeExclude:
              - "@corp/*"
        "#},
        indoc::indoc! {r#"
            [min-age]
            default = "7d"
            major = "30d"

            [package."@corp/*"]
            latest = true
        "#},
    );

    let report = fixture.cooldown_json(&["sync", "--tool", "pnpm"]);
    assert!(report.ok(), "sync should succeed: {report:?}");
    assert_eq!(
        report.warning_kinds(),
        std::collections::BTreeSet::from(["config".to_string(), "stricter_native".to_string()]),
        "{report:?}"
    );
    assert!(
        report.warning_messages().iter().any(|message| message
            .contains("cannot prove that every release `@corp/*` matches is exempt")),
        "the warning names the withheld selector: {report:?}"
    );
    // pnpm's single minute count has no per-kind window, so the 30-day major window is reported.
    assert!(
        report.warning_messages().iter().any(|message| message
            .contains(r#"`major = "30d"` from `repo:cooldown.toml` is not represented"#)),
        "the per-kind window the native config omits is reported: {report:?}"
    );

    let yaml = String::from_utf8(fixture.read_bytes("pnpm-workspace.yaml")).expect("utf8");
    assert!(
        yaml.contains("minimumReleaseAge: 10080") && yaml.contains("minimumReleaseAgeExclude: []"),
        "the default window is synced and the glob is withheld behind an explicit empty list: {yaml}"
    );
    assert!(!yaml.contains("@corp/*"), "the broad entry is gone: {yaml}");

    let text = fixture.cooldown(&["sync", "--tool", "pnpm"]);
    let output = format!("{}{}", text.stdout_str(), text.stderr_str());
    assert!(
        output.contains("1 unchanged") && output.contains("`@corp/*`"),
        "the second sync is unchanged and still warns: {output}"
    );
}

/// `[package."*"] latest = true` names every package, yet its exemption neither becomes the native
/// default nor stays exempt natively once majors wait 30 days: `sync` writes the 7-day default and
/// replaces the `["*"]` an earlier sync left with an explicit empty list.
#[test]
fn sync_withholds_a_partially_exempt_catch_all() {
    skip_if_missing!("pnpm");
    let fixture = sync_fixture(
        indoc::indoc! {r#"
            packages: []
            minimumReleaseAge: 10080
            minimumReleaseAgeExclude:
              - "*"
        "#},
        indoc::indoc! {r#"
            [min-age]
            default = "7d"
            major = "30d"

            [package."*"]
            latest = true
        "#},
    );

    let report = fixture.cooldown_json(&["sync", "--tool", "pnpm"]);
    assert!(report.ok(), "sync should succeed: {report:?}");
    assert!(
        report.warning_messages().iter().any(
            |message| message.contains("cannot prove that every release `*` matches is exempt")
        ),
        "the warning names the withheld selector: {report:?}"
    );
    assert_eq!(
        String::from_utf8(fixture.read_bytes("pnpm-workspace.yaml")).expect("utf8"),
        indoc::indoc! {"
            packages: []
            minimumReleaseAge: 10080
            minimumReleaseAgeExclude: []
        "}
    );
}

/// A `latest` glob nothing else narrows exempts every release, so it stays a package-wide
/// `minimumReleaseAgeExclude` entry without a warning.
#[test]
fn sync_writes_a_fully_exempt_latest_glob() {
    skip_if_missing!("pnpm");
    let fixture = sync_fixture(
        "packages: []\n",
        indoc::indoc! {r#"
            min-age = "14d"

            [package."@corp/*"]
            latest = true
        "#},
    );

    let report = fixture.cooldown_json(&["sync", "--tool", "pnpm"]);
    assert!(report.ok(), "sync should succeed: {report:?}");
    assert!(report.warning_kinds().is_empty(), "{report:?}");
    let yaml = String::from_utf8(fixture.read_bytes("pnpm-workspace.yaml")).expect("utf8");
    assert!(
        yaml.contains(indoc! {r#"
            minimumReleaseAgeExclude:
              - "@corp/*"
        "#}),
        "the glob is written: {yaml}"
    );
}

/// The peer-hold fixture: `eslint` on an open v8 range while `@typescript-eslint/eslint-plugin`
/// is exact-pinned to `6.21.0`, whose peer range `eslint: ^7.0.0 || ^8.0.0` excludes eslint 9.
/// At `FREEZE` the eslint 9.x line has long matured, so a `--major` upgrade plans the cross-major
/// move — exactly the trap: pnpm itself only *warns* on the peer mismatch
/// (`strict-peer-dependencies=false`, the realistic default) and would land the break silently.
/// The exact pin keeps the plugin in place (`held`), so its lock-recorded peer range stays the
/// authoritative constraint the gate judges.
const PEER_HELD_PACKAGE_JSON: &str = indoc::indoc! {r#"
    {
      "name": "cooldown-pnpm-peer-held-fixture",
      "version": "0.1.0",
      "private": true,
      "dependencies": {
        "eslint": "^8.40.0",
        "@typescript-eslint/eslint-plugin": "6.21.0"
      }
    }
"#};

fn peer_held_fixture(seed_cutoff: &str) -> Fixture {
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write("package.json", PEER_HELD_PACKAGE_JSON);
    fixture.write(".npmrc", NPMRC);
    seed_lock(&fixture, seed_cutoff);
    fixture
}

/// The lock's resolved eslint pin, for asserting the major line never moved.
fn locked_eslint(fixture: &Fixture) -> String {
    pnpm_lock_pins(&fixture.read_bytes("pnpm-lock.yaml"))
        .get("eslint")
        .cloned()
        .expect("eslint is pinned in the lock")
}

#[test]
fn upgrade_holds_a_cross_major_move_a_dependents_peer_range_excludes() {
    skip_if_missing!("pnpm");
    let fixture = peer_held_fixture(FREEZE);
    assert!(
        locked_eslint(&fixture).starts_with("8."),
        "the seed must start on the eslint v8 line"
    );

    let report = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert!(
        report.ok(),
        "upgrade should succeed: {}",
        fixture
            .cooldown(&["upgrade", "--major", "--freeze", FREEZE])
            .stderr_str()
    );

    // The cross-major eslint move is held up front with the dependent named — never attempted, so
    // the lock keeps eslint on v8 (without the gate pnpm lands eslint 9 with only a warning).
    let reasons = report.skipped_reasons_for("eslint");
    assert!(
        reasons.contains("peer_held"),
        "eslint must be peer-held, got {reasons:?}"
    );
    assert_eq!(
        report.skipped_offending_for("eslint").as_deref(),
        Some("@typescript-eslint/eslint-plugin"),
        "the hold names the peer-declaring dependent"
    );
    assert!(
        locked_eslint(&fixture).starts_with("8."),
        "eslint must stay on the v8 line, got {}",
        locked_eslint(&fixture)
    );

    // Convergence: a second run reports the same hold and moves nothing further.
    let lock_after_first = fixture.read_bytes("pnpm-lock.yaml");
    let second = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert_eq!(
        second.summary_applied(),
        0,
        "second upgrade must be a no-op (fixed point)"
    );
    assert!(
        second.skipped_reasons_for("eslint").contains("peer_held"),
        "the hold is reported consistently across converged runs"
    );
    assert_eq!(
        lock_after_first,
        fixture.read_bytes("pnpm-lock.yaml"),
        "lock must be byte-identical across the converged runs"
    );
}

#[test]
fn outdated_reports_the_peer_held_target_as_blocked_by_the_dependent() {
    skip_if_missing!("pnpm");
    let fixture = peer_held_fixture(FREEZE);

    // `outdated`'s whole-graph verification must agree with `upgrade`: the matured cross-major
    // eslint is not advertised `adoptable` — it is `blocked`, naming the peer-declaring dependent.
    let outdated = fixture.cooldown_json(&["outdated", "--major", "--freeze", FREEZE]);
    assert!(outdated.ok(), "outdated should succeed");
    let blocked = outdated.outdated_with_status("blocked");
    assert!(
        blocked.contains("eslint"),
        "eslint must be blocked, got blocked={blocked:?}, adoptable={:?}",
        outdated.outdated_with_status("adoptable")
    );
    assert_eq!(
        outdated.item_field_str("eslint", "blockedBy").as_deref(),
        Some("@typescript-eslint/eslint-plugin"),
        "the blocked row names the dependent whose peer range excludes the target"
    );
}

/// A *workspace-local* package's peer contract lives only in its own `package.json`: with
/// `auto-install-peers=false` pnpm records the linked shim in the lock without any peer metadata
/// (under `auto-install-peers=true` the peer materializes as a shim importer dependency and the
/// specifier-split machinery already holds the move as `multi_version_held`), so the gate must
/// read the member manifest. The linked shim peer-requires `eslint@^8.0.0`; the matured
/// cross-major eslint 9 must be held with the shim blamed, and the lock must stay on the v8
/// line.
#[test]
fn upgrade_holds_a_cross_major_move_a_workspace_dependents_peer_excludes() {
    skip_if_missing!("pnpm");
    let fixture = Fixture::pnpm().tag_independent();
    // `autoInstallPeers: false` (a pnpm-workspace.yaml setting on pnpm ≥ 10; the `.npmrc` key is
    // ignored there) is the regime that needs the manifest source: the shim's peer is NOT
    // materialized as an importer dependency, so the lock carries no trace of the contract — the
    // shim importer is literally `packages/shim: {}`.
    fixture.write(
        "pnpm-workspace.yaml",
        indoc::indoc! {"
            packages:
              - packages/*
            autoInstallPeers: false
        "},
    );
    fixture.write(
        "package.json",
        indoc::indoc! {r#"
            {
              "name": "cooldown-pnpm-workspace-peer-fixture",
              "version": "0.1.0",
              "private": true,
              "dependencies": {
                "eslint": "^8.40.0",
                "local-eslint-shim": "workspace:*"
              }
            }
        "#},
    );
    fixture.write(
        "packages/shim/package.json",
        indoc::indoc! {r#"
            {
              "name": "local-eslint-shim",
              "version": "0.1.0",
              "peerDependencies": {
                "eslint": "^8.0.0"
              }
            }
        "#},
    );
    fixture.write(".npmrc", "strict-peer-dependencies=false\n");
    seed_lock(&fixture, FREEZE);
    assert!(
        locked_eslint(&fixture).starts_with("8."),
        "the seed must start on the eslint v8 line"
    );

    let report = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert!(report.ok(), "upgrade should succeed");
    assert!(
        report.skipped_reasons_for("eslint").contains("peer_held"),
        "the cross-major eslint move is held by the workspace shim's manifest peer range, got {:?}",
        report.skipped_reasons_for("eslint")
    );
    assert_eq!(
        report.skipped_offending_for("eslint").as_deref(),
        Some("local-eslint-shim"),
        "the hold blames the workspace-local dependent"
    );
    assert!(
        locked_eslint(&fixture).starts_with("8."),
        "the lock must stay on the v8 line"
    );
}

/// The *injected* encoding of the same contract: with `dependenciesMeta.*.injected` pnpm records
/// the shim as a root-relative `file:` version instead of a `link:` — and its peer stays out of
/// the importer records exactly as in the linked case. The member deliberately lives at
/// `packages/shim(foo@bar)`, so pnpm emits `file:packages/shim(foo@bar)(eslint@x)` — a scalar in
/// which the directory's own `(foo@bar)` group is indistinguishable from the appended peer
/// context; the gate must recover the path against the importer set to find the manifest. The
/// peer is marked *optional* to preserve the original bypass reproduction (an optional peer on a
/// present package still binds). Same regime: `autoInstallPeers: false`, so nothing materializes
/// the contract into the importers.
#[test]
fn upgrade_holds_a_cross_major_move_an_injected_workspace_dependents_peer_excludes() {
    skip_if_missing!("pnpm");
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write(
        "pnpm-workspace.yaml",
        indoc::indoc! {"
            packages:
              - packages/*
            autoInstallPeers: false
        "},
    );
    fixture.write(
        "package.json",
        indoc::indoc! {r#"
            {
              "name": "cooldown-pnpm-injected-peer-fixture",
              "version": "0.1.0",
              "private": true,
              "dependencies": {
                "eslint": "^8.40.0",
                "local-eslint-shim": "workspace:*"
              },
              "dependenciesMeta": {
                "local-eslint-shim": { "injected": true }
              }
            }
        "#},
    );
    fixture.write(
        "packages/shim(foo@bar)/package.json",
        indoc::indoc! {r#"
            {
              "name": "local-eslint-shim",
              "version": "0.1.0",
              "peerDependencies": {
                "eslint": "^8.0.0"
              },
              "peerDependenciesMeta": {
                "eslint": { "optional": true }
              }
            }
        "#},
    );
    fixture.write(".npmrc", "strict-peer-dependencies=false\n");
    seed_lock(&fixture, FREEZE);
    assert!(
        locked_eslint(&fixture).starts_with("8."),
        "the seed must start on the eslint v8 line"
    );
    let lock = String::from_utf8(fixture.read_bytes("pnpm-lock.yaml")).expect("utf8 lock");
    assert!(
        lock.contains("file:packages/shim(foo@bar)"),
        "the seed must record the shim via the injected `file:` encoding at the ambiguous path"
    );

    let report = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert!(report.ok(), "upgrade should succeed");
    assert!(
        report.skipped_reasons_for("eslint").contains("peer_held"),
        "the cross-major eslint move is held by the injected shim's manifest peer range, got {:?}",
        report.skipped_reasons_for("eslint")
    );
    assert_eq!(
        report.skipped_offending_for("eslint").as_deref(),
        Some("local-eslint-shim"),
        "the hold blames the injected workspace-local dependent"
    );
    assert!(
        locked_eslint(&fixture).starts_with("8."),
        "the lock must stay on the v8 line"
    );
}

/// Seed cutoff for the in-line fallback: after the plugin's exact `6.21.0` (2024-02-05) and
/// before eslint `8.57.0` (2024-02-23), so the seed resolves eslint below its line's last
/// release.
/// At `FREEZE` the peer-held eslint 9 then sits beside a matured move on eslint's own v8 line.
const PEER_HELD_IN_LINE_SEED: &str = "2024-02-10T00:00:00Z";

/// A `--major` run whose cross-major target is peer-held still takes the matured in-line move a
/// `--no-major` run takes (issue #11): the lock moves along the v8 line, the in-line move is its
/// own applied row, and the eslint 9 row stays peer-held with the dependent named.
/// `outdated --major` agrees, reporting the in-line move `upgrade` lands as eslint's adoptable
/// target (#173).
#[test]
fn upgrade_major_takes_the_in_line_move_beside_a_peer_held_major() {
    skip_if_missing!("pnpm");
    let fixture = peer_held_fixture(PEER_HELD_IN_LINE_SEED);
    let seeded = locked_eslint(&fixture);
    assert!(
        seeded.starts_with("8."),
        "the seed must start on the eslint v8 line, got {seeded}"
    );
    // Identical seeds, so `--no-major` and `outdated` judge the same starting graph.
    let no_major_fixture = peer_held_fixture(PEER_HELD_IN_LINE_SEED);
    let outdated_fixture = peer_held_fixture(PEER_HELD_IN_LINE_SEED);
    for twin in [&no_major_fixture, &outdated_fixture] {
        assert_eq!(
            pnpm_lock_pins(&twin.read_bytes("pnpm-lock.yaml")),
            pnpm_lock_pins(&fixture.read_bytes("pnpm-lock.yaml")),
            "the twin fixtures must seed the same graph"
        );
    }

    // `--no-major` takes the newest matured release on the v8 line.
    let no_major = no_major_fixture.cooldown_json(&[
        "upgrade",
        "--no-major",
        "--package",
        "eslint",
        "--freeze",
        FREEZE,
    ]);
    assert!(no_major.ok(), "the --no-major upgrade should succeed");
    let in_line = locked_eslint(&no_major_fixture);
    assert!(
        in_line.starts_with("8.") && in_line != seeded,
        "the fixture needs a matured in-line move off {seeded}, got {in_line}"
    );

    let args = [
        "upgrade",
        "--major",
        "--package",
        "eslint",
        "--freeze",
        FREEZE,
    ];
    let report = fixture.cooldown_json(&args);
    assert!(
        report.ok(),
        "upgrade should succeed: {}",
        fixture.cooldown(&args).stderr_str()
    );

    // The lock lands exactly where `--no-major` does, never on the held major line.
    assert_eq!(
        locked_eslint(&fixture),
        in_line,
        "--major must take the same in-line move as --no-major"
    );
    // One applied in-line row beside one skipped major row, which keeps its peer hold.
    let rows = report.changes_for("eslint");
    assert_eq!(rows.len(), 2, "eslint rows: {rows:?}");
    assert!(
        rows.contains(&ChangeVersions::new(&seeded, &in_line)),
        "the in-line move is reported: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.from == seeded && row.to.starts_with("9.")),
        "the held major is reported: {rows:?}"
    );
    assert!(report.applied_names().contains("eslint"));
    assert_eq!(
        report.skipped_reasons_for("eslint"),
        std::collections::BTreeSet::from(["peer_held".to_string()]),
        "the major keeps its original reason"
    );
    assert_eq!(
        report.skipped_offending_for("eslint").as_deref(),
        Some("@typescript-eslint/eslint-plugin"),
        "the hold still names the peer-declaring dependent"
    );

    // `outdated --major` reports what that run lands: the in-line move, not the held major.
    let outdated = outdated_fixture.cooldown_json(&[
        "outdated",
        "--major",
        "--package",
        "eslint",
        "--freeze",
        FREEZE,
    ]);
    assert!(outdated.ok(), "outdated should succeed");
    assert!(
        outdated
            .outdated_with_status("adoptable")
            .contains("eslint"),
        "eslint's in-line move must be adoptable, got blocked={:?}, adoptable={:?}",
        outdated.outdated_with_status("blocked"),
        outdated.outdated_with_status("adoptable")
    );
    assert_eq!(
        outdated
            .item_field_str("eslint", "adoptableTarget")
            .as_deref(),
        Some(in_line.as_str())
    );
    assert_eq!(outdated.item_field_str("eslint", "blockedBy"), None);
}

/// Seed cutoff for the ceiling-held lockstep pair: react 18.3.1 is the newest react/react-dom
/// before this date, and react 19 (2024-12) is beyond it.
const LOCKSTEP_SEED: &str = "2024-11-01T00:00:00Z";

/// Freeze under which react-dom 19.x is long matured while `max-major` still holds react at 18.
const LOCKSTEP_FREEZE: &str = "2026-06-30T00:00:00Z";

/// One side of a lockstep peer pair held by a *ceiling* rather than the peer gate: react is capped
/// by config `max-major = 18`, so only react-dom enters the joint resolve — and pnpm, which only
/// warns on a peer mismatch, would commit `react-dom@19.x(react@18.3.1)` whose recorded peer range
/// `^19.x` provably excludes the still-held react. The post-resolve verification must reject that
/// candidate with structured blame and leave the graph untouched; no run may end with the exact
/// break the gate exists to prevent.
#[test]
fn upgrade_rejects_a_joint_move_that_breaks_a_ceiling_held_targets_peer_contract() {
    skip_if_missing!("pnpm");
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write(
        "package.json",
        indoc::indoc! {r#"
            {
              "name": "cooldown-pnpm-lockstep-ceiling-fixture",
              "version": "0.1.0",
              "private": true,
              "dependencies": {
                "react": "^18.3.1",
                "react-dom": "^18.3.1"
              }
            }
        "#},
    );
    fixture.write(".npmrc", "strict-peer-dependencies=false\n");
    fixture.write(
        "cooldown.toml",
        indoc::indoc! {"
            [tool.pnpm.package.react]
            max-major = 18
        "},
    );
    seed_lock(&fixture, LOCKSTEP_SEED);
    let pins = support::pnpm_lock_pins(&fixture.read_bytes("pnpm-lock.yaml"));
    assert_eq!(
        pins.get("react").map(String::as_str),
        Some("18.3.1"),
        "the seed must start on the react 18 line"
    );
    assert_eq!(pins.get("react-dom").map(String::as_str), Some("18.3.1"));
    let manifest_before = fixture.read_bytes("package.json");
    let lock_before = fixture.read_bytes("pnpm-lock.yaml");

    let report = fixture.cooldown_json(&["upgrade", "--major", "--freeze", LOCKSTEP_FREEZE]);
    assert!(report.ok(), "upgrade should succeed");
    assert!(
        report
            .skipped_reasons_for("react")
            .contains("max_major_held"),
        "react is held by its configured ceiling, got {:?}",
        report.skipped_reasons_for("react")
    );
    assert!(
        report
            .skipped_reasons_for("react-dom")
            .contains("peer_held"),
        "react-dom's joint landing must be rejected by the post-resolve verification, got {:?}",
        report.skipped_reasons_for("react-dom")
    );
    assert_eq!(
        report.skipped_offending_for("react-dom").as_deref(),
        Some("react"),
        "react-dom's hold blames the ceiling-held peer target"
    );
    assert_eq!(report.summary_applied(), 0, "nothing may land");
    let pins = support::pnpm_lock_pins(&fixture.read_bytes("pnpm-lock.yaml"));
    assert_eq!(
        pins.get("react-dom").map(String::as_str),
        Some("18.3.1"),
        "the broken pair (react-dom@19 beside react@18) must not persist"
    );
    assert_eq!(
        manifest_before,
        fixture.read_bytes("package.json"),
        "the rejected candidate must not leak its widened manifest"
    );
    assert_eq!(
        lock_before,
        fixture.read_bytes("pnpm-lock.yaml"),
        "the lock must be byte-identical after the fully-held run"
    );

    // Convergence: the held pair reports identically on a second run and moves nothing.
    let second = fixture.cooldown_json(&["upgrade", "--major", "--freeze", LOCKSTEP_FREEZE]);
    assert_eq!(second.summary_applied(), 0);
    assert!(
        second
            .skipped_reasons_for("react-dom")
            .contains("peer_held")
    );
    assert_eq!(lock_before, fixture.read_bytes("pnpm-lock.yaml"));
}

/// Seed cutoff for the cache-isolation probes: `semver@^7` resolves to `7.3.8`.
const ISOLATION_SEED: &str = "2023-01-01T00:00:00Z";

/// Freeze for the cache-isolation probes: `semver@^7` matures up to `7.5.4`.
const ISOLATION_FREEZE: &str = "2023-12-01T00:00:00Z";

/// The one-dependency manifest of the cache-isolation probes, small enough to resolve cold.
const ISOLATION_PACKAGE_JSON: &str = indoc::indoc! {r#"
    {
      "name": "cooldown-pnpm-cache-isolation-fixture",
      "version": "0.1.0",
      "private": true,
      "dependencies": {
        "semver": "^7.0.0"
      }
    }
"#};

/// Every fixture resolves through its own pnpm cache and store, both in the pnpm the harness runs
/// and in the pnpm cooldown starts.
///
/// Concurrent tests sharing pnpm's per-user metadata cache corrupted its entries, failing every
/// later test that resolved the same package with `ERR_PNPM_CACHE_MISSING_AFTER_304` (#53).
#[test]
fn every_fixture_resolves_through_its_own_pnpm_cache_and_store() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));

    // The harness's own pnpm sees each fixture's private directories, and no two fixtures share
    // them.
    let first = Fixture::new();
    let second = Fixture::new();
    for fixture in [&first, &second] {
        let effective = |key: &str| {
            let output = fixture
                .run_tool("pnpm", &["config", "get", key], &[])
                .require_success()?;
            Ok::<_, eyre::Report>(std::path::PathBuf::from(output.stdout_str().trim()))
        };
        assert_eq!(effective("cache-dir")?, fixture.pnpm_cache_dir());
        assert_eq!(effective("store-dir")?, fixture.pnpm_store_dir());
    }
    assert_ne!(first.pnpm_cache_dir(), second.pnpm_cache_dir());
    assert_ne!(first.pnpm_store_dir(), second.pnpm_store_dir());

    // Emptying the seeded cache leaves only the pnpm cooldown starts to fill it again, so a
    // `semver` entry afterwards proves cooldown's pnpm resolved through the fixture's cache too.
    let fixture = Fixture::new().tag_independent();
    fixture.write("package.json", ISOLATION_PACKAGE_JSON);
    seed_lock(&fixture, ISOLATION_SEED);
    let cache_dir = fixture.pnpm_cache_dir();
    assert!(
        find_metadata_entry(&cache_dir, "semver.jsonl")?.is_some(),
        "the seed must resolve through the fixture's own cache"
    );
    std::fs::remove_dir_all(&cache_dir)?;

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", ISOLATION_FREEZE]);
    assert!(upgrade.ok(), "upgrade should succeed: {upgrade:?}");
    assert!(
        upgrade.applied_names().contains("semver"),
        "the upgrade must re-resolve `semver` through pnpm: {upgrade:?}"
    );
    assert!(
        find_metadata_entry(&cache_dir, "semver.jsonl")?.is_some(),
        "the pnpm cooldown starts must resolve through the fixture's own cache"
    );
    Ok(())
}

/// Pooled pnpm fixtures share metadata only as finished entries: a fixture starts with what an
/// earlier one fetched, but replacing, deleting, or damaging its own copy reaches no other fixture
/// and no later one.
#[test]
fn pooled_pnpm_fixtures_share_only_finished_metadata_entries() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    // A test-owned pool starts empty, so whatever it holds came from these fixtures.
    let pool = tempfile::tempdir()?;

    // The first fixture's seed publishes the metadata its pnpm fetched once the command exits.
    let first = Fixture::pnpm_with_pool(pool.path()).tag_independent();
    first.write("package.json", ISOLATION_PACKAGE_JSON);
    seed_lock(&first, ISOLATION_SEED);
    let pooled = find_metadata_entry(pool.path(), "semver.jsonl")?
        .ok_or_else(|| eyre::eyre!("the seed's `semver` metadata must reach the pool"))?;
    let pooled_bytes = std::fs::read(&pooled)?;
    let relative = pooled.strip_prefix(pool.path())?;
    let first_entry = first.pnpm_cache_dir().join(relative);

    // A later fixture starts with that entry in its own cache.
    let second = Fixture::pnpm_with_pool(pool.path());
    let seeded = second.pnpm_cache_dir().join(relative);
    assert_eq!(std::fs::read(&seeded)?, pooled_bytes);

    // pnpm replaces an entry by renaming a fresh file over it, and can delete one; neither touches
    // the pooled entry or the first fixture's copy.
    let replacement = seeded.with_extension("jsonl_tmp_probe");
    std::fs::write(
        &replacement,
        indoc! {"
        {}
        {}"},
    )?;
    std::fs::rename(&replacement, &seeded)?;
    std::fs::remove_file(&seeded)?;
    assert_eq!(std::fs::read(&pooled)?, pooled_bytes);
    assert_eq!(std::fs::read(&first_entry)?, pooled_bytes);

    // After the next command, the pool takes a new entry that parses and leaves a damaged one in
    // the fixture that wrote it.
    let valid = seeded.with_file_name("cooldown-valid-probe.jsonl");
    std::fs::write(
        &valid,
        indoc! {r#"
            {"etag":"probe"}
            {"name":"cooldown-valid-probe"}"#},
    )?;
    let damaged = seeded.with_file_name("cooldown-damaged-probe.jsonl");
    std::fs::write(
        &damaged,
        indoc! {r#"
        {"etag":"probe"}
        {"name":"#},
    )?;
    // A body that parses as JSON but is no object is just as unreadable to pnpm.
    let unloadable = seeded.with_file_name("cooldown-unloadable-probe.jsonl");
    std::fs::write(
        &unloadable,
        indoc! {r#"
        {"etag":"probe"}
        null"#},
    )?;
    second
        .run_tool("pnpm", &["--version"], &[])
        .require_success()?;
    assert!(
        find_metadata_entry(pool.path(), "cooldown-valid-probe.jsonl")?.is_some(),
        "a finished entry must be pooled"
    );
    assert!(
        find_metadata_entry(pool.path(), "cooldown-damaged-probe.jsonl")?.is_none(),
        "a damaged entry must stay in the fixture that wrote it"
    );
    assert!(
        find_metadata_entry(pool.path(), "cooldown-unloadable-probe.jsonl")?.is_none(),
        "an entry pnpm cannot load must stay in the fixture that wrote it"
    );
    Ok(())
}

/// The path of the first file named `file_name` below a pnpm cache or pool directory, at whatever
/// depth the pnpm version lays its metadata out.
fn find_metadata_entry(
    dir: &std::path::Path,
    file_name: &str,
) -> eyre::Result<Option<std::path::PathBuf>> {
    if !dir.exists() {
        return Ok(None);
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            if let Some(found) = find_metadata_entry(&path, file_name)? {
                return Ok(Some(found));
            }
        } else if entry.file_name() == file_name {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// A directory link out of the workspace inside a member's build output, such as one `cxx-build`
/// leaves in a Cargo `target/`, lies where pnpm finds no member, so the upgrade neither refuses it
/// nor loses an importer.
#[cfg(unix)]
#[test]
fn upgrade_ignores_a_link_out_of_the_workspace_where_pnpm_finds_no_member() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write(
        "pnpm-workspace.yaml",
        indoc! {"
        packages:
          - 'packages/*'
    "},
    );
    fixture.write(
        "package.json",
        r#"{"name": "root", "version": "0.0.0", "private": true}"#,
    );
    fixture.write(
        "packages/a/package.json",
        r#"{"name": "a", "version": "0.0.0", "dependencies": {"is-number": "^6.0.0", "b": "workspace:*"}}"#,
    );
    fixture.write(
        "packages/b/package.json",
        r#"{"name": "b", "version": "0.0.0", "dependencies": {"is-odd": "^2.0.0"}}"#,
    );
    seed_lock(&fixture, FREEZE);
    let outside = tempfile::tempdir()?;
    let build = fixture.root().join("packages/a/target/out");
    std::fs::create_dir_all(&build)?;
    std::os::unix::fs::symlink(outside.path(), build.join("outside"))?;

    let report = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert!(
        report.ok() && report.summary_applied() >= 2,
        "both members should upgrade: {}",
        fixture
            .cooldown(&["upgrade", "--major", "--freeze", FREEZE])
            .stderr_str()
    );
    let lock = String::from_utf8(fixture.read_bytes("pnpm-lock.yaml"))?;
    for importer in ["  packages/a:", "  packages/b:"] {
        assert!(lock.contains(importer), "{importer} kept in: {lock}");
    }
    assert_bare_pnpm_accepts_the_lock(&fixture, "bare pnpm reads the upgraded workspace")
}

/// A project without `pnpm-workspace.yaml` whose local package makes the resolver copy hold the
/// whole tree records neither a nested example nor the local package as an importer, as a plain
/// `pnpm install` does not.
#[test]
fn upgrade_keeps_a_standalone_projects_lock_to_its_root() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write(
        "package.json",
        r#"{"name": "root", "version": "0.0.0", "dependencies": {"is-number": "^6.0.0", "x": "file:./vendor/x"}}"#,
    );
    fixture.write(
        "vendor/x/package.json",
        r#"{"name": "x", "version": "1.0.0"}"#,
    );
    fixture.write(
        "examples/demo/package.json",
        r#"{"name": "demo", "version": "0.0.0", "dependencies": {"is-odd": "^2.0.0"}}"#,
    );
    seed_lock(&fixture, FREEZE);

    let report = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert!(
        report.ok() && report.summary_applied() >= 1,
        "the root should upgrade: {}",
        fixture
            .cooldown(&["upgrade", "--major", "--freeze", FREEZE])
            .stderr_str()
    );
    let lock = String::from_utf8(fixture.read_bytes("pnpm-lock.yaml"))?;
    for importer in ["  examples/demo:", "  vendor/x:"] {
        assert!(!lock.contains(importer), "{importer} recorded in: {lock}");
    }
    assert_bare_pnpm_accepts_the_lock(&fixture, "bare pnpm reads the upgraded project")
}

/// A direct dependency that a workspace override holds back is skipped without a trace in the
/// manifest, even when the same run applies another change.
#[test]
fn upgrade_leaves_the_manifest_of_a_package_an_override_holds() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let fixture = Fixture::pnpm().tag_independent();
    let manifest = r#"{"name": "root", "version": "0.0.0", "dependencies": {"is-number": "^6.0.0", "is-odd": "^2.0.0"}}"#;
    fixture.write("package.json", manifest);
    fixture.write(
        "pnpm-workspace.yaml",
        indoc! {"
        overrides:
          is-number: ^6.0.0
    "},
    );
    seed_lock(&fixture, FREEZE);

    let report = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert!(
        report.ok(),
        "{}",
        fixture
            .cooldown(&["upgrade", "--major", "--freeze", FREEZE])
            .stderr_str()
    );
    assert!(
        report.applied_names().contains("is-odd"),
        "{:?}",
        report.applied_names()
    );
    assert!(
        !report.applied_names().contains("is-number"),
        "{:?}",
        report.applied_names()
    );
    // The row names the entry, and pnpm is not asked for the version it excludes.
    let detail = report.skip_detail_for("is-number").unwrap_or_default();
    assert!(
        detail.contains("pnpm-workspace.yaml overrides[is-number] excludes is-number@7"),
        "{detail}"
    );
    let manifest = String::from_utf8(fixture.read_bytes("package.json"))?;
    assert!(manifest.contains(r#""is-number": "^6.0.0""#), "{manifest}");
    assert_bare_pnpm_accepts_the_lock(&fixture, "bare pnpm reads the upgraded project")
}

/// An upgrade that would leave a `patchedDependencies` entry unused names the entry
/// to edit, and the other candidates land beside it.
#[test]
fn upgrade_holds_a_package_whose_patch_it_would_orphan() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write(
        "package.json",
        r#"{"name": "root", "version": "0.0.0", "dependencies": {"is-number": "^6.0.0", "is-odd": "^2.0.0"}}"#,
    );
    fixture.write(
        "patches/is-odd.patch",
        indoc! {"
            diff --git a/index.js b/index.js
            --- a/index.js
            +++ b/index.js
            @@ -1 +1,2 @@
            +// patched
        "},
    );
    fixture.write(
        "pnpm-workspace.yaml",
        indoc! {"
            patchedDependencies:
              is-odd@2.0.0: patches/is-odd.patch
        "},
    );
    seed_lock(&fixture, FREEZE);

    let report = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert!(
        report.ok(),
        "{}",
        fixture
            .cooldown(&["upgrade", "--major", "--freeze", FREEZE])
            .stderr_str()
    );
    assert!(
        report.applied_names().contains("is-number"),
        "{:?}",
        report.applied_names()
    );
    let detail = report.skip_detail_for("is-odd").unwrap_or_default();
    assert!(
        detail.contains("patchedDependencies[is-odd@2.0.0]"),
        "{detail}"
    );
    assert_bare_pnpm_accepts_the_lock(&fixture, "bare pnpm reads the upgraded project")
}

/// The first resolve can carry the older transitive copy of d3-selection along only while
/// a held candidate is present.
/// Trying the current TypeScript line must leave every independent upgrade intact.
#[test]
fn upgrade_keeps_every_members_verified_move_beside_a_held_major() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write(
        "package.json",
        indoc! {r#"
        {
          "name": "app",
          "version": "0.1.0",
          "private": true,
          "dependencies": {
            "@xyflow/react": "13.0.3",
            "nanoid": "^5.1.5",
            "react": "^19.0.0",
            "react-dom": "^19.0.0"
          },
          "devDependencies": {
            "@types/d3-selection": "^3.0.14",
            "eslint": "^9.0.0",
            "typescript": "^6.0.2",
            "typescript-eslint": "^8.72.2"
          }
        }
    "#},
    );
    let members = ["one", "two", "three"];
    for name in members {
        let manifest = serde_json::json!({
            "name": name, "private": true, "version": "1.0.0",
            "dependencies": { "kleur": "^3.0.0" }
        });
        fixture.write(&format!("pkgs/{name}/package.json"), &manifest.to_string());
    }
    let overrides = indoc! {r#"
        overrides:
          "@xyflow/system>@types/d3-selection": 3.0.13
          "@types/d3-drag>@types/d3-selection": 3.0.13
          "@types/d3-zoom>@types/d3-selection": 3.0.13
          "@types/d3-transition>@types/d3-selection": 3.0.13
          typescript: 6.0.2
          nanoid: 5.1.5
    "#};
    fixture.write(
        "pnpm-workspace.yaml",
        &format!("{WORKSPACE_YAML}{overrides}"),
    );
    let seed = "2026-12-27T00:00:00Z";
    seed_lock(&fixture, seed);
    fixture.write("pnpm-workspace.yaml", WORKSPACE_YAML);
    seed_lock(&fixture, seed);
    let starting = pnpm_releases(&fixture.read_bytes("pnpm-lock.yaml"));
    for version in ["3.0.13", "3.0.14"] {
        assert!(starting.contains(&("@types/d3-selection".to_string(), version.to_string())));
    }

    let upgrade =
        fixture.cooldown_json(&["upgrade", "--major", "--freeze", "2026-12-21T00:00:00Z"]);
    assert!(upgrade.ok(), "{upgrade:?}");
    assert_typescript_fallback(&fixture, &upgrade);
    assert!(
        upgrade
            .items()
            .iter()
            .filter_map(|row| row["skipped"]["message"].as_str())
            .all(|message| !message.contains("resolver")),
        "{upgrade:?}"
    );
    for name in ["eslint", "nanoid", "kleur"] {
        assert!(
            upgrade.applied_names().contains(name),
            "{name}: {upgrade:?}"
        );
    }
    let landed = upgrade.change_for("kleur").expect("kleur landed");
    assert!(landed.to.starts_with("4."));
    for name in members {
        let manifest: serde_json::Value =
            serde_json::from_slice(&fixture.read_bytes(&format!("pkgs/{name}/package.json")))?;
        assert_eq!(
            manifest
                .pointer("/dependencies/kleur")
                .and_then(serde_json::Value::as_str),
            Some(format!("^{}", landed.to).as_str()),
            "{name}"
        );
    }
    assert_bare_pnpm_accepts_the_lock(&fixture, "verified workspace")
}

fn assert_typescript_fallback(fixture: &Fixture, upgrade: &support::Envelope) {
    assert!(
        upgrade.items().iter().any(|item| {
            item.get("name").and_then(serde_json::Value::as_str) == Some("typescript")
                && item
                    .pointer("/skipped/reason")
                    .and_then(serde_json::Value::as_str)
                    == Some("peer_held")
                && item
                    .get("to")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|target| target.starts_with("7."))
        }),
        "{upgrade:?}"
    );
    let current = upgrade
        .applied_change_for("typescript")
        .expect("TypeScript landed on its current line");
    assert_eq!(current.from, "6.0.2");
    assert!(
        current.to.starts_with("6.0.") && current.to != current.from,
        "{upgrade:?}"
    );
    assert_eq!(
        importer_version(&fixture.read_bytes("pnpm-lock.yaml"), ".", "typescript"),
        Some(current.to)
    );
}

/// Three members and the root share a major upgrade.
/// The root and the last member also share one copy through different declarations.
#[test]
fn independent_upgrade_lands_in_every_importer_beside_project_holds() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write(
        "pnpm-workspace.yaml",
        indoc! {"
        packages: ['buds/*']
        catalog:
          yocto-queue: 0.1.0
        catalogs:
          summer:
            camelcase: 6.3.0
        overrides:
          ansi-regex: 5.0.0
          color-convert>color-name: 1.1.3
        patchedDependencies:
          escape-string-regexp@4.0.0: fern.patch
    "},
    );
    fixture.write(
        "fern.patch",
        indoc! {"
        diff --git a/index.js b/index.js
        --- a/index.js
        +++ b/index.js
        @@ -1 +1,2 @@
         'use strict';
        +
    "},
    );
    fixture.write(
        "package.json",
        indoc! {r#"
        {
          "name": "iris",
          "private": true,
          "dependencies": {
            "picocolors": "^0.2.1",
            "yocto-queue": "catalog:",
            "camelcase": "catalog:summer",
            "strip-ansi": "6.0.1",
            "color-convert": "2.0.1",
            "escape-string-regexp": "^4.0.0"
          }
        }
    "#},
    );
    for (name, spec) in [
        ("clover", "catalog:"),
        ("reed", "catalog:"),
        ("rush", "^0.1.0"),
    ] {
        let manifest = serde_json::json!({
            "name": name,
            "dependencies": {"picocolors": "^0.2.1", "yocto-queue": spec}
        });
        fixture.write(&format!("buds/{name}/package.json"), &manifest.to_string());
    }
    seed_lock(&fixture, FREEZE);
    let report = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert!(report.ok(), "{report:?}");
    assert_pnpm_lock_current(&report);
    let after = fixture.read_bytes("pnpm-lock.yaml");
    for importer in [".", "buds/clover", "buds/reed", "buds/rush"] {
        let landed = importer_version(&after, importer, "picocolors");
        assert!(
            landed
                .as_deref()
                .is_some_and(|version| version.starts_with("1.")),
            "{importer}: {landed:?}, {report:?}"
        );
    }
    for (name, entry) in [
        ("yocto-queue", "catalog.yocto-queue"),
        ("camelcase", "catalogs.summer.camelcase"),
        (
            "escape-string-regexp",
            "patchedDependencies[escape-string-regexp@4.0.0]",
        ),
        ("ansi-regex", "overrides[ansi-regex]"),
        ("color-name", "overrides[color-convert>color-name]"),
    ] {
        let detail = report.skip_detail_for(name).unwrap_or_default();
        assert!(
            detail.contains("pnpm-workspace.yaml") && detail.contains(entry),
            "{name}: {report:?}"
        );
    }
    assert_bare_pnpm_accepts_the_lock(&fixture, "verify-importers")
}

#[test]
fn an_override_that_follows_a_pin_moves_with_an_authorized_downgrade() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write(
        "package.json",
        r#"{"name":"birch","private":true,"dependencies":{"chalk":"4.1.2"}}"#,
    );
    fixture.write(
        "pnpm-workspace.yaml",
        indoc! {"
        overrides:
          chalk: $chalk
    "},
    );
    seed_lock(&fixture, CARET_SPELLING_SEED);
    let fixed = fixture.cooldown_json(&[
        "fix",
        "--strict",
        "--downgrade-pinned",
        "--freeze",
        HIDDEN_PIN_FIX_FREEZE,
    ]);
    assert!(fixed.ok(), "{fixed:#?}");
    assert_eq!(
        importer_version(&fixture.read_bytes("pnpm-lock.yaml"), ".", "chalk").as_deref(),
        Some("4.1.1"),
        "{fixed:#?}"
    );
    assert_eq!(fixed.skip_detail_for("chalk"), None);
    assert_bare_pnpm_accepts_the_lock(&fixture, "verify-reference")
}

#[test]
fn a_mixed_catalog_bound_allows_the_current_line_as_the_only_upgrade() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write(
        "pnpm-workspace.yaml",
        indoc! {"
        packages: ['grove']
        catalog:
          nanoid: ^3.1.0
    "},
    );
    fixture.write(
        "package.json",
        r#"{"name":"aspen","private":true,"dependencies":{"nanoid":"catalog:"}}"#,
    );
    fixture.write(
        "grove/package.json",
        r#"{"name":"grove","dependencies":{"nanoid":"^3.1.0"}}"#,
    );
    seed_lock(&fixture, CARET_SPELLING_SEED);
    let report = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert!(report.ok(), "{report:?}");
    assert!(
        report
            .skipped_reasons_for("nanoid")
            .contains("declared_bound_held"),
        "{report:?}"
    );
    let landed = report
        .applied_change_for("nanoid")
        .expect("current-line upgrade");
    assert_eq!(landed.to, "3.3.7", "{report:?}");
    let lock = fixture.read_bytes("pnpm-lock.yaml");
    for importer in [".", "grove"] {
        let version = importer_version(&lock, importer, "nanoid");
        assert_eq!(version.as_ref(), Some(&landed.to), "{importer}: {report:?}");
    }
    assert_bare_pnpm_accepts_the_lock(&fixture, "verify-importers")
}

/// A flag or a looser requirement cannot move a copy that the workspace holds.
#[test]
fn workspace_holds_take_precedence_over_pins_and_major_limits() {
    skip_if_missing!("pnpm");
    let fixture = Fixture::pnpm().tag_independent();
    let manifest = serde_json::json!({
        "name": "dune", "private": true,
        "dependencies": {
            "is-number": "catalog:", "camelcase": "catalog:",
            "ansi-regex": "6.0.1", "picocolors": "1.0.0", "kleur": "^3.0.3"
        }
    });
    fixture.write("package.json", &manifest.to_string());
    fixture.write(
        "pnpm-workspace.yaml",
        indoc! {"
            catalog:
              is-number: 6.0.0
              camelcase: 6.3.0
            overrides:
              ansi-regex: 6.0.1
        "},
    );
    fixture.write(
        "cooldown.toml",
        indoc! {"
            [tool.pnpm.package.camelcase]
            max-major = 6
        "},
    );
    seed_lock(&fixture, SCALE_FREEZE);
    let report = fixture.cooldown_json(&["upgrade", "--strict", "--freeze", SCALE_FREEZE]);
    assert!(report.ok(), "{report:?}");
    assert_eq!(report.summary_applied(), 0, "{report:?}");
    assert_eq!(report.summary_skipped(), 5, "{report:?}");
    for (name, reason, detail) in [
        ("is-number", "not_eligible", "catalog.is-number"),
        ("camelcase", "not_eligible", "catalog.camelcase"),
        ("ansi-regex", "not_eligible", "overrides[ansi-regex]"),
        ("picocolors", "pin_held", "pinned to exactly 1.0.0"),
        ("kleur", "needs_major", "needs --major"),
    ] {
        assert!(
            report.skipped_reasons_for(name).contains(reason),
            "{name}: {report:?}"
        );
        let message = report.skip_detail_for(name).unwrap_or_default();
        assert!(message.contains(detail), "{name}: {message}");
    }
}

/// The run itself ends what two entries seem to hold. is-odd 3 starts to use the patched release,
/// so the patch stays in use wherever the root moves. The root leaves the copy of ansi-regex
/// that the override gives strip-ansi.
#[test]
fn an_entry_that_holds_no_more_after_the_run_does_not_explain_a_row() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let fixture = Fixture::pnpm().tag_independent();
    fixture.write(
        "ink.patch",
        indoc! {"
            diff --git a/index.js b/index.js
            --- a/index.js
            +++ b/index.js
            @@ -1 +1,2 @@
             /*!
            +
        "},
    );
    fixture.write(
        "pnpm-workspace.yaml",
        indoc! {"
            patchedDependencies:
              is-number@6.0.0: ink.patch
            overrides:
              strip-ansi>ansi-regex: 5.0.0
        "},
    );
    fixture.write(
        "cooldown.toml",
        indoc! {"
            [tool.pnpm.package.ansi-regex]
            max-major = 5
        "},
    );
    // The first lock puts the root on 5.0.0, and the range keeps it there until the upgrade.
    for ansi_regex in ["5.0.0", "^5.0.0"] {
        let manifest = serde_json::json!({
            "name": "dune", "private": true,
            "dependencies": {
                "is-number": "6.0.0", "is-odd": "^2.0.0",
                "ansi-regex": ansi_regex, "strip-ansi": "6.0.1"
            }
        });
        fixture.write("package.json", &manifest.to_string());
        seed_lock(&fixture, SCALE_FREEZE);
    }
    let report = fixture.cooldown_json(&["upgrade", "--major", "--freeze", SCALE_FREEZE]);
    assert!(report.ok(), "{report:?}");
    for name in ["is-odd", "ansi-regex"] {
        assert!(report.applied_names().contains(name), "{name}: {report:?}");
    }
    for (name, reason) in [
        ("is-number", "pinned to exactly 6.0.0"),
        ("ansi-regex", "max-major"),
    ] {
        let detail = report.skip_detail_for(name).unwrap_or_default();
        assert!(detail.contains(reason), "{name}: {detail}");
    }
    assert_bare_pnpm_accepts_the_lock(&fixture, "entries that hold no more")
}

const SCALE_FREEZE: &str = "2025-03-01T00:00:00Z";
const SCALE_UPGRADES: &[(&str, &str, &str)] = &[
    ("kleur", "3.0.3", "4.1.5"),
    ("picocolors", "0.2.1", "1.1.1"),
    ("camelcase", "6.3.0", "8.0.0"),
    ("nanoid", "4.0.2", "5.1.2"),
    ("p-try", "2.2.0", "3.0.0"),
    ("is-stream", "3.0.0", "4.0.1"),
    ("is-unicode-supported", "1.3.0", "2.1.0"),
    ("ansi-styles", "5.2.0", "6.2.1"),
    ("has-flag", "4.0.0", "5.0.1"),
];

fn large_workspace(members: &[(&str, &str, &str)]) -> Fixture {
    let fixture = Fixture::pnpm().tag_independent();
    let root = serde_json::json!({
        "name": "starchart", "private": true,
        "dependencies": {
            "@vue/compiler-dom": "3.5.12",
            "react": "^18.2.0",
            "use-sync-external-store": "1.2.2",
            "ansi-regex": "^6.0.1",
            "escape-string-regexp": "^4.0.0",
            "yocto-queue": "catalog:"
        }
    });
    fixture.write("package.json", &root.to_string());
    for (index, &(name, from, _)) in members.iter().enumerate() {
        let manifest = serde_json::json!({
            "name": format!("quartz-{index}"),
            "private": true,
            "dependencies": { (name): format!("^{from}"), "source-map-js": "^1.2.1" }
        });
        let path = format!("stones/quartz-{index}/package.json");
        fixture.write(&path, &manifest.to_string());
    }
    let patch = indoc! {"
        diff --git a/index.js b/index.js
        --- a/index.js
        +++ b/index.js
        @@ -1 +1,2 @@
         'use strict';
        +
    "};
    fixture.write("ink.patch", patch);
    let workspace = indoc! {"
        packages: ['stones/*']
        catalog:
          yocto-queue: 0.1.0
        patchedDependencies:
          escape-string-regexp@4.0.0: ink.patch
        overrides:
          ansi-regex: 6.0.1
    "};
    // compiler-dom pins compiler-core, whose ^1.2.0 can resolve either copy.
    // Re-resolving it can drop the older copy even when the compiler itself stays put.
    let seed = formatdoc! {r#"
        {workspace}
          "@vue/compiler-core>source-map-js": 1.2.0
          react: 18.2.0
    "#};
    fixture.write("pnpm-workspace.yaml", &seed);
    seed_lock(&fixture, SCALE_FREEZE);
    fixture.write("pnpm-workspace.yaml", workspace);
    seed_lock(&fixture, SCALE_FREEZE);
    fixture
}

/// A held compiler and a peer that allows React 18 but excludes 19 must leave every
/// independent major upgrade intact across the workspace.
#[test]
fn large_workspace_lands_every_independent_upgrade() -> eyre::Result<()> {
    skip_if_missing!("pnpm", Ok(()));
    let members = SCALE_UPGRADES.repeat(12);
    let fixture = large_workspace(&members);
    let releases = pnpm_releases(&fixture.read_bytes("pnpm-lock.yaml"));
    for version in ["1.2.0", "1.2.1"] {
        assert!(releases.contains(&("source-map-js".into(), version.into())));
    }

    let args = ["upgrade", "--major", "--freeze", SCALE_FREEZE];
    let first = fixture.cooldown_json(&args);
    assert!(first.ok(), "{first:?}");
    let lock = fixture.read_bytes("pnpm-lock.yaml");
    for (index, &(name, _, to)) in members.iter().enumerate() {
        let member = format!("stones/quartz-{index}");
        let bytes = fixture.read_bytes(&format!("{member}/package.json"));
        let manifest: serde_json::Value = serde_json::from_slice(&bytes)?;
        let version = importer_version(&lock, &member, name);
        assert_eq!(manifest["dependencies"][name], format!("^{to}"), "{member}");
        assert_eq!(version.as_deref(), Some(to), "{member} {name}");
    }
    for &(name, from, to) in SCALE_UPGRADES {
        let expected = ChangeVersions::new(from, to);
        assert_eq!(first.applied_change_for(name), Some(expected), "{name}");
    }
    // The existing caret already admits the newest React 18 release.
    let root: serde_json::Value = serde_json::from_slice(&fixture.read_bytes("package.json"))?;
    assert_eq!(root["dependencies"]["react"], "^18.2.0");
    let react = importer_version(&lock, ".", "react");
    assert_eq!(react.as_deref(), Some("18.3.1"));
    let fallback = ChangeVersions::new("18.2.0", "18.3.1");
    assert_eq!(first.applied_change_for("react"), Some(fallback));

    assert_bare_pnpm_accepts_the_lock(&fixture, "large workspace")?;
    let check = fixture.cooldown_json(&["check", "--freeze", SCALE_FREEZE]);
    assert!(check.ok(), "{check:?}");
    assert!(check.summary_checked() > 0, "{check:?}");
    assert_eq!(check.summary_violations(), 0);

    let files = support::project_files(fixture.root());
    let second = fixture.cooldown_json(&args);
    assert!(second.ok(), "{second:?}");
    assert_eq!(second.summary_applied(), 0, "{second:?}");
    assert!(
        files == support::project_files(fixture.root()),
        "second upgrade changed files"
    );
    let old_copy = pnpm_releases(&lock).contains(&("source-map-js".into(), "1.2.0".into()));
    for report in [&first, &second] {
        assert!(report.skipped_reasons_for("react").contains("peer_held"));
        let mut holds = vec![
            ("react", "use-sync-external-store@1.2.2 requires react@"),
            ("use-sync-external-store", "pinned to exactly 1.2.2"),
            (
                "escape-string-regexp",
                "patchedDependencies[escape-string-regexp@4.0.0]",
            ),
            ("yocto-queue", "catalog.yocto-queue"),
            ("@vue/compiler-dom", "pinned to exactly 3.5.12"),
            ("@vue/compiler-core", "@vue/compiler-dom still binds it"),
            ("@vue/shared", "@vue/compiler-core still binds it"),
            // pnpm records the override as the specifier, but the manifest allows 6.1.0.
            ("ansi-regex", "overrides[ansi-regex]"),
        ];
        if old_copy {
            holds.push(("source-map-js", "declares source-map-js too"));
        }
        assert_eq!(report.summary_skipped(), holds.len() as u64, "{report:?}");
        for (name, reason) in holds {
            let detail = report.skip_detail_for(name).unwrap_or_default();
            assert!(detail.contains(reason), "{name}: {detail}");
        }
    }
    Ok(())
}
