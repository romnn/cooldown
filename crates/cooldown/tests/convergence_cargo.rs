//! End-to-end convergence tests that drive the REAL `cargo` resolver against fixtures generated on
//! the fly in temp dirs. These guard the cargo adapter's whole-graph re-resolve: the adapter
//! applies all of a project's planned `--precise` pins as one logical unit (one `cargo update` per
//! pin) and builds the report from the full before/after `Cargo.lock` diff, so a candidate can
//! never silently move another node and a converged graph re-applies to a byte-stable fixed point.
//!
//! # Determinism
//!
//! Unlike uv, cargo has **no** publish-date cutoff flag (no `--exclude-newer`), so the window cannot
//! be handed to cargo. cooldown realizes it out-of-band: the crates.io sparse index supplies each
//! version's immutable publish time, the core computes each crate's newest-within-window target, and
//! the adapter pins that as a concrete `cargo update --precise <version>`. Every test pins the
//! resolution clock with `--freeze <FREEZE>` (an absolute cutoff the core applies to the index
//! publish times), so the set of matured versions — and therefore the precise targets cooldown
//! computes — is reproducible from crates.io's immutable history.
//!
//! A precise pin still lets cargo float the target's dependencies to whatever crates.io published
//! since, so every fixture also carries a [`CargoAsOf`]: its seed horizon fixes the starting lock,
//! and its run horizon fixes what cooldown's own cargo runs can float to.
//! A fixture seeded at "newest" takes the instant its scenario was written; one that needs specific
//! versions takes an instant at which they were the newest, instead of resolving the newest and
//! rolling crates back.
//! Most assertions check INVARIANTS (convergence, no-silent-change, cross-command agreement).
//! The focused `clap` regression below hard-pins historical immutable crates.io versions to
//! recreate a specific float-up/hold-back failure.
//!
//! # The conflict
//!
//! The fixture pins a shared transitive (`serde_derive`) to an exact `=` version via one direct dep
//! while another direct dep (`serde`) wants to move forward. Cargo coexists distinct majors but a
//! single-major `=`-pin caps the shared node: raising one side regresses the other. The whole-graph
//! batched re-resolve adopts the maximal consistent set under the freeze cutoff and reports every net
//! move — the held candidate names the crate whose `=`-pin blocks it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration-test code; a failing assertion or missing fixture SHOULD panic (clippy.toml allows unwrap/expect/panic in tests)"
)]

mod support;

use indoc::{formatdoc, indoc};
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf, Prefix};
use support::{
    CargoAsOf, ChangeVersions, Envelope, Fixture, REGISTRY_HISTORY, changed_packages,
    toml_lock_entries, toml_lock_pins,
};

/// The absolute resolution cutoff. crates.io's release history before this instant is immutable, so
/// the matured-version set — and the precise targets cooldown computes — reproduce forever.
const FREEZE: &str = "2024-06-01T00:00:00Z";

/// A later cutoff used only to seed a genuinely too-fresh starting lock for the `fix` test: deps
/// resolved against this newer instant are younger than `FREEZE`, so evaluating them under
/// `--freeze FREEZE` flags them as cooldown violations to mature down.
const FREEZE_LATER: &str = "2025-06-01T00:00:00Z";

/// The conflict fixture manifest. `serde` is a direct dep free to move forward within 1.x; the
/// dummy crate `cd-pin` re-exports an exact `=` pin on `serde_derive` (serde's proc-macro sibling),
/// so the shared `serde_derive` node is capped and raising `serde` would regress it — the
/// mutual-exclusion path. `log` is a loose-floor direct dep that gives `fix` an older matured target
/// to roll back to.
const ROOT_MANIFEST: &str = indoc! {r#"
    [workspace]
    members = ["crates/app", "crates/cd-pin"]
    resolver = "2"
"#};

const APP_MANIFEST: &str = indoc! {r#"
    [package]
    name = "app"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    serde = { version = "1", features = ["derive"] }
    log = "0.4"
    cd-pin = { path = "../cd-pin" }
"#};

/// A tiny in-workspace crate that imposes an exact `=` pin on `serde_derive`, the shared transitive
/// that both it and `serde`'s `derive` feature pull in. The pin caps the shared single-major node so
/// the resolver cannot freely raise it — reproducing the ping-pong the lock-diff report guards.
const PIN_MANIFEST: &str = indoc! {r#"
    [package]
    name = "cd-pin"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    serde_derive = "=1.0.180"
"#};

/// The horizon of the conflict fixture: the instant its scenario was written, so the seed is the
/// "newest" lock of that day, far fresher than [`FREEZE`].
const CONFLICT_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2026-06-23T02:33:03Z",
    run: "2026-06-23T02:33:03Z",
};

/// Seed a `Cargo.lock` by resolving the fixture with the real cargo as of [`CONFLICT_AS_OF`], the
/// "newest" of that day; cooldown then re-resolves to the freeze-bounded targets it computes from
/// the index.
/// The `fix` test relies on that seed being far fresher than [`FREEZE`], so the freeze classifies
/// its deps too-fresh.
fn seed_lock(fixture: &Fixture) {
    fixture
        .write("Cargo.toml", ROOT_MANIFEST)
        .write("crates/app/Cargo.toml", APP_MANIFEST)
        .write("crates/app/src/lib.rs", "")
        .write("crates/cd-pin/Cargo.toml", PIN_MANIFEST)
        .write("crates/cd-pin/src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
}

fn conflict_fixture() -> Fixture {
    let fixture = Fixture::cargo(CONFLICT_AS_OF);
    seed_lock(&fixture);
    fixture
}

const FLOATED_TRANSITIVE_FREEZE: &str = "2026-06-20T00:00:00Z";

/// The seed is the newest graph between clap 4.5.55 (2026-01-27) and 4.5.56, with quote at 1.0.44
/// (2026-01-23, before 1.0.45 on 2026-03-03); the run sees quote 1.0.46 (2026-06-22), the too-fresh
/// release cargo floats quote to once clap moves.
const FLOATED_TRANSITIVE_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2026-01-28T00:00:00Z",
    run: "2026-06-27T15:38:46Z",
};

const FLOATED_TRANSITIVE_MANIFEST: &str = indoc! {r#"
    [package]
    name = "cargo-floated-transitive"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    clap = { version = "4", features = ["derive"] }
"#};

fn floated_transitive_fixture() -> Fixture {
    let fixture = Fixture::cargo(FLOATED_TRANSITIVE_AS_OF);
    fixture
        .write("Cargo.toml", FLOATED_TRANSITIVE_MANIFEST)
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    fixture
}

#[test]
fn policy_isolation_retries_a_target_with_its_verified_companion() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(CargoAsOf {
        seed: "2026-10-25T00:00:00Z",
        run: "2026-12-03T02:00:00Z",
    });
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [package]
                name = "cargo-policy-isolation-companions"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                clap = { version = "4.6", features = ["derive"] }
                nix = "0.31"
                syn = "3"
                wezterm-blob-leases = "=0.1.1"
            "#},
        )
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    let before = fixture.read_bytes("Cargo.lock");
    for (name, version) in [
        ("clap", "4.6.7"),
        ("nix", "0.31.3"),
        ("syn", "3.0.9"),
        ("mac_address", "1.2.1"),
    ] {
        let versions = cargo_lock_versions_of(name, &before);
        assert!(
            versions.contains(&version.to_owned()),
            "expected {name} {version} in seed, found {versions:?}; {REGISTRY_HISTORY}"
        );
    }

    // clap 4.6.8 needs syn 3.0.10. The next nix major floats mac_address above the
    // cutoff, so the first trial rolls back and isolation tries clap before syn.
    // nix then takes the newest release of its current line instead.
    let upgrade = fixture.cooldown_json(&[
        "upgrade",
        "--major",
        "--freeze",
        "2026-11-19T17:10:48Z",
        "--concurrency",
        "1",
        "-p",
        "clap",
        "-p",
        "nix",
        "-p",
        "syn",
    ]);
    assert_eq!(upgrade.summary_errors(), 0);
    assert_eq!(upgrade.summary_skipped(), 1);
    let after = fixture.read_bytes("Cargo.lock");
    for (name, from, to) in [
        ("clap", "4.6.7", "4.6.8"),
        ("syn", "3.0.9", "3.0.10"),
        ("nix", "0.31.3", "0.31.4"),
    ] {
        assert_eq!(
            upgrade.applied_change_for(name),
            Some(ChangeVersions::new(from, to))
        );
        let versions = cargo_lock_versions_of(name, &after);
        assert!(versions.contains(&to.to_owned()), "{name}: {versions:?}");
        assert!(!versions.contains(&from.to_owned()), "{name}: {versions:?}");
    }
    assert_eq!(
        upgrade.skipped_reasons_for("nix"),
        ["transitive_in_cooldown".to_owned()].into_iter().collect()
    );
    assert_eq!(
        upgrade.skipped_offending_for("nix").as_deref(),
        Some("mac_address")
    );
    assert_eq!(cargo_lock_versions_of("mac_address", &after), ["1.2.1"]);
}

/// The cutoff admits the paired `jsonschema` / `referencing` 0.46.6 releases from 2026-06-23,
/// while excluding their paired 0.46.7 releases from 2026-06-30.
const INVALIDATED_PIN_FREEZE: &str = "2026-06-29T00:00:00Z";

/// The instant the scenario was written: the run sees `referencing` 0.46.10 (2026-07-05), the
/// newest 0.46 release the jsonschema pin floats it to.
const INVALIDATED_PIN_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2026-07-13T22:10:34Z",
    run: "2026-07-13T22:10:34Z",
};

const INVALIDATED_PIN_SEED_MANIFEST: &str = indoc! {r#"
    [package]
    name = "cargo-invalidated-pin"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    jsonschema = { version = "=0.46.5", default-features = false }
    referencing = "=0.46.5"
"#};

const INVALIDATED_PIN_MANIFEST: &str = indoc! {r#"
    [package]
    name = "cargo-invalidated-pin"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    jsonschema = { version = "0.46", default-features = false }
    referencing = "0.46"
"#};

fn invalidated_pin_fixture() -> Fixture {
    let fixture = Fixture::cargo(INVALIDATED_PIN_AS_OF);
    fixture
        .write("Cargo.toml", INVALIDATED_PIN_SEED_MANIFEST)
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    // Widening the exact seed requirements keeps the lock current while making both packages
    // eligible direct upgrade candidates.
    fixture.write("Cargo.toml", INVALIDATED_PIN_MANIFEST);
    fixture
}

#[test]
fn upgrade_stabilizes_a_planned_pin_moved_by_an_earlier_pin() {
    skip_if_missing!("cargo");
    let fixture = invalidated_pin_fixture();
    let seeded = fixture.read_bytes("Cargo.lock");
    for crate_name in ["jsonschema", "referencing"] {
        assert_eq!(
            cargo_lock_versions_of(crate_name, &seeded),
            vec!["0.46.5".to_owned()],
            "the fixture must seed {crate_name} at the shared source version; {REGISTRY_HISTORY}"
        );
    }

    // A single fetch at a time preserves the sorted jsonschema-before-referencing plan order. The
    // jsonschema pin makes Cargo float referencing before its own planned pin is attempted.
    let upgrade = fixture.cooldown_json(&[
        "upgrade",
        "--strict",
        "--freeze",
        INVALIDATED_PIN_FREEZE,
        "--concurrency",
        "1",
        "--package",
        "jsonschema",
        "--package",
        "referencing",
    ]);

    assert_eq!(
        upgrade.changes_for("jsonschema"),
        vec![ChangeVersions::new("0.46.5", "0.46.6")],
        "jsonschema must have one baseline-to-final report row"
    );
    assert_eq!(
        upgrade.changes_for("referencing"),
        vec![ChangeVersions::new("0.46.5", "0.46.6")],
        "referencing must not retain a false skip or its transient 0.46.10 position"
    );
    assert_eq!(
        upgrade.applied_names(),
        ["jsonschema".to_owned(), "referencing".to_owned()]
            .into_iter()
            .collect(),
        "both planned targets must be applied"
    );
    assert!(
        upgrade.downgraded_names().is_empty(),
        "both baseline-to-final changes are upgrades"
    );
    assert!(
        upgrade.skipped_reasons_for("referencing").is_empty(),
        "a target present in the final graph is not a resolver conflict"
    );
    assert_eq!(upgrade.summary_applied(), 2);
    assert_eq!(upgrade.summary_skipped(), 0);
    assert_eq!(upgrade.summary_errors(), 0);
    assert!(
        upgrade.ok(),
        "--strict must succeed when every planned target reached the final graph"
    );

    let lock_after = fixture.read_bytes("Cargo.lock");
    for crate_name in ["jsonschema", "referencing"] {
        assert_eq!(
            cargo_lock_versions_of(crate_name, &lock_after),
            vec!["0.46.6".to_owned()],
            "{crate_name} must land exactly on the newest release admitted by the freeze; {REGISTRY_HISTORY}"
        );
    }

    // The stabilized result is a fixed point, not a report-only correction.
    let second = fixture.cooldown_json(&[
        "upgrade",
        "--strict",
        "--freeze",
        INVALIDATED_PIN_FREEZE,
        "--package",
        "jsonschema",
        "--package",
        "referencing",
    ]);
    assert!(second.ok(), "the fixed-point strict run must succeed");
    assert_eq!(second.summary_applied(), 0);
    assert_eq!(second.summary_skipped(), 0);
    assert_eq!(lock_after, fixture.read_bytes("Cargo.lock"));
}

/// The cutoff admits the `wasm-bindgen` 0.2.105 family from 2025-10-27, while excluding 0.2.106
/// from 2025-11-28.
const DROPPED_PIN_FREEZE: &str = "2025-10-28T00:00:00Z";

/// The seed is the newest graph before the 0.2.105 family, where `wasm-bindgen-backend` 0.2.104,
/// the backend's last release, pins `wasm-bindgen-shared = "=0.2.104"`.
/// The run sees the 0.2.105 family, whose `wasm-bindgen-macro-support` no longer requires the
/// backend.
const DROPPED_PIN_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2025-10-01T00:00:00Z",
    run: DROPPED_PIN_FREEZE,
};

const DROPPED_PIN_MANIFEST: &str = indoc! {r#"
    [package]
    name = "cargo-dropped-pin"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    wasm-bindgen = "0.2"
    wasm-bindgen-shared = "0.2"
"#};

/// A declared crate a third-party crate pins exactly moves with the declared driver whose target
/// drops that crate from the graph, and `outdated` offers both targets beforehand (#165).
#[test]
fn upgrade_moves_a_declared_crate_past_the_pin_its_driver_drops() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(DROPPED_PIN_AS_OF);
    fixture
        .write("Cargo.toml", DROPPED_PIN_MANIFEST)
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    let seeded = fixture.read_bytes("Cargo.lock");
    for crate_name in [
        "wasm-bindgen",
        "wasm-bindgen-shared",
        "wasm-bindgen-backend",
    ] {
        assert_eq!(
            cargo_lock_versions_of(crate_name, &seeded),
            vec!["0.2.104".to_owned()],
            "the fixture must seed {crate_name} at 0.2.104; {REGISTRY_HISTORY}"
        );
    }
    let declared: BTreeSet<String> = ["wasm-bindgen", "wasm-bindgen-shared"]
        .map(str::to_owned)
        .into();

    let outdated = fixture.cooldown_json(&["outdated", "--freeze", DROPPED_PIN_FREEZE]);
    assert_eq!(
        outdated.outdated_with_status("adoptable"),
        declared,
        "outdated must offer both declared targets the upgrade lands"
    );

    let upgrade = fixture.cooldown_json(&["upgrade", "--strict", "--freeze", DROPPED_PIN_FREEZE]);
    for crate_name in &declared {
        assert_eq!(
            upgrade.changes_for(crate_name),
            vec![ChangeVersions::new("0.2.104", "0.2.105")],
            "{crate_name} must move to the newest release the freeze admits"
        );
    }
    assert!(
        declared.is_subset(&upgrade.applied_names()),
        "both declared targets must be applied"
    );
    assert_eq!(upgrade.summary_skipped(), 0);
    assert!(upgrade.ok(), "--strict must succeed when both targets land");

    let lock_after = fixture.read_bytes("Cargo.lock");
    for crate_name in &declared {
        assert_eq!(
            cargo_lock_versions_of(crate_name, &lock_after),
            vec!["0.2.105".to_owned()],
            "{crate_name} must land on 0.2.105; {REGISTRY_HISTORY}"
        );
    }
    assert!(
        cargo_lock_versions_of("wasm-bindgen-backend", &lock_after).is_empty(),
        "the 0.2.105 family drops the pinning backend"
    );
}

#[test]
fn upgrade_converges_to_a_fixed_point() {
    skip_if_missing!("cargo");
    let fixture = conflict_fixture();

    // First upgrade: cooldown re-resolves the whole graph under the freeze cutoff, applying every
    // planned precise pin in one batched pass and reporting the full lock diff.
    let first = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(
        first.ok(),
        "first upgrade should succeed: {}",
        fixture
            .cooldown(&["upgrade", "--freeze", FREEZE])
            .stderr_str()
    );
    assert_eq!(
        first.lock_status(),
        Some("current"),
        "first upgrade re-locks"
    );
    let lock_after_first = fixture.read_bytes("Cargo.lock");

    // Second upgrade: already at the fixed point, so nothing moves and the lock is byte-identical.
    let second = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert_eq!(
        second.summary_applied(),
        0,
        "second upgrade must be a no-op (fixed point)"
    );
    let lock_after_second = fixture.read_bytes("Cargo.lock");
    assert_eq!(
        lock_after_first, lock_after_second,
        "lock must be byte-identical across the two converged runs"
    );
}

#[test]
fn upgrade_reports_every_moved_version_no_silent_change() {
    skip_if_missing!("cargo");
    let fixture = conflict_fixture();

    let lock_before = fixture.read_bytes("Cargo.lock");
    let report = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(report.ok(), "upgrade should succeed");
    let lock_after = fixture.read_bytes("Cargo.lock");

    // The set of crates whose pinned version changed in the lock, computed independently of the
    // report, must equal the report's applied set — every collateral move surfaced, never silent.
    let moved_in_lock = changed_packages(&lock_before, &lock_after, toml_lock_pins);
    let reported = report.applied_names();
    assert_eq!(
        reported, moved_in_lock,
        "report set must equal the lock-diff set (no silent change): reported={reported:?}, lock-diff={moved_in_lock:?}"
    );
}

/// The cutoff admits `rand_core` 0.6.4 (2022-09-15) as matured, while the exact-pinned parent
/// `rand 0.8.5` (2022-02-14) keeps the direct layer inert.
const TRANSITIVE_ADVANCE_FREEZE: &str = "2023-01-01T00:00:00Z";

/// The seed is the newest graph after `rand` 0.8.5 (2022-02-14) and before `rand_core` 0.6.4
/// (2022-09-15), which holds the undeclared transitive at 0.6.3; the run horizon is the instant the
/// scenario was written.
const TRANSITIVE_ADVANCE_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2022-06-01T00:00:00Z",
    run: "2026-08-10T15:19:20Z",
};

const TRANSITIVE_ADVANCE_MANIFEST: &str = indoc! {r#"
    [package]
    name = "cargo-transitive-advance"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    rand = "=0.8.5"
"#};

fn transitive_advance_fixture() -> Fixture {
    let fixture = Fixture::cargo(TRANSITIVE_ADVANCE_AS_OF);
    fixture
        .write("Cargo.toml", TRANSITIVE_ADVANCE_MANIFEST)
        .write("src/lib.rs", "");
    // The seed horizon holds the undeclared transitive behind its line's newest: rand_core 0.6.3
    // (2021-06-15), with 0.6.4 matured under the freeze.
    // The exact-pinned parent never plans, so nothing drags the line — the standalone shape only
    // graph-wide transitive advance can move.
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    fixture
}

#[test]
fn upgrade_advances_a_matured_transitive_no_direct_pin_drags() {
    skip_if_missing!("cargo");
    let fixture = transitive_advance_fixture();
    let lock_before = fixture.read_bytes("Cargo.lock");
    assert_eq!(
        cargo_lock_versions_of("rand_core", &lock_before),
        vec!["0.6.3".to_owned()],
        "the seed horizon must hold the behind transitive; {REGISTRY_HISTORY}"
    );

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", TRANSITIVE_ADVANCE_FREEZE]);
    assert!(upgrade.ok(), "upgrade should succeed");
    assert!(
        upgrade.applied_names().contains("rand_core"),
        "the transitive advance must be its own applied row, got {:?}",
        upgrade.applied_names()
    );
    assert!(
        !upgrade.applied_names().contains("rand"),
        "the exact-pinned parent must not move"
    );
    let lock_after = fixture.read_bytes("Cargo.lock");
    assert_eq!(
        cargo_lock_versions_of("rand_core", &lock_after),
        vec!["0.6.4".to_owned()],
        "rand_core advances to the newest release matured under the freeze; {REGISTRY_HISTORY}"
    );
    assert_eq!(
        cargo_lock_versions_of("rand", &lock_after),
        vec!["0.8.5".to_owned()],
        "the exact pin stays"
    );

    // Converged: a second run under the same freeze plans nothing new for the line.
    let second = fixture.cooldown_json(&["upgrade", "--freeze", TRANSITIVE_ADVANCE_FREEZE]);
    assert!(second.ok(), "converged re-run should succeed");
    assert!(
        !second.applied_names().contains("rand_core"),
        "a converged line re-applies to a fixed point, got {:?}",
        second.applied_names()
    );
}

/// The cutoff admits `clap` 4.5.60 (2026-02-19), whose `clap_builder` moved to `clap_lex` 1
/// with 4.5.58 (2026-02-11), and `clap_lex` 0.7.7 (2026-01-12), the newest release on the
/// seeded transitive's own line.
const SUPERSEDED_TRANSITIVE_FREEZE: &str = "2026-03-01T00:00:00Z";

/// The seed is the newest graph after `clap` 4.5.53 (2025-11-19), which binds `clap_lex` 0.7.6;
/// the run horizon is the freeze, before `clap_lex` 1.0.1 (2026-03-12), so Cargo has no younger
/// `clap_lex` 1 release to float to.
const SUPERSEDED_TRANSITIVE_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2025-11-20T00:00:00Z",
    run: SUPERSEDED_TRANSITIVE_FREEZE,
};

const SUPERSEDED_TRANSITIVE_MANIFEST: &str = indoc! {r#"
    [package]
    name = "cargo-superseded-transitive"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    clap = { version = "4", default-features = false, features = ["std"] }
"#};

/// The issue #347 shape: the plan advances the transitive `clap_lex` 0.7.6 to 0.7.7 beside the
/// in-line `clap` upgrade whose new release needs `clap_lex` 1.
/// One run lands `clap` and leaves the planned `clap_lex` line behind, with no held row, so a
/// second run has nothing left to apply.
#[test]
fn upgrade_lands_a_direct_move_that_carries_a_planned_transitive_off_its_line() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(SUPERSEDED_TRANSITIVE_AS_OF);
    fixture
        .write("Cargo.toml", SUPERSEDED_TRANSITIVE_MANIFEST)
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    let lock_before = fixture.read_bytes("Cargo.lock");
    for (name, version) in [("clap", "4.5.53"), ("clap_lex", "0.7.6")] {
        assert_eq!(
            cargo_lock_versions_of(name, &lock_before),
            vec![version.to_owned()],
            "the seed horizon must hold {name} {version}; {REGISTRY_HISTORY}"
        );
    }

    let upgrade = fixture.cooldown_json(&[
        "upgrade",
        "--strict",
        "--freeze",
        SUPERSEDED_TRANSITIVE_FREEZE,
    ]);
    assert!(upgrade.ok(), "a strict upgrade should succeed");
    assert_eq!(
        upgrade.summary_skipped(),
        0,
        "nothing is held: {:?}",
        upgrade.skipped_reasons()
    );
    let lock_after = fixture.read_bytes("Cargo.lock");
    for (name, version) in [
        ("clap", "4.5.60"),
        ("clap_builder", "4.5.60"),
        ("clap_lex", "1.0.0"),
    ] {
        assert_eq!(
            cargo_lock_versions_of(name, &lock_after),
            vec![version.to_owned()],
            "{name} lands at {version}; {REGISTRY_HISTORY}"
        );
    }
    let check = fixture.cooldown_json(&["check", "--freeze", SUPERSEDED_TRANSITIVE_FREEZE]);
    assert!(check.ok(), "the upgraded graph should pass check");

    let second = fixture.cooldown_json(&["upgrade", "--freeze", SUPERSEDED_TRANSITIVE_FREEZE]);
    assert!(second.ok(), "converged re-run should succeed");
    assert_eq!(second.summary_applied(), 0);
    assert_eq!(fixture.read_bytes("Cargo.lock"), lock_after);
}

#[test]
fn upgrade_holds_back_a_cargo_floated_transitive_instead_of_skipping() {
    skip_if_missing!("cargo");
    let fixture = floated_transitive_fixture();
    let lock_before = fixture.read_bytes("Cargo.lock");

    assert_eq!(
        cargo_lock_versions_of("clap", &lock_before),
        vec!["4.5.55".to_owned()],
        "fixture must start with a cooled clap that can move forward; {REGISTRY_HISTORY}"
    );
    assert_eq!(
        cargo_lock_versions_of("quote", &lock_before),
        vec!["1.0.44".to_owned()],
        "fixture must start with the older cooled transitive from the regression; {REGISTRY_HISTORY}"
    );

    let upgrade = fixture.cooldown_json(&[
        "upgrade",
        "--freeze",
        FLOATED_TRANSITIVE_FREEZE,
        "--package",
        "clap",
    ]);
    assert!(
        upgrade.ok(),
        "upgrade should adopt clap and reconcile quote instead of rolling back"
    );
    assert!(
        upgrade.applied_names().contains("clap"),
        "clap should be applied, got {:?}",
        upgrade.applied_names()
    );
    // Every crate requiring quote, syn and clap_derive, moved too, so no requirement survives
    // to prove quote's move: the report claims none, and lists the version the lock lost and the
    // one it gained instead, which the lock below confirms.
    assert!(
        !upgrade.applied_names().contains("quote"),
        "no surviving requirement proves quote's move, got {:?}",
        upgrade.applied_names()
    );
    let releases = upgrade.lock_releases(".");
    for quote in ["-quote 1.0.44", "+quote 1.0.45"] {
        assert!(
            releases.iter().any(|release| release == quote),
            "{releases:?}"
        );
    }
    assert!(upgrade.warnings_of_kind("unpaired_move").is_empty());
    assert!(
        !upgrade.skipped_reasons().contains("transitive_in_cooldown"),
        "a reducible floated transitive must not skip the batch: {:?}",
        upgrade.skipped_reasons()
    );

    let lock_after = fixture.read_bytes("Cargo.lock");
    assert_eq!(
        cargo_lock_versions_of("clap", &lock_after),
        vec!["4.6.1".to_owned()],
        "freeze cutoff admits clap 4.6.1 as the newest mature compatible release; {REGISTRY_HISTORY}"
    );
    assert_eq!(
        cargo_lock_versions_of("quote", &lock_after),
        vec!["1.0.45".to_owned()],
        "cargo floats quote to latest semver-compatible, but cooldown must hold it at the newest mature version; {REGISTRY_HISTORY}"
    );
}

/// The cargo horizons of the repository's example project as its documentation capture evaluates
/// it.
const EXAMPLE_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2026-06-22T00:00:00Z",
    run: "2026-06-22T00:00:00Z",
};

/// A dry run on the repository's one-package example project, as its documentation capture runs
/// it, reports each move the lock proves, such as the direct `clap`, and every crate the
/// re-resolve added to or dropped from the lock as a row of its own, never an `unpaired_move`
/// warning, and leaves the project's files as they were.
#[test]
fn a_single_package_dry_run_lists_what_its_lock_gains_and_loses() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(EXAMPLE_AS_OF);
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/polyglot/cargo");
    let files = ["Cargo.toml", "Cargo.lock", "cooldown.toml", "src/lib.rs"];
    for file in files {
        let contents = std::fs::read_to_string(example.join(file))
            .unwrap_or_else(|err| panic!("example {file}: {err}"));
        fixture.write(file, &contents);
    }
    let before: Vec<Vec<u8>> = files.iter().map(|file| fixture.read_bytes(file)).collect();

    let upgrade = fixture.cooldown_json(&[
        "upgrade",
        "--tool",
        "cargo",
        "--major",
        "--dry-run",
        "--now",
        "2026-06-22",
    ]);

    assert!(upgrade.ok(), "{:?}", upgrade.error_messages());
    // A move the member's own declaration proves
    assert_eq!(
        upgrade
            .direct_changes_for("clap")
            .iter()
            .map(|change| change.from.as_str())
            .collect::<Vec<_>>(),
        ["4.1.0"]
    );
    // The crates clap's new major line brought in and the ones it dropped
    let releases = upgrade.lock_releases(".");
    for listed in ["-os_str_bytes ", "+anstream ", "+clap_builder "] {
        assert!(
            releases.iter().any(|release| release.starts_with(listed)),
            "{listed}: {releases:?}"
        );
    }
    // The summary counts the same rows.
    let added = releases
        .iter()
        .filter(|release| release.starts_with('+'))
        .count();
    let count = |rows: usize| u64::try_from(rows).unwrap();
    assert_eq!(
        (count(added), count(releases.len() - added)),
        (upgrade.summary_added(), upgrade.summary_removed())
    );
    assert!(upgrade.meta_applied());
    assert!(upgrade.warnings_of_kind("unpaired_move").is_empty());
    let after: Vec<Vec<u8>> = files.iter().map(|file| fixture.read_bytes(file)).collect();
    assert!(
        before == after,
        "a dry run leaves the project's files alone"
    );
}

#[test]
fn outdated_agrees_with_upgrade() {
    skip_if_missing!("cargo");
    let fixture = conflict_fixture();

    // Converge first so `outdated` and `upgrade` describe the same stable state.
    fixture
        .cooldown(&["upgrade", "--freeze", FREEZE])
        .expect_success();

    let outdated = fixture.cooldown_json(&["outdated", "--freeze", FREEZE, "--transitive"]);
    let blocked = outdated.outdated_with_status("blocked");
    let adoptable = outdated.outdated_with_status("adoptable");

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE, "--dry-run"]);
    let held = upgrade.held_conflict_names();

    // Everything `upgrade` reports held, `outdated` must mark blocked. `outdated --transitive` can
    // additionally mark statically-blocked candidates (a declared bound, an exact pin) that
    // `upgrade` — even with graph-wide transitive advance — never plans, so `blocked` is a
    // superset, not a strict equal.
    assert!(
        held.is_subset(&blocked),
        "every held candidate must be blocked by outdated: held={held:?}, blocked={blocked:?}"
    );
    assert!(
        adoptable.is_disjoint(&held),
        "nothing outdated calls adoptable may be held by upgrade: adoptable={adoptable:?}, held={held:?}"
    );
}

/// regex 1.7 has no `regex-automata`; regex 1.9.3, the newest release under the freeze, requires
/// `regex-automata ^0.3.6`. Cargo's run horizon resolves that at 0.3.8 (2023-09-02), past the
/// freeze, so the reconcile matures it to 0.3.6 (2023-08-05).
const ADDED_CRATE_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2023-04-01T00:00:00Z",
    run: "2023-09-15T00:00:00Z",
};
const ADDED_CRATE_FREEZE: &str = "2023-08-10T00:00:00Z";

fn added_crate_fixture() -> Fixture {
    let fixture = Fixture::cargo(ADDED_CRATE_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [package]
                name = "cargo-added-crate"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                regex = "1.7"
            "#},
        )
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    fixture
}

/// #189: a crate the upgrade pulls into the lock, which the reconcile then matures, is not
/// reported as a downgrade from a version the user never had. Every applied version row starts
/// at a version the starting lock holds, in the real run and its dry run alike.
#[test]
fn upgrade_reports_no_move_for_a_crate_it_adds() {
    skip_if_missing!("cargo");
    let real_fixture = added_crate_fixture();
    let before = real_fixture.read_bytes("Cargo.lock");
    let start = toml_lock_entries(&before);
    assert!(
        start.iter().all(|(name, _)| name != "regex-automata"),
        "regex 1.7 must not need regex-automata yet; {REGISTRY_HISTORY}"
    );

    let real = real_fixture.cooldown_json(&["upgrade", "--freeze", ADDED_CRATE_FREEZE]);
    assert!(real.ok(), "upgrade should succeed");
    let after = toml_lock_entries(&real_fixture.read_bytes("Cargo.lock"));
    assert!(
        after.contains(&("regex-automata".to_owned(), "0.3.6".to_owned())),
        "the upgrade adds regex-automata, matured to 0.3.6; {REGISTRY_HISTORY}"
    );

    let dry_fixture = added_crate_fixture();
    let dry_before = dry_fixture.read_bytes("Cargo.lock");
    let dry = dry_fixture.cooldown_json(&["upgrade", "--freeze", ADDED_CRATE_FREEZE, "--dry-run"]);
    assert!(dry.ok(), "dry run should succeed");
    assert_eq!(
        dry_before,
        dry_fixture.read_bytes("Cargo.lock"),
        "--dry-run must leave the lock byte-identical"
    );

    let applied_moves = |report: &Envelope| -> BTreeSet<(String, String, String)> {
        report
            .items()
            .iter()
            .filter(|item| item.get("applied").and_then(serde_json::Value::as_bool) == Some(true))
            .filter(|item| item.get("edge").is_none_or(serde_json::Value::is_null))
            .filter_map(|item| {
                Some((
                    item.get("name")?.as_str()?.to_owned(),
                    item.get("from")?.as_str()?.to_owned(),
                    item.get("to")?.as_str()?.to_owned(),
                ))
            })
            .collect()
    };
    let real_moves = applied_moves(&real);
    assert!(
        real_moves
            .iter()
            .any(|(name, from, _)| name == "regex" && from == "1.7.3"),
        "the planned regex upgrade is reported, got {real_moves:?}"
    );
    let unseen: Vec<_> = real_moves
        .iter()
        .filter(|(name, from, _)| !start.contains(&(name.clone(), from.clone())))
        .collect();
    assert!(
        unseen.is_empty(),
        "every applied row starts at a version the user's lock had, got {unseen:?}"
    );
    assert_eq!(
        real_moves,
        applied_moves(&dry),
        "the dry run reports exactly the moves the real upgrade applies"
    );
}

/// serde-saphyr 0.0.16 requires `regex = ">=1.0, <1.13"`; the seed precedes regex 1.13.0
/// (2026-07-09), and 1.13.1 (2026-07-15) has matured by the freeze.
const REQUIREMENT_HOLD_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2026-07-05T00:00:00Z",
    run: "2026-08-01T00:00:00Z",
};
const REQUIREMENT_HOLD_FREEZE: &str = "2026-07-31T00:00:00Z";

fn requirement_hold_fixture() -> Fixture {
    let fixture = Fixture::cargo(REQUIREMENT_HOLD_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [package]
                name = "cargo-requirement-hold"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                serde-saphyr = "=0.0.16"
            "#},
        )
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    fixture
}

/// #198: a transitive whose newer matured release its dependent's requirement excludes is held by
/// that dependent, named in both `upgrade`'s row and `outdated`'s blocked status, rather than
/// reported with Cargo's raw refusal.
#[test]
fn a_dependents_requirement_names_the_holder_of_a_transitive() {
    skip_if_missing!("cargo");
    let fixture = requirement_hold_fixture();
    assert_eq!(
        cargo_lock_versions_of("regex", &fixture.read_bytes("Cargo.lock")),
        ["1.12.4"],
        "{REGISTRY_HISTORY}"
    );

    let upgrade =
        fixture.cooldown_json(&["upgrade", "--freeze", REQUIREMENT_HOLD_FREEZE, "--dry-run"]);
    assert!(upgrade.ok(), "upgrade --dry-run should succeed");
    assert_eq!(
        upgrade.skip_detail_for("regex").as_deref(),
        Some("held: serde-saphyr requires regex >=1.0, <1.13"),
        "the row names the dependency holding it"
    );
    assert_eq!(
        upgrade.skipped_offending_for("regex").as_deref(),
        Some("serde-saphyr")
    );

    let outdated = fixture.cooldown_json(&[
        "outdated",
        "--freeze",
        REQUIREMENT_HOLD_FREEZE,
        "--transitive",
    ]);
    assert!(
        outdated.outdated_with_status("blocked").contains("regex"),
        "outdated agrees that regex is blocked"
    );
    assert_eq!(
        outdated.item_field_str("regex", "blockedBy").as_deref(),
        Some("serde-saphyr")
    );
}

#[test]
fn upgrade_dry_run_agrees_with_real_upgrade() {
    skip_if_missing!("cargo");

    // Real upgrade converges one fixture.
    let real_fixture = conflict_fixture();
    real_fixture
        .cooldown(&["upgrade", "--freeze", FREEZE])
        .expect_success();
    let real = real_fixture.cooldown_json(&["upgrade", "--freeze", FREEZE, "--dry-run"]);
    let real_held = real.held_conflict_names();

    // Dry-run on a separate converged fixture: the held set must match and the lock is untouched.
    let dry_fixture = conflict_fixture();
    dry_fixture
        .cooldown(&["upgrade", "--freeze", FREEZE])
        .expect_success();
    let lock_before = dry_fixture.read_bytes("Cargo.lock");
    let dry = dry_fixture.cooldown_json(&["upgrade", "--freeze", FREEZE, "--dry-run"]);
    let dry_held = dry.held_conflict_names();
    let lock_after = dry_fixture.read_bytes("Cargo.lock");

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

/// The mutating commands scope their rows against a staged copy of the project, which keeps the
/// project's location, so `-C <member> upgrade` still plans that member's rows instead of
/// dropping every attributed row and reporting nothing to do.
#[test]
fn selected_upgrade_dry_run_plans_the_selected_members_rows() {
    skip_if_missing!("cargo");
    let fixture = conflict_fixture();
    let root = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE, "--dry-run"]);
    let scoped = fixture.cooldown_json_in(
        Some("crates/app"),
        &["upgrade", "--freeze", FREEZE, "--dry-run"],
    );
    assert!(scoped.ok(), "{:?}", scoped.error_messages());
    let scoped_names = scoped.item_names();
    assert!(
        !scoped_names.is_empty(),
        "the selected member's rows are planned, not dropped"
    );
    assert!(
        scoped_names.is_subset(&root.item_names()),
        "{scoped_names:?} is not within the root plan {:?}",
        root.item_names()
    );
}

#[test]
fn upgrade_skip_only_batch_rolls_back_manifest_and_lock() {
    skip_if_missing!("cargo");
    let fixture = conflict_fixture();

    let root_manifest_before = fixture.read_bytes("Cargo.toml");
    let app_manifest_before = fixture.read_bytes("crates/app/Cargo.toml");
    let lock_before = fixture.read_bytes("Cargo.lock");

    // `serde` wants to move forward under the freeze cutoff, but `cd-pin`'s exact serde_derive pin
    // blocks that target. This is a skip-only apply batch: no claimed applied change means cooldown
    // must roll back the temporary manifest widening before any post-apply graph verification.
    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE, "--package", "serde"]);
    assert!(
        upgrade.ok(),
        "skip-only upgrade should be a successful no-op: {}",
        fixture
            .cooldown(&["upgrade", "--freeze", FREEZE, "--package", "serde"])
            .stderr_str()
    );
    assert_eq!(
        upgrade.summary_applied(),
        0,
        "blocked serde target must not be reported applied"
    );
    assert_eq!(
        upgrade.summary_errors(),
        0,
        "a resolver-held target is a skip, not an environment error"
    );
    assert!(
        upgrade.held_conflict_names().contains("serde"),
        "serde must be reported as held by the resolver: held={:?}",
        upgrade.held_conflict_names()
    );
    assert_eq!(
        root_manifest_before,
        fixture.read_bytes("Cargo.toml"),
        "root manifest must be restored after the skip-only trial"
    );
    assert_eq!(
        app_manifest_before,
        fixture.read_bytes("crates/app/Cargo.toml"),
        "member manifest must be restored after the skip-only trial"
    );
    assert_eq!(
        lock_before,
        fixture.read_bytes("Cargo.lock"),
        "lock must be restored after the skip-only trial"
    );
}

#[test]
fn check_fails_closed_on_stale_lock_unless_allowed() {
    skip_if_missing!("cargo");
    let fixture = conflict_fixture();

    fixture.write(
        "crates/app/Cargo.toml",
        &format!("{APP_MANIFEST}regex = \"1\"\n"),
    );
    let stale_lock = fixture.read_bytes("Cargo.lock");

    let stale = fixture.cooldown_json(&["check", "--latest", "--package", "log"]);
    assert!(!stale.ok(), "stale lock must fail closed by default");
    assert_eq!(stale.summary_errors(), 1);
    assert!(
        stale.error_kinds().contains("stale_lock"),
        "expected a stale_lock diagnostic, got {:?}: {:?}",
        stale.error_kinds(),
        stale.error_messages()
    );
    // A repository can hold several Cargo locks, so the error must say which project's lock is
    // stale rather than only that one is.
    let root_name = fixture
        .root()
        .file_name()
        .and_then(|name| name.to_str())
        .expect("the fixture root has a name");
    assert!(
        stale
            .error_messages()
            .iter()
            .any(|message| message.contains("Cargo.lock is stale in ")
                && message.contains(root_name)),
        "the stale-lock error must name the project whose lock is stale, got {:?}",
        stale.error_messages()
    );

    let allowed = fixture.cooldown_json(&[
        "check",
        "--latest",
        "--allow-stale-lock",
        "--package",
        "log",
    ]);
    assert!(
        allowed.ok(),
        "--allow-stale-lock should downgrade the stale lock to a warning"
    );
    assert_eq!(allowed.summary_errors(), 0);
    assert!(
        allowed.warning_kinds().contains("stale_lock"),
        "expected a stale_lock warning, got {:?}",
        allowed.warning_kinds()
    );
    assert!(
        allowed
            .warning_paths()
            .iter()
            .any(|path| path.ends_with("Cargo.toml")),
        "stale-lock warning should name the manifest path, got {:?}",
        allowed.warning_paths()
    );
    assert_eq!(stale_lock, fixture.read_bytes("Cargo.lock"));

    let outdated = fixture.cooldown_json(&["outdated", "--freeze", FREEZE, "--allow-stale-lock"]);
    assert!(
        outdated.ok(),
        "outdated remains informational on a stale lock"
    );
    assert!(outdated.warning_kinds().contains("stale_lock"));
    assert_eq!(stale_lock, fixture.read_bytes("Cargo.lock"));

    let explain = fixture.cooldown(&["explain", "log"]);
    assert!(
        !explain.status.success(),
        "explain must fail closed on a stale lock"
    );
    assert_eq!(stale_lock, fixture.read_bytes("Cargo.lock"));
}

/// The instant the discovery scenarios were written; their seeds only need some lock to exist.
const DISCOVERY_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2026-09-15T03:07:06Z",
    run: "2026-09-15T03:07:06Z",
};

/// The lockless-nested seed is the newest graph between `itoa` [`LOCKLESS_ROOT_PIN`] (2023-07-15)
/// and 1.0.10 (2023-12-09), so the root has a real upgrade to plan.
const LOCKLESS_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2023-08-01T00:00:00Z",
    run: DISCOVERY_AS_OF.run,
};

/// The shape that surfaced the lockless gap: a workspace with a lock beside a cargo-fuzz-style
/// crate that declares its own `[workspace]` — so the root resolve can never cover it — and whose
/// `Cargo.lock` is gitignored, hence absent from a fresh checkout.
fn lockless_nested_workspace_fixture() -> Fixture {
    let fixture = Fixture::cargo(LOCKLESS_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [workspace]
                members = ["member"]
                resolver = "2"
            "#},
        )
        .write(
            "member/Cargo.toml",
            indoc! {r#"
                [package]
                name = "member"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                itoa = "1"
            "#},
        )
        .write("member/src/lib.rs", "")
        .write(
            "fuzz/Cargo.toml",
            indoc! {r#"
                [package]
                name = "fuzzish"
                version = "0.1.0"
                edition = "2021"

                [workspace]

                [dependencies]
                ryu = "1"
            "#},
        )
        .write("fuzz/src/lib.rs", "");
    // The seed horizon holds the root's own dependency at an immutable historical release, so the
    // root project has a real upgrade to plan while the lockless nested project is being reported
    // or skipped.
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    assert_eq!(
        cargo_lock_versions_of("itoa", &fixture.read_bytes("Cargo.lock")),
        [LOCKLESS_ROOT_PIN],
        "the seed horizon must hold the root's itoa at its historical pin; {REGISTRY_HISTORY}"
    );
    fixture
}

/// An old, immutable `itoa` release: the starting pin the lockless-nested fixture upgrades from.
const LOCKLESS_ROOT_PIN: &str = "1.0.9";

/// Assert that `envelope` carries a `stale_lock` error attributed to `project`, saying the lock is
/// missing and giving the remedy that follows generating one.
///
/// Project identity is asserted through the diagnostic's structured `project` field, which is
/// run-relative and `/`-separated everywhere; the message quotes the project's native absolute
/// path, which spells its separators differently on Windows.
fn assert_missing_lock_error(envelope: &support::Envelope, project: &str) {
    assert!(
        envelope.error_kinds().contains("stale_lock"),
        "expected a stale_lock error, got {:?}: {:?}",
        envelope.error_kinds(),
        envelope.error_messages()
    );
    assert!(
        envelope.error_projects().contains(project),
        "the stale_lock error must be attributed to {project}, got {:?}",
        envelope.error_projects()
    );
    assert!(
        envelope.error_messages().iter().any(|message| {
            message.contains("Cargo.lock is missing in") && message.contains("cooldown fix")
        }),
        "the error must say the lock is missing and give the remedy that follows generating one, \
         got {:?}",
        envelope.error_messages()
    );
}

/// A nested `[workspace]` crate with no lock is a project of its own, and one cooldown cannot
/// evaluate: it fails the gate naming itself rather than passing silently while its dependencies
/// resolve to whatever is newest at build time.
#[test]
fn a_lockless_nested_workspace_fails_the_gate_instead_of_passing_silently() {
    skip_if_missing!("cargo");
    let fixture = lockless_nested_workspace_fixture();

    let gated = fixture.cooldown(&["check", "--cargo", "--latest"]);
    assert_eq!(
        gated.status.code(),
        Some(4),
        "a project cooldown could not evaluate must fail the gate: {}",
        gated.stderr_str()
    );
    let checked = fixture.cooldown_json(&["check", "--cargo", "--latest"]);
    assert!(!checked.ok());
    assert_missing_lock_error(&checked, "fuzz");

    // `outdated --all` names everything in scope, so it shows both that the root was evaluated and
    // that the fuzz project was not silently dropped from the run.
    let listed = fixture.cooldown_json(&["outdated", "--cargo", "--all", "--freeze", FREEZE]);
    assert_eq!(
        listed.item_names(),
        ["itoa".to_string()].into_iter().collect::<BTreeSet<_>>(),
        "the root workspace's dependency is still reported"
    );
    assert_missing_lock_error(&listed, "fuzz");

    // The documented downgrade applies to an absent lock exactly as to a stale one, and says the
    // project went unevaluated rather than leaving the reader to infer it from a clean summary.
    let allowed = fixture.cooldown_json(&["check", "--cargo", "--latest", "--allow-stale-lock"]);
    assert!(
        allowed.ok(),
        "--allow-stale-lock downgrades the missing lock: {:?}",
        allowed.error_messages()
    );
    assert!(allowed.warning_kinds().contains("stale_lock"));
    assert!(
        allowed
            .warning_messages()
            .iter()
            .any(|message| message.contains("dependency evaluation was skipped")),
        "the warning must say the project went unevaluated, got {:?}",
        allowed.warning_messages()
    );

    // `--lock` is the way forward: it generates the missing lock and the gate then reads it.
    let locked = fixture.cooldown_json(&["check", "--cargo", "--latest", "--lock"]);
    assert!(
        locked.ok(),
        "check --lock must generate the missing lock and gate it: {:?} {:?}",
        locked.error_kinds(),
        locked.error_messages()
    );
    assert!(
        fixture.root().join("fuzz/Cargo.lock").is_file(),
        "--lock generates the nested project's lock"
    );
    assert_eq!(
        locked.summary_checked(),
        2,
        "both projects' dependencies are gated once the nested lock exists"
    );
}

/// The other half of cargo's ownership rule: a plain package the enclosing workspace `exclude`s is
/// no more covered by the root resolve than a nested `[workspace]` is.
#[test]
fn a_lockless_excluded_package_fails_the_gate() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(DISCOVERY_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [workspace]
                members = ["member"]
                exclude = ["tools/x"]
                resolver = "2"
            "#},
        )
        .write(
            "member/Cargo.toml",
            indoc! {r#"
                [package]
                name = "member"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                itoa = "1"
            "#},
        )
        .write("member/src/lib.rs", "")
        .write(
            "tools/x/Cargo.toml",
            indoc! {r#"
                [package]
                name = "toolx"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                ryu = "1"
            "#},
        )
        .write("tools/x/src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();

    let checked = fixture.cooldown_json(&["check", "--cargo", "--latest"]);
    assert!(!checked.ok());
    assert_missing_lock_error(&checked, "tools/x");
}
/// A repository-root package beside a `bridge/` that points at a sibling `owner/` workspace, which
/// lists both `bridge` and `bridge/child` as members from outside its own directory.
fn sibling_owner_fixture() -> Fixture {
    let fixture = Fixture::cargo(DISCOVERY_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [package]
                name = "root"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                itoa = "1"
            "#},
        )
        .write("src/lib.rs", "")
        .write(
            "owner/Cargo.toml",
            indoc! {r#"
                [workspace]
                members = ["../bridge", "../bridge/child"]
                resolver = "2"
            "#},
        )
        .write(
            "bridge/Cargo.toml",
            indoc! {r#"
                [package]
                name = "bridge"
                version = "0.1.0"
                edition = "2021"
                workspace = "../owner"

                [dependencies]
                ryu = "1"
            "#},
        )
        .write("bridge/src/lib.rs", "")
        .write(
            "bridge/child/Cargo.toml",
            indoc! {r#"
                [package]
                name = "bridge-child"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                ryu = "1"
            "#},
        )
        .write("bridge/child/src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    fixture
        .run_tool(
            "cargo",
            &["generate-lockfile", "--manifest-path", "owner/Cargo.toml"],
            &[],
        )
        .expect_success();
    fixture
}

/// Cargo's root search stops at an ancestor carrying `package.workspace` and hands everything
/// below it to the workspace that ancestor points at — even a sibling tree the upward walk would
/// never otherwise reach. `bridge/child` is a member of `owner` through `bridge`'s pointer, so it is
/// covered by `owner`'s lock and must not be detected (and fail) as a lockless project of its own.
#[test]
fn a_pointer_carrying_ancestor_hands_its_subtree_to_the_named_workspace() {
    skip_if_missing!("cargo");
    let fixture = sibling_owner_fixture();

    let listed = fixture.cooldown_json(&["outdated", "--cargo", "--all", "--freeze", FREEZE]);

    assert!(
        listed.error_kinds().is_empty(),
        "nothing here is unevaluated: {:?}",
        listed.error_messages()
    );
    // One `ryu` row, attributed to the workspace that resolves both members. A second row (or a
    // `stale_lock`) would mean `bridge/child` was detected as a lockless project of its own.
    assert_eq!(listed.item_projects_for("ryu"), vec!["owner".to_string()]);
    assert_eq!(
        listed.item_names(),
        ["itoa".to_string(), "ryu".to_string()]
            .into_iter()
            .collect::<BTreeSet<_>>()
    );
}

/// Pointing the run at `bridge` runs the project that resolves it — `owner`, whose root is a
/// sibling — not the repository-root package that merely contains the directory, whose lock says
/// nothing about it. The report is scoped to what the selected directory declares, and the lock
/// the gate reads is `owner`'s even though it lives outside the selection.
#[test]
fn selecting_a_directory_another_project_resolves_runs_that_project() {
    skip_if_missing!("cargo");
    let fixture = sibling_owner_fixture();

    let scoped = fixture.cooldown_json_in(
        Some("bridge"),
        &["outdated", "--cargo", "--all", "--freeze", FREEZE],
    );
    assert!(
        scoped.error_kinds().is_empty(),
        "{:?}",
        scoped.error_messages()
    );
    assert_eq!(
        scoped.item_names(),
        ["ryu".to_string()].into_iter().collect::<BTreeSet<_>>(),
        "only what the selected member declares, not the enclosing package's own dependency"
    );
    assert_eq!(
        scoped.item_projects_for("ryu"),
        vec!["owner".to_string()],
        "reported through the project that resolves the selection"
    );

    std::fs::remove_file(fixture.root().join("owner/Cargo.lock")).expect("remove owner lock");
    let gated = fixture.cooldown_json_in(Some("bridge"), &["check", "--cargo", "--latest"]);
    assert!(!gated.ok(), "the resolving project has no lock to read");
    assert!(
        gated.error_kinds().contains("stale_lock"),
        "{:?}",
        gated.error_kinds()
    );
    assert_eq!(
        gated.error_projects(),
        ["owner".to_string()].into_iter().collect::<BTreeSet<_>>(),
        "the missing lock is reported against the project that owns it"
    );
}

/// A workspace that excludes two siblings, the later-sorting of which (`b`) path-depends on the
/// earlier (`a`) and holds the lock that resolves it.
fn later_sibling_resolver_fixture() -> Fixture {
    let fixture = Fixture::cargo(DISCOVERY_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [workspace]
                members = ["member"]
                exclude = ["a", "b"]
                resolver = "2"
            "#},
        )
        .write(
            "member/Cargo.toml",
            indoc! {r#"
                [package]
                name = "member"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                itoa = "1"
            "#},
        )
        .write("member/src/lib.rs", "")
        .write(
            "a/Cargo.toml",
            indoc! {r#"
                [package]
                name = "a"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                cfg-if = "1"
            "#},
        )
        .write("a/src/lib.rs", "")
        .write(
            "b/Cargo.toml",
            indoc! {r#"
                [package]
                name = "b"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                a = { path = "../a" }
                ryu = "1"
            "#},
        )
        .write("b/src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    fixture
        .run_tool(
            "cargo",
            &["generate-lockfile", "--manifest-path", "b/Cargo.toml"],
            &[],
        )
        .expect_success();
    fixture
}

/// Which of two plain directories is the project must not depend on which one is visited first.
/// Here `b` resolves `a`, so `b` is the project and `a` is in its lock — the order that previously
/// misfired, since `a` sorts first and used to settle before `b` existed as a project.
#[test]
fn a_directory_resolved_by_a_later_sorting_sibling_is_not_a_project() {
    skip_if_missing!("cargo");
    let fixture = later_sibling_resolver_fixture();

    // Cargo's own lock is the oracle: `b` resolved `a`, and `a`'s dependency with it.
    let nested_lock = toml_lock_pins(&fixture.read_bytes("b/Cargo.lock"));
    assert!(
        nested_lock.contains_key("cfg-if"),
        "`a`'s dependency is in `b`'s lock: {nested_lock:?}"
    );

    let listed = fixture.cooldown_json(&["outdated", "--cargo", "--all", "--freeze", FREEZE]);
    assert!(
        listed.error_kinds().is_empty(),
        "`a` is in `b`'s lock, so nothing is unevaluated: {:?}",
        listed.error_messages()
    );
    assert_eq!(
        listed.item_names(),
        ["itoa".to_string(), "ryu".to_string()]
            .into_iter()
            .collect::<BTreeSet<_>>(),
        "the two projects' direct dependencies, and no row for a third project"
    );

    // The gate reads the whole graph, so `a`'s own dependency is evaluated through `b`: three
    // crates, not the two a run that dropped `a` would see.
    let checked = fixture.cooldown_json(&["check", "--cargo", "--latest"]);
    assert!(checked.ok(), "{:?}", checked.error_messages());
    assert_eq!(
        checked.summary_checked(),
        3,
        "the dependee's dependency is gated through the project that resolves it"
    );

    // Take the path dependency away and `a` really is a project of its own, with no lock — the
    // contrast that shows the first result was coverage rather than a silent drop.
    fixture.write(
        "b/Cargo.toml",
        indoc! {r#"
            [package]
            name = "b"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            ryu = "1"
        "#},
    );
    fixture
        .run_tool(
            "cargo",
            &["generate-lockfile", "--manifest-path", "b/Cargo.toml"],
            &[],
        )
        .expect_success();
    let orphaned = fixture.cooldown_json(&["check", "--cargo", "--latest"]);
    assert!(!orphaned.ok());
    assert_missing_lock_error(&orphaned, "a");
}

/// Cargo activates a package it reached as an ordinary dependency with only the features its
/// requirer asked for, so an optional path dependency no feature turns on is never resolved — its
/// own dependencies are in nobody's lock, and it is a project of its own.
#[test]
fn an_optional_dependency_of_a_reached_package_is_its_own_project() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(DISCOVERY_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [package]
                name = "root"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                a = { path = "a" }
                itoa = "1"
            "#},
        )
        .write("src/lib.rs", "")
        .write(
            "a/Cargo.toml",
            indoc! {r#"
                [package]
                name = "a"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                opt = { path = "opt", optional = true }
            "#},
        )
        .write("a/src/lib.rs", "")
        .write(
            "a/opt/Cargo.toml",
            indoc! {r#"
                [package]
                name = "opt"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                ryu = "1"
            "#},
        )
        .write("a/opt/src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();

    // Cargo's own lock is the oracle: it never resolved the optional crate, so `ryu` is absent.
    let locked = toml_lock_pins(&fixture.read_bytes("Cargo.lock"));
    assert!(
        !locked.contains_key("ryu"),
        "the optional path dependency is not in the root's lock: {locked:?}"
    );

    let checked = fixture.cooldown_json(&["check", "--cargo", "--latest"]);

    assert!(!checked.ok());
    assert_missing_lock_error(&checked, "a/opt");
}

/// `path` spelled the way a manifest author and cargo spell it: `C:\…` rather than the verbatim
/// `\\?\C:\…` that canonicalizing yields on Windows.
///
/// Off Windows, and for any path without a verbatim disk prefix, this is `path` unchanged.
fn without_verbatim_prefix(path: &Path) -> PathBuf {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path.to_owned();
    };
    let Prefix::VerbatimDisk(disk) = prefix.kind() else {
        return path.to_owned();
    };
    let mut plain = PathBuf::from(format!("{}:", char::from(disk)));
    plain.extend(components);
    plain
}

/// Every member-discovery shape at once: a `./a` spelling, an inherited `workspace = true` path
/// dependency, and a nested workspace whose member lives outside it and points back at it.
/// The member-discovery root manifest. `EXCLUDED_DIR` stands in for the fixture's own absolute
/// path, which only exists once the temp directory does.
const MEMBER_DISCOVERY_ROOT: &str = indoc! {r#"
    [package]
    name = "root"
    version = "0.1.0"
    edition = "2021"

    [workspace]
    members = ["./a"]
    exclude = [EXCLUDED_DIR]

    [workspace.dependencies]
    inherited = { path = "inherited" }

    [dependencies]
    itoa = "1"
"#};

/// The nested workspace whose member `b` lives beside it and points back at it, with `b`'s own
/// dev-dependency subtree below: cargo admits a path dependency outside the root directory when
/// the package's root search lands here, and consults pointers on ancestors while searching.
fn write_outside_pointer_member(fixture: &Fixture) -> &Fixture {
    fixture
        // A nested workspace whose member `b` lives beside it and points back at it: cargo admits a
        // path dependency outside the root directory when the package's own root search lands here.
        .write(
            "ws/Cargo.toml",
            indoc! {r#"
                [workspace]
                members = ["a"]
                resolver = "2"
            "#},
        )
        .write(
            "ws/a/Cargo.toml",
            indoc! {r#"
                [package]
                name = "ws-a"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                b = { path = "../../b" }
            "#},
        )
        .write("ws/a/src/lib.rs", "")
        .write(
            "b/Cargo.toml",
            indoc! {r#"
                [package]
                name = "b"
                version = "0.1.0"
                edition = "2021"
                workspace = "../ws"

                [dev-dependencies]
                fixture = { path = "fixture" }
            "#},
        )
        .write("b/src/lib.rs", "")
        .write(
            "b/fixture/Cargo.toml",
            indoc! {r#"
                [package]
                name = "fixture"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                cfg-if = "1"

                [dev-dependencies]
                helper = { path = "helper" }
            "#},
        )
        .write("b/fixture/src/lib.rs", "")
        // Two levels below the pointing directory: cargo's root search consults the pointer on the
        // ancestor `b`, so this is a member of `ws` too, and its dependency is in `ws`'s lock.
        .write(
            "b/fixture/helper/Cargo.toml",
            indoc! {r#"
                [package]
                name = "helper"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                log = "0.4"
            "#},
        )
        .write("b/fixture/helper/src/lib.rs", "");
    fixture
}

fn member_discovery_fixture() -> Fixture {
    let fixture = Fixture::cargo(DISCOVERY_AS_OF);
    fixture
        .write("src/lib.rs", "")
        .write(
            "a/Cargo.toml",
            indoc! {r#"
                [package]
                name = "a"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                inherited = { workspace = true }
            "#},
        )
        .write("a/src/lib.rs", "")
        .write(
            "inherited/Cargo.toml",
            indoc! {r#"
                [package]
                name = "inherited"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                ryu = "1"
            "#},
        )
        .write("inherited/src/lib.rs", "")
        // An absolute `exclude` entry, which cargo honours: the crate is no member, has no lock of
        // its own, and must be reported rather than quietly folded into the workspace.
        .write(
            "excluded/Cargo.toml",
            indoc! {r#"
                [package]
                name = "excluded"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                bytes = "1"
            "#},
        )
        .write("excluded/src/lib.rs", "");
    write_outside_pointer_member(&fixture);
    // The root manifest names the excluded crate by absolute path — canonicalized, because that is
    // the spelling the run scans under and therefore the one cargo's prefix test has to match.
    // Cargo spells that directory without Windows' verbatim prefix, so the entry does too.
    // Serialized rather than interpolated: a Windows temp path's backslashes are escapes inside a
    // TOML string.
    let excluded = serde_json::to_string(
        without_verbatim_prefix(
            &std::fs::canonicalize(fixture.root()).expect("canonical fixture root"),
        )
        .join("excluded")
        .to_str()
        .expect("utf-8 fixture root"),
    )
    .expect("serialize the excluded path");
    fixture.write(
        "Cargo.toml",
        &MEMBER_DISCOVERY_ROOT.replace("EXCLUDED_DIR", &excluded),
    );
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    fixture
        .run_tool(
            "cargo",
            &["generate-lockfile", "--manifest-path", "ws/Cargo.toml"],
            &[],
        )
        .expect_success();
    fixture
}

/// Three member-discovery shapes cargo accepts that a literal reading of the manifest would miss:
/// a `./a` member spelling, an inherited `workspace = true` path dependency, and a member outside
/// the workspace directory that points back at it — whose dev path dependency cargo resolves too,
/// since a member's dev units are part of the lock. Every crate here belongs to one of the two
/// locks, so none of them is a project of its own.
#[test]
fn member_discovery_follows_cargos_own_rules() {
    skip_if_missing!("cargo");
    let fixture = member_discovery_fixture();

    // Cargo's own locks are the oracle for what each project resolves.
    let root_lock = toml_lock_pins(&fixture.read_bytes("Cargo.lock"));
    assert!(
        root_lock.contains_key("ryu"),
        "the `./a` member's inherited path dependency is in the root's lock: {root_lock:?}"
    );
    let nested_lock = toml_lock_pins(&fixture.read_bytes("ws/Cargo.lock"));
    assert!(
        nested_lock.contains_key("cfg-if") && nested_lock.contains_key("log"),
        "the outside member's whole subtree is in the nested lock: {nested_lock:?}"
    );

    let listed = fixture.cooldown_json(&["outdated", "--cargo", "--all", "--freeze", FREEZE]);

    assert_eq!(
        listed.item_projects_for("ryu"),
        vec![".".to_string()],
        "reached through the `./a` member's inherited `workspace = true` entry"
    );
    assert_eq!(
        listed.item_projects_for("cfg-if"),
        vec!["ws".to_string()],
        "reached through the outside-directory member's dev path dependency"
    );
    assert_eq!(
        listed.item_projects_for("log"),
        vec!["ws".to_string()],
        "two levels below the pointing directory, and still a member through its ancestor"
    );
    // The absolutely-excluded crate is nobody's member: cargo never resolved it, and it has no
    // lock of its own, so it is reported rather than silently folded into the workspace.
    assert_eq!(
        listed.error_projects(),
        ["excluded".to_string()]
            .into_iter()
            .collect::<BTreeSet<_>>(),
        "{:?}",
        listed.error_messages()
    );
    assert!(listed.error_kinds().contains("stale_lock"));
    assert_eq!(
        listed.item_names(),
        [
            "cfg-if".to_string(),
            "itoa".to_string(),
            "log".to_string(),
            "ryu".to_string()
        ]
        .into_iter()
        .collect::<BTreeSet<_>>()
    );
}
/// Cargo's exclusion test compares the raw joined paths, so a `members` entry spelled differently
/// from the `exclude` entry does not cancel it: `members = ["tmp/../shadowed"]` leaves
/// `exclude = ["shadowed"]` in force, cargo drops the crate from the workspace, and it builds — and
/// must be gated — on its own. Normalizing both spellings to the same directory would let the
/// member entry override the exclusion and wave the crate through unevaluated.
#[test]
fn a_member_entry_spelled_around_an_exclusion_does_not_cancel_it() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(DISCOVERY_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [workspace]
                members = ["member", "tmp/../shadowed"]
                exclude = ["shadowed"]
                resolver = "2"
            "#},
        )
        .write(
            "member/Cargo.toml",
            indoc! {r#"
                [package]
                name = "member"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                itoa = "1"
            "#},
        )
        .write("member/src/lib.rs", "")
        .write(
            "shadowed/Cargo.toml",
            indoc! {r#"
                [package]
                name = "shadowed"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                once_cell = "1"
            "#},
        )
        .write("shadowed/src/lib.rs", "")
        // The directory the `tmp/..` spelling walks through has to exist for cargo to accept the
        // manifest at all.
        .write("tmp/.keep", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();

    // Cargo's own lock is the oracle: the excluded crate is no member, so its dependency is absent.
    let locked = toml_lock_pins(&fixture.read_bytes("Cargo.lock"));
    assert!(
        !locked.contains_key("once_cell"),
        "the excluded crate is not in the workspace's lock: {locked:?}"
    );

    let checked = fixture.cooldown_json(&["check", "--cargo", "--latest"]);

    assert!(!checked.ok());
    assert_missing_lock_error(&checked, "shadowed");
    assert_eq!(
        checked.summary_checked(),
        1,
        "only the real member's dependency is gated"
    );
}

/// A workspace with a member, and inside that member a cargo-fuzz-style workspace of its own with
/// no lock.
fn fuzz_inside_a_member_fixture() -> Fixture {
    let fixture = Fixture::cargo(DISCOVERY_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [workspace]
                members = ["member"]
                resolver = "2"
            "#},
        )
        .write(
            "member/Cargo.toml",
            indoc! {r#"
                [package]
                name = "member"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                itoa = "1"
            "#},
        )
        .write("member/src/lib.rs", "")
        .write(
            "member/fuzz/Cargo.toml",
            indoc! {r#"
                [package]
                name = "fuzzish"
                version = "0.1.0"
                edition = "2021"

                [workspace]

                [dependencies]
                ryu = "1"
            "#},
        )
        .write("member/fuzz/src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    fixture
}

/// The workspace covers its member, so a selection inside the member is normally the workspace's —
/// but not past an independent project the workspace cannot resolve. Pointing the run at the
/// member's own lockless workspace, or anywhere below it, must evaluate that workspace alone;
/// evaluating the outer one instead would report a clean gate over a project with no lock.
#[test]
fn selecting_a_lockless_workspace_inside_a_covered_member_evaluates_it_alone() {
    skip_if_missing!("cargo");
    let fixture = fuzz_inside_a_member_fixture();

    for selected in ["member/fuzz", "member/fuzz/src"] {
        let gated = fixture.cooldown_json_in(Some(selected), &["check", "--cargo", "--latest"]);
        assert!(!gated.ok(), "-C {selected}: {:?}", gated.error_messages());
        assert_missing_lock_error(&gated, "member/fuzz");
        assert_eq!(
            gated.summary_checked(),
            0,
            "-C {selected} must evaluate nothing but the selected workspace, which has no lock"
        );
    }

    // From the repository root both projects are in scope, and the member's dependency is gated.
    let whole = fixture.cooldown_json(&["check", "--cargo", "--latest"]);
    assert_missing_lock_error(&whole, "member/fuzz");
    assert_eq!(whole.summary_checked(), 1);
}

/// Cargo's cycle check ignores dev edges, so three plain packages that dev-depend on each other in
/// a ring are a valid repository. The ownership fixpoint oscillates on that ring, and whatever
/// state it stops in must still be self-consistent: a claim on a directory that is not a project
/// would be rejected as an adapter bug and abort discovery for the whole run.
#[test]
fn a_dev_dependency_ring_between_plain_packages_does_not_abort_discovery() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(DISCOVERY_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [package]
                name = "root"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                itoa = "1"
            "#},
        )
        .write("src/lib.rs", "");
    for (name, registry, next) in [
        ("a", r#"ryu = "1""#, "b"),
        ("b", r#"cfg-if = "1""#, "c"),
        ("c", r#"log = "0.4""#, "a"),
    ] {
        fixture
            .write(
                &format!("{name}/Cargo.toml"),
                &formatdoc! {r#"
                    [package]
                    name = "{name}"
                    version = "0.1.0"
                    edition = "2021"

                    [dependencies]
                    {registry}

                    [dev-dependencies]
                    {next} = {{ path = "../{next}" }}
                "#},
            )
            .write(&format!("{name}/src/lib.rs"), "");
    }
    for manifest in ["Cargo.toml", "a/Cargo.toml", "b/Cargo.toml", "c/Cargo.toml"] {
        fixture
            .run_tool(
                "cargo",
                &["generate-lockfile", "--manifest-path", manifest],
                &[],
            )
            .expect_success();
    }

    let checked = fixture.cooldown_json(&["check", "--cargo", "--latest"]);

    assert!(
        checked.ok(),
        "a valid repository must not fail discovery: {:?}",
        checked.error_messages()
    );
    assert!(
        checked.error_kinds().is_empty(),
        "{:?}",
        checked.error_kinds()
    );
    // Every crate in the ring is gated, through whichever project the fixpoint settled on as its
    // resolver: the root's own dependency plus the four the ring declares.
    assert_eq!(checked.summary_checked(), 5);

    let listed = fixture.cooldown_json(&["outdated", "--cargo", "--all", "--freeze", FREEZE]);
    assert!(
        listed.error_kinds().is_empty(),
        "{:?}",
        listed.error_kinds()
    );
    // One row per project's own direct dependency; a crate the ring resolves is reported through
    // the project whose lock holds it rather than as a project of its own.
    for name in listed.item_names() {
        assert_eq!(
            listed.item_projects_for(&name).len(),
            1,
            "{name} is reported by more than one project: {:?}",
            listed.item_projects_for(&name)
        );
    }
}

/// A lone crate whose lock was never generated is a project cooldown cannot evaluate, not a
/// directory with no supported tool: exit 4 naming the lock, rather than exit 3 naming nothing.
#[test]
fn a_lone_crate_without_a_lock_is_a_stale_lock_not_a_missing_tool() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(DISCOVERY_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [package]
                name = "solo"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                itoa = "1"
            "#},
        )
        .write("src/lib.rs", "");

    let gated = fixture.cooldown(&["check", "--cargo", "--latest"]);
    assert_eq!(
        gated.status.code(),
        Some(4),
        "a crate with no lock is a project that fails, not an absent tool: {}",
        gated.stderr_str()
    );
    let checked = fixture.cooldown_json(&["check", "--cargo", "--latest"]);
    // The project *is* the scan root, which every report spells `.`.
    assert_missing_lock_error(&checked, ".");
    assert!(
        !checked.error_kinds().iter().any(|kind| kind == "not_found"),
        "the crate is right there; only its lock is missing: {:?}",
        checked.error_kinds()
    );
}

/// `upgrade` must not skip the project `check` now fails on: the same missing lock stops the
/// mutation, with the same diagnostic kind and the same remedy.
#[test]
fn upgrade_reports_a_missing_lock_instead_of_skipping_the_project() {
    skip_if_missing!("cargo");
    let fixture = lockless_nested_workspace_fixture();

    let dry = fixture.cooldown_json(&["upgrade", "--cargo", "--latest", "--dry-run"]);
    assert!(
        !dry.ok(),
        "upgrade must not report success for a project it could not resolve"
    );
    assert_missing_lock_error(&dry, "fuzz");
    assert!(
        !fixture.root().join("fuzz/Cargo.lock").exists(),
        "upgrade reports the missing lock; it does not generate one"
    );
}

/// `--allow-stale-lock` means the same thing on a mutating command as on `check`: the project
/// whose lock cooldown cannot read is skipped with a warning, and the projects it *can* read are
/// planned as usual.
#[test]
fn allow_stale_lock_skips_the_lockless_project_and_plans_the_rest() {
    skip_if_missing!("cargo");
    let fixture = lockless_nested_workspace_fixture();

    let dry = fixture.cooldown_json(&[
        "upgrade",
        "--cargo",
        "--latest",
        "--dry-run",
        "--allow-stale-lock",
    ]);

    assert!(
        dry.ok(),
        "--allow-stale-lock must downgrade the missing lock on upgrade too: {:?}",
        dry.error_messages()
    );
    assert!(dry.error_kinds().is_empty(), "{:?}", dry.error_messages());
    assert!(
        dry.warning_kinds().contains("stale_lock"),
        "expected a stale_lock warning, got {:?}",
        dry.warning_kinds()
    );
    assert!(
        dry.warning_projects().contains("fuzz"),
        "the warning must be attributed to the skipped project, got {:?}",
        dry.warning_projects()
    );
    assert!(
        dry.warning_messages()
            .iter()
            .any(|message| message.contains("dependency evaluation was skipped")),
        "the warning must say the project went unevaluated, got {:?}",
        dry.warning_messages()
    );
    // The root workspace is still planned: skipping one project must not skip the run.
    assert_eq!(
        dry.change_for("itoa").map(|change| change.from),
        Some(LOCKLESS_ROOT_PIN.to_string()),
        "the readable project's upgrade is still planned: {:?}",
        dry.item_names()
    );
}

/// The instant the run-staled scenarios were written.
const RUN_STALED_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2026-09-30T13:40:07Z",
    run: "2026-09-30T13:40:07Z",
};

/// `file` in the fixture directory `dir`, which is the fixture root when empty.
fn under(dir: &str, file: &str) -> String {
    if dir.is_empty() {
        file.to_owned()
    } else {
        format!("{dir}/{file}")
    }
}

/// A cargo workspace at `workspace` (the fixture root when empty) whose member `member` inherits
/// `itoa` from `[workspace.dependencies]`, and a standalone project at `standalone` — its own empty
/// `[workspace]`, as cargo-fuzz writes one — that reaches the member through a `path` dependency,
/// so its resolve reads the workspace's manifest.
/// Both locks are seeded current, with `itoa` on the old `0.4` line, so `upgrade --major` rewrites
/// the workspace's requirement and stales the standalone lock mid-run.
fn run_staled_fixture(workspace: &str, standalone: &str, member_from_standalone: &str) -> Fixture {
    let fixture = Fixture::cargo(RUN_STALED_AS_OF);
    fixture
        .write(
            &under(workspace, "Cargo.toml"),
            indoc! {r#"
                [workspace]
                members = ["member"]
                resolver = "2"

                [workspace.dependencies]
                itoa = "0.4"
            "#},
        )
        .write(
            &under(workspace, "member/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "member"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                itoa.workspace = true
            "#},
        )
        .write(&under(workspace, "member/src/lib.rs"), "")
        .write(
            &under(standalone, "Cargo.toml"),
            &formatdoc! {r#"
                [package]
                name = "fuzzish"
                version = "0.1.0"
                edition = "2021"

                [workspace]

                [dependencies.member]
                path = "{member_from_standalone}"
            "#},
        )
        .write(&under(standalone, "src/lib.rs"), "");
    for dir in [workspace, standalone] {
        fixture
            .run_tool(
                "cargo",
                &[
                    "generate-lockfile",
                    "--manifest-path",
                    &under(dir, "Cargo.toml"),
                ],
                &[],
            )
            .expect_success();
    }
    fixture
}

/// The two locks share a manifest, so one read of each serves both the refresh check and the
/// check of edits to the other project.
#[test]
fn upgrade_reads_each_locked_graph_once_before_the_first_project() -> color_eyre::eyre::Result<()> {
    skip_if_missing!("cargo", Ok(()));
    let fixture = run_staled_fixture("", "satellite", "../member");
    let result = fixture.cooldown_json_env(
        &[
            "upgrade",
            "--major",
            "--freeze",
            FREEZE,
            "--trace-dir",
            "records",
        ],
        &[("COOLDOWN_NO_TRACE", "false")],
    );
    assert!(result.ok(), "{:?}", result.error_messages());

    let trace = std::fs::read_dir(fixture.root().join("records"))?
        .next()
        .expect("one upgrade trace")?
        .path();
    let mut reads = Vec::new();
    for record in cooldown::trace::records(&trace)? {
        let record = record?;
        if record["spans"]
            .as_array()
            .is_some_and(|spans| spans.iter().any(|span| span["name"] == "project"))
        {
            break;
        }
        let event = &record["event"];
        if event["kind"] == "command_started"
            && event["arguments"]
                .as_array()
                .is_some_and(|args| args.iter().any(|arg| arg == "--locked"))
        {
            reads.push(event["directory"].clone());
        }
    }
    assert_eq!(reads.len(), 2, "{reads:?}");
    assert_ne!(reads[0], reads[1]);
    Ok(())
}

/// Runs `upgrade --major` over a [`run_staled_fixture`] and asserts the run absorbed the
/// staleness it caused in the standalone project's lock: the run succeeds, the lock is current and
/// on the workspace's matured `itoa`, the refresh is reported, and the result passes the gate.
///
/// The standalone project binds `itoa` only through the workspace's path member, whose manifest
/// lies outside the standalone project, so nothing there proves which declaration moved: no row
/// of the standalone project claims the move, and its lock reports the `itoa` it lost and the one
/// it gained instead.
fn assert_run_absorbs_the_lock_it_staled(fixture: &Fixture, workspace: &str, standalone: &str) {
    let seeded_itoa = toml_lock_pins(&fixture.read_bytes(&under(standalone, "Cargo.lock")))
        .get("itoa")
        .cloned();
    let upgraded = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);

    // The staleness is the run's own doing, so it neither fails the run nor goes unreported.
    assert!(
        upgraded.ok(),
        "a lock the run itself staled must not fail it: {:?}",
        upgraded.error_messages()
    );
    assert!(
        upgraded.warning_kinds().contains("stale_lock")
            && upgraded.warning_projects().contains(standalone),
        "the refresh must be reported against {standalone}, got {:?} {:?}",
        upgraded.warning_projects(),
        upgraded.warning_messages()
    );
    assert!(
        upgraded
            .warning_messages()
            .iter()
            .any(|message| message.contains("another project in this run changed a manifest")),
        "the warning must name the cause, got {:?}",
        upgraded.warning_messages()
    );

    // The run leaves no lock stale behind it: cargo itself accepts the standalone lock as is.
    let manifest = under(standalone, "Cargo.toml");
    fixture
        .run_tool(
            "cargo",
            &[
                "metadata",
                "--locked",
                "--format-version",
                "1",
                "--manifest-path",
                &manifest,
            ],
            &[],
        )
        .expect_success();

    // The refresh resolves `itoa` to the newest `1.x`, which is too fresh under the freeze; the
    // gate pass rolls it back to the matured release the workspace adopted.
    let workspace_itoa = toml_lock_pins(&fixture.read_bytes(&under(workspace, "Cargo.lock")))
        .get("itoa")
        .cloned();
    let standalone_itoa = toml_lock_pins(&fixture.read_bytes(&under(standalone, "Cargo.lock")))
        .get("itoa")
        .cloned();
    assert!(
        workspace_itoa
            .as_deref()
            .is_some_and(|version| version.starts_with("1.")),
        "the workspace must adopt the matured 1.x line, got {workspace_itoa:?}"
    );
    assert_eq!(standalone_itoa, workspace_itoa);

    let field = |item: &serde_json::Value, key: &str| {
        item.get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let standalone_rows: Vec<String> = upgraded
        .items()
        .iter()
        .filter(|item| field(item, "project") == standalone && field(item, "name") == "itoa")
        .filter(|item| item.get("from").is_some_and(serde_json::Value::is_string))
        .filter(|item| item.get("to").is_some_and(serde_json::Value::is_string))
        .map(|item| format!("{} → {}", field(item, "from"), field(item, "to")))
        .collect();
    assert_ne!(
        seeded_itoa, standalone_itoa,
        "the standalone lock's itoa moved"
    );
    assert_eq!(
        standalone_rows,
        Vec::<String>::new(),
        "{:?}",
        upgraded.items()
    );
    // No requirement proves the standalone lock's move, so it reports the version it lost and
    // the one it gained.
    let itoa = |sign: &str, version: &Option<String>| {
        format!("{sign}itoa {}", version.as_deref().unwrap_or_default())
    };
    let releases = upgraded.lock_releases(standalone);
    assert!(
        releases.contains(&itoa("-", &seeded_itoa))
            && releases.contains(&itoa("+", &standalone_itoa)),
        "the standalone lock's unpaired change is not silent: {releases:?}"
    );
    assert!(upgraded.warnings_of_kind("unpaired_move").is_empty());
    let checked = fixture.cooldown_json(&["check", "--freeze", FREEZE]);
    assert!(
        checked.ok(),
        "the refreshed lock must pass the gate: {:?}",
        checked.error_messages()
    );
}

/// The root workspace runs first and rewrites `[workspace.dependencies]`, which stales the
/// standalone project's lock before its turn: the turn refreshes and gates the lock instead of
/// failing on it.
#[test]
fn upgrade_refreshes_a_lock_an_earlier_project_staled() {
    skip_if_missing!("cargo");
    let fixture = run_staled_fixture("", "fuzz", "../member");

    assert_run_absorbs_the_lock_it_staled(&fixture, "", "fuzz");
}

/// The standalone project sorts first, so the workspace stales its lock only after its turn: the
/// run probes again once every project ran and re-runs the staled one.
#[test]
fn upgrade_reruns_a_project_a_later_project_staled() {
    skip_if_missing!("cargo");
    let fixture = run_staled_fixture("b", "a", "../b/member");

    assert_run_absorbs_the_lock_it_staled(&fixture, "b", "a");
}

/// Caps the standalone project of a [`run_staled_fixture`] at `itoa` 0, runs `upgrade --major`,
/// and asserts the refresh the workspace forces is reported as crossing that ceiling.
/// The workspace has no ceiling of its own, so it adopts `itoa` 1.x and drags the standalone
/// lock there; no rollback inside the standalone project can undo that.
fn assert_refresh_crossing_fails_its_project(fixture: &Fixture, workspace: &str, standalone: &str) {
    fixture.write(
        &under(standalone, "cooldown.toml"),
        indoc! {"
            [tool.cargo.package.itoa]
            max-major = 0
        "},
    );

    let upgraded = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);

    assert!(
        !upgraded.ok(),
        "a refresh across a configured max-major must fail the run"
    );
    assert_eq!(
        upgraded.error_projects(),
        BTreeSet::from([standalone.to_string()]),
        "{:?}",
        upgraded.error_messages()
    );
    assert!(
        upgraded
            .error_messages()
            .iter()
            .any(|message| message.contains("itoa@1.") && message.contains("max-major")),
        "the error must name the crossing, got {:?}",
        upgraded.error_messages()
    );
    let workspace_itoa = toml_lock_pins(&fixture.read_bytes(&under(workspace, "Cargo.lock")))
        .get("itoa")
        .cloned();
    assert!(
        workspace_itoa
            .as_deref()
            .is_some_and(|version| version.starts_with("1.")),
        "the uncapped workspace still adopts the 1.x line, got {workspace_itoa:?}"
    );
}

/// The workspace stales the capped standalone lock before the standalone project's turn.
#[test]
fn upgrade_fails_a_project_whose_refresh_crosses_its_max_major() {
    skip_if_missing!("cargo");
    let fixture = run_staled_fixture("", "fuzz", "../member");

    assert_refresh_crossing_fails_its_project(&fixture, "", "fuzz");
}

/// The workspace stales the capped standalone lock after the standalone project's turn, so the
/// re-run's refresh is the one checked.
#[test]
fn upgrade_rerun_fails_a_project_whose_refresh_crosses_its_max_major() {
    skip_if_missing!("cargo");
    let fixture = run_staled_fixture("b", "a", "../b/member");

    assert_refresh_crossing_fails_its_project(&fixture, "b", "a");
}

/// jsonschema 0.61.2 (2026-11-12) is the newest at the seed and requires `regex ^1.11.1`; every
/// release from 0.62.0 (2026-11-21) requires `^1.13.2`.
const DEPENDENT_LOCK_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2026-11-15T00:00:00Z",
    run: "2026-12-03T00:00:00Z",
};

/// A workspace at `workspace` whose member `shared` inherits `jsonschema` and `itoa`, and a
/// workspace at `dependent` that reaches `shared` through the member `bridge`, by path.
/// The dependent's `serde-saphyr` 0.0.16 requires `regex >=1.0, <1.13`, so its lock resolves only
/// while `shared`'s jsonschema stays below 0.62.
fn dependent_lock_fixture(workspace: &str, dependent: &str, bridge: &str) -> Fixture {
    let member = |name: &str, dependencies: &str| {
        formatdoc! {r#"
            [package]
            name = "{name}"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            {dependencies}
        "#}
    };
    let fixture = Fixture::cargo(DEPENDENT_LOCK_AS_OF);
    fixture
        .write(
            &under(workspace, "Cargo.toml"),
            indoc! {r#"
                [workspace]
                members = ["bridge", "shared"]
                exclude = ["nested"]
                resolver = "2"

                [workspace.dependencies]
                itoa = "0.4"
                jsonschema = { version = "0.61.0", default-features = false }
            "#},
        )
        .write(
            &under(workspace, "shared/Cargo.toml"),
            &member(
                "shared",
                "itoa.workspace = true\njsonschema.workspace = true",
            ),
        )
        .write(&under(workspace, "shared/src/lib.rs"), "")
        .write(
            &under(workspace, "bridge/Cargo.toml"),
            &member("bridge", r#"shared = { path = "../shared" }"#),
        )
        .write(&under(workspace, "bridge/src/lib.rs"), "")
        .write(
            &under(dependent, "Cargo.toml"),
            indoc! {r#"
                [workspace]
                members = ["tool"]
                resolver = "2"
            "#},
        )
        .write(
            &under(dependent, "tool/Cargo.toml"),
            &member(
                "tool",
                &format!("bridge = {{ path = \"{bridge}\" }}\nserde-saphyr = \"=0.0.16\""),
            ),
        )
        .write(&under(dependent, "tool/src/lib.rs"), "");
    for dir in [workspace, dependent] {
        let manifest = under(dir, "Cargo.toml");
        fixture
            .run_tool(
                "cargo",
                &["generate-lockfile", "--manifest-path", &manifest],
                &[],
            )
            .expect_success();
    }
    fixture
}

/// Asserts that `upgrade --major` holds the one change that would leave the dependent's lock
/// unresolvable, naming that lock and the conflict, and lands the other.
fn assert_culprit_held(fixture: &Fixture, report: &Envelope, dependent: &str) {
    assert!(report.ok(), "{:?}", report.error_messages());
    let detail = report
        .skip_detail_for("jsonschema")
        .expect("the jsonschema move is held");
    let lock = format!("it leaves {} unresolvable", under(dependent, "Cargo.lock"));
    assert!(
        detail.contains(&lock) && detail.contains("select a version for `regex`"),
        "the hold names the lock and the conflict: {detail}"
    );
    let tool = fixture.root().join(dependent).join("tool");
    assert!(
        detail.contains(&tool.display().to_string()),
        "the hold names the project's own path, not the copy's: {detail}"
    );
    assert!(
        report.applied_names().contains("itoa"),
        "{:?}",
        report.applied_names()
    );
}

/// Runs that upgrade for real, and asserts that it leaves both locks resolving.
fn assert_upgrade_keeps_both_locks(fixture: &Fixture, workspace: &str, dependent: &str) {
    let args = ["upgrade", "--major", "--freeze", DEPENDENT_LOCK_AS_OF.run];
    assert_culprit_held(fixture, &fixture.cooldown_json(&args), dependent);
    let manifest = under(workspace, "Cargo.toml");
    let edited = String::from_utf8_lossy(&fixture.read_bytes(&manifest)).into_owned();
    assert!(edited.contains(r#"version = "0.61.0""#), "{edited}");
    for dir in [workspace, dependent] {
        fixture
            .run_tool(
                "cargo",
                &[
                    "metadata",
                    "--locked",
                    "--format-version=1",
                    "--manifest-path",
                    &under(dir, "Cargo.toml"),
                ],
                &[],
            )
            .expect_success();
    }
}

#[test]
fn upgrade_holds_a_change_a_later_projects_lock_cannot_resolve() {
    skip_if_missing!("cargo");
    let fixture = dependent_lock_fixture("", "nested", "../../bridge");
    assert_upgrade_keeps_both_locks(&fixture, "", "nested");
}

/// `nested` path-depends on a package outside it, which its preview has to hold on every platform.
#[test]
fn upgrade_dry_run_holds_a_change_another_projects_lock_cannot_resolve() {
    skip_if_missing!("cargo");
    let fixture = dependent_lock_fixture("", "nested", "../../bridge");
    let files = ["Cargo.toml", "Cargo.lock", "nested/Cargo.lock"];
    let bytes = || files.map(|file| fixture.read_bytes(file));

    let before = bytes();
    let args = [
        "upgrade",
        "--major",
        "--freeze",
        DEPENDENT_LOCK_AS_OF.run,
        "--dry-run",
    ];
    assert_culprit_held(&fixture, &fixture.cooldown_json(&args), "nested");
    assert_eq!(bytes(), before, "a dry run writes nothing");
}

/// The dependent runs first, so its lock is the one its own pass published.
#[test]
fn upgrade_holds_a_change_an_earlier_projects_lock_cannot_resolve() {
    skip_if_missing!("cargo");
    let fixture = dependent_lock_fixture("b", "a", "../../b/bridge");
    assert_upgrade_keeps_both_locks(&fixture, "b", "a");
}

/// itoa 1.0.19 (2026-11-09) and unicode-ident 1.0.27 (2026-10-12) are the newest at the seed.
const DEPENDENT_FIX_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2026-11-15T00:00:00Z",
    run: "2026-11-15T00:00:00Z",
};

/// Before both, so `fix` moves them to 1.0.18 and 1.0.26.
const DEPENDENT_FIX_FREEZE: &str = "2026-10-01T00:00:00Z";

/// A `fix` holds the downgrade of a pin that another workspace's lock cannot resolve beside its own
/// requirement, and lands the one planned with it.
#[test]
fn fix_holds_a_downgrade_another_projects_lock_cannot_resolve() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(DEPENDENT_FIX_AS_OF);
    let package = |name: &str, dependencies: &str| {
        formatdoc! {r#"
            [workspace]
            exclude = ["nested"]

            [package]
            name = "{name}"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            {dependencies}
        "#}
    };
    let pins = "itoa = \"=1.0.19\"\nunicode-ident = \"=1.0.27\"";
    let dependent = "shared = { path = \"..\" }\nitoa = \"1.0.19\"";
    fixture
        .write("Cargo.toml", &package("shared", pins))
        .write("src/lib.rs", "")
        .write("nested/Cargo.toml", &package("tool", dependent))
        .write("nested/src/lib.rs", "");
    for manifest in ["Cargo.toml", "nested/Cargo.toml"] {
        fixture
            .run_tool(
                "cargo",
                &["generate-lockfile", "--manifest-path", manifest],
                &[],
            )
            .expect_success();
    }
    let files = ["Cargo.toml", "Cargo.lock", "nested/Cargo.lock"];
    let bytes = || files.map(|file| fixture.read_bytes(file));
    let before = bytes();

    let args = [
        "fix",
        "--downgrade-pinned",
        "--freeze",
        DEPENDENT_FIX_FREEZE,
    ];
    for dry_run in [true, false] {
        let mut args = args.to_vec();
        if dry_run {
            args.push("--dry-run");
        }
        let report = fixture.cooldown_json(&args);
        let detail = report
            .skip_detail_for("itoa")
            .expect("the itoa downgrade is held");
        assert!(
            detail.contains("it leaves nested/Cargo.lock unresolvable")
                && detail.contains("select a version for `itoa`"),
            "the hold names the lock and the conflict: {detail}"
        );
        assert!(
            report.applied_names().contains("unicode-ident"),
            "{report:?}"
        );
        if dry_run {
            assert_eq!(bytes(), before, "a dry run writes nothing");
        }
    }
    let manifest = String::from_utf8_lossy(&fixture.read_bytes("Cargo.toml")).into_owned();
    assert!(manifest.contains(r#"itoa = "=1.0.19""#), "{manifest}");
    assert!(
        manifest.contains(r#"unicode-ident = "=1.0.26""#),
        "{manifest}"
    );
    for manifest in ["Cargo.toml", "nested/Cargo.toml"] {
        let metadata = [
            "metadata",
            "--locked",
            "--format-version=1",
            "--manifest-path",
            manifest,
        ];
        fixture.run_tool("cargo", &metadata, &[]).expect_success();
    }
}

/// The instant the excluded-subtree scenarios were written.
const EXCLUDED_SUBTREES_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2026-09-03T00:17:22Z",
    run: "2026-09-03T00:17:22Z",
};

/// A monorepo whose root config excludes both a nested incubator workspace and one of its own
/// members, each workspace seeded with its own lock by the real cargo.
fn excluded_subtrees_fixture() -> Fixture {
    let fixture = Fixture::cargo(EXCLUDED_SUBTREES_AS_OF);
    fixture
        .write(
            "cooldown.toml",
            indoc! {r#"
                [global]
                exclude-folders = ["incubator", "crates/app"]
            "#},
        )
        .write(
            "Cargo.toml",
            indoc! {r#"
                [workspace]
                members = ["crates/app", "crates/core"]
                exclude = ["incubator"]
                resolver = "2"
            "#},
        )
        .write(
            "crates/app/Cargo.toml",
            indoc! {r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                log = "0.4"
            "#},
        )
        .write("crates/app/src/lib.rs", "")
        .write(
            "crates/core/Cargo.toml",
            indoc! {r#"
                [package]
                name = "core-lib"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                cfg-if = "1"
            "#},
        )
        .write("crates/core/src/lib.rs", "")
        // A nested workspace root the enclosing workspace excludes: a project of its own.
        .write(
            "incubator/Cargo.toml",
            indoc! {r#"
                [workspace]
                members = ["lab"]
                resolver = "2"
            "#},
        )
        .write(
            "incubator/lab/Cargo.toml",
            indoc! {r#"
                [package]
                name = "lab"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                bytes = "1"
            "#},
        )
        .write("incubator/lab/src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    fixture
        .run_tool(
            "cargo",
            &[
                "generate-lockfile",
                "--manifest-path",
                "incubator/Cargo.toml",
            ],
            &[],
        )
        .expect_success();
    fixture
}

/// The default scan honors both excludes; pointing the run at either excluded directory (`-C`)
/// scans it anyway, rather than pruning the directory during detection, scoping the root project
/// to zero members, and exiting clean having checked nothing.
#[test]
fn selecting_an_excluded_directory_scans_it_instead_of_reporting_nothing() {
    skip_if_missing!("cargo");
    let fixture = excluded_subtrees_fixture();

    // `outdated --all` names every dependency in scope, so it shows exactly what a run covered.
    // The harness pins `--dir` itself, so the subdirectory runs go through `cooldown_json_in`.
    let listed = |dir: Option<&str>| {
        let out = fixture.cooldown_json_in(dir, &["outdated", "--all", "--freeze", FREEZE]);
        assert!(out.ok(), "{dir:?}: {:?}", out.error_messages());
        out.item_names()
    };
    let names = |items: &[&str]| {
        items
            .iter()
            .map(ToString::to_string)
            .collect::<BTreeSet<_>>()
    };

    // The default scan honors both excludes: the member and the nested workspace are absent.
    assert_eq!(listed(None), names(&["cfg-if"]));
    // Selecting the excluded nested workspace scans it: its dependencies are the whole report.
    assert_eq!(
        listed(Some("incubator")),
        names(&["bytes"]),
        "-C into an excluded nested workspace reports that workspace, not an empty result"
    );
    // Selecting the excluded member of the root workspace reports that member's dependencies.
    assert_eq!(
        listed(Some("crates/app")),
        names(&["log"]),
        "-C into an excluded member reports that member's dependencies"
    );
    // Selecting a non-excluded member changes nothing about the excludes elsewhere.
    assert_eq!(listed(Some("crates/core")), names(&["cfg-if"]));

    // The gate evaluates the selection too, instead of passing on zero dependencies.
    let checked = fixture.cooldown_json_in(Some("incubator"), &["check", "--latest"]);
    assert!(checked.ok(), "{:?}", checked.error_messages());
    assert_eq!(
        checked.summary_checked(),
        1,
        "check -C incubator must evaluate the incubator's dependency"
    );
}

/// `--lock` brings a stale `Cargo.lock` current before the read-only commands evaluate it.
/// The refresh is the minimal one (`cargo update --workspace`): the new requirement is resolved
/// into the lock, and every version the stale lock already held and the manifests still admit
/// stays put — a refresh that floated the graph would itself introduce the too-fresh versions the
/// gate then flags.
#[test]
fn lock_flag_refreshes_a_stale_cargo_lock_before_reading_it() {
    skip_if_missing!("cargo");
    let fixture = conflict_fixture();

    fixture.write(
        "crates/app/Cargo.toml",
        &format!("{APP_MANIFEST}regex = \"1\"\n"),
    );
    let stale_lock = fixture.read_bytes("Cargo.lock");
    let before = toml_lock_entries(&stale_lock);
    assert!(
        !before.iter().any(|(name, _)| name == "regex"),
        "the seed lock predates the new requirement"
    );

    let checked = fixture.cooldown_json(&["check", "--latest", "--lock"]);
    assert!(
        checked.ok(),
        "check --lock must gate the refreshed lock cleanly: {:?} {:?}",
        checked.error_kinds(),
        checked.error_messages()
    );
    assert_eq!(checked.summary_errors(), 0);
    assert!(
        !checked.warning_kinds().contains("stale_lock"),
        "a refreshed lock is current, not stale: {:?}",
        checked.warning_kinds()
    );
    let refreshed_lock = fixture.read_bytes("Cargo.lock");
    assert_ne!(
        stale_lock, refreshed_lock,
        "--lock must rewrite the stale lock"
    );
    // Compare whole `(name, version)` nodes: a crate moved to another version, or locked at a second
    // one, shows up as a node the stale lock had (or lacked), which a name-keyed map would hide.
    let after = toml_lock_entries(&refreshed_lock);
    let moved = before.difference(&after).collect::<Vec<_>>();
    assert!(
        moved.is_empty(),
        "a refresh must leave every existing pin where it was, but these changed: {moved:?}"
    );
    let added = after.difference(&before).collect::<BTreeSet<_>>();
    assert!(
        added.iter().any(|(name, _)| name == "regex"),
        "the new requirement is resolved into the lock: {added:?}"
    );
    // The gate read the refreshed graph, new nodes included, not the stale one it started from.
    assert!(
        usize::try_from(checked.summary_checked()).expect("checked count") >= added.len(),
        "check --lock evaluated {} dependencies, fewer than the {} nodes the refresh added",
        checked.summary_checked(),
        added.len()
    );

    // A current lock refreshes to itself, and `outdated --lock` takes the same path.
    let outdated = fixture.cooldown_json(&["outdated", "--freeze", FREEZE, "--lock"]);
    assert!(outdated.ok(), "outdated --lock stays informational");
    assert!(!outdated.warning_kinds().contains("stale_lock"));
    assert_eq!(refreshed_lock, fixture.read_bytes("Cargo.lock"));

    // `--dry-run` never mutates, so `--lock` is inert and the stale lock fails closed as usual.
    fixture.write(
        "crates/app/Cargo.toml",
        &formatdoc! {r#"
            {APP_MANIFEST}regex = "1"
            bytes = "1"
        "#},
    );
    let stale_again = fixture.read_bytes("Cargo.lock");
    let dry = fixture.cooldown_json(&["check", "--latest", "--lock", "--dry-run"]);
    assert!(
        !dry.ok(),
        "a dry run must not refresh, so the stale lock still fails closed"
    );
    assert!(
        dry.error_kinds().contains("stale_lock"),
        "{:?}",
        dry.error_kinds()
    );
    assert_eq!(stale_again, fixture.read_bytes("Cargo.lock"));
}

/// `--lock` refreshes only the locks the run evaluates.
/// Selecting the excluded nested workspace leaves the enclosing workspace's `Cargo.lock` untouched
/// even though that workspace also encloses the selection, and a root run leaves the excluded
/// nested lock alone in turn.
#[test]
fn lock_refresh_touches_only_the_locks_in_scope() {
    skip_if_missing!("cargo");
    let fixture = excluded_subtrees_fixture();
    // Make both locks stale, so a refresh reaching either one would rewrite it.
    fixture.write(
        "crates/core/Cargo.toml",
        indoc! {r#"
            [package]
            name = "core-lib"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            cfg-if = "1"
            log = "0.4"
        "#},
    );
    fixture.write(
        "incubator/lab/Cargo.toml",
        indoc! {r#"
            [package]
            name = "lab"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bytes = "1"
            cfg-if = "1"
        "#},
    );
    let root_lock = fixture.read_bytes("Cargo.lock");
    let nested_lock = fixture.read_bytes("incubator/Cargo.lock");

    let nested = fixture.cooldown_json_in(Some("incubator"), &["check", "--latest", "--lock"]);
    assert!(
        nested.ok(),
        "{:?} {:?}",
        nested.error_kinds(),
        nested.error_messages()
    );
    assert!(!nested.warning_kinds().contains("stale_lock"));
    // Both of the nested workspace's dependencies are gated from the refreshed lock.
    assert_eq!(nested.summary_checked(), 2);
    assert_ne!(
        nested_lock,
        fixture.read_bytes("incubator/Cargo.lock"),
        "the selected workspace's lock is refreshed"
    );
    assert_eq!(
        root_lock,
        fixture.read_bytes("Cargo.lock"),
        "the enclosing workspace's lock is not refreshed by a run inside the nested one"
    );

    // From the root, the excluded nested workspace is out of scope, and so is its lock.
    let refreshed_nested = fixture.read_bytes("incubator/Cargo.lock");
    let root = fixture.cooldown_json(&["check", "--latest", "--lock"]);
    assert!(
        root.ok(),
        "{:?} {:?}",
        root.error_kinds(),
        root.error_messages()
    );
    assert_ne!(
        root_lock,
        fixture.read_bytes("Cargo.lock"),
        "the root run refreshes the root lock"
    );
    assert_eq!(refreshed_nested, fixture.read_bytes("incubator/Cargo.lock"));
}

/// A refresh needs the resolver's network access, so `--lock --offline` is rejected up front as
/// a usage error instead of failing, or silently skipping, per project.
#[test]
fn lock_with_offline_is_a_usage_error() {
    skip_if_missing!("cargo");
    let fixture = conflict_fixture();
    fixture.write(
        "crates/app/Cargo.toml",
        &format!("{APP_MANIFEST}regex = \"1\"\n"),
    );
    let stale_lock = fixture.read_bytes("Cargo.lock");

    let rejected = fixture.cooldown(&["check", "--latest", "--lock", "--offline"]);
    assert_eq!(
        rejected.status.code(),
        Some(2),
        "a usage error, not a refresh failure: {}",
        rejected.stderr_str()
    );
    assert!(
        rejected.stderr_str().contains("--offline"),
        "{}",
        rejected.stderr_str()
    );
    assert_eq!(stale_lock, fixture.read_bytes("Cargo.lock"), "nothing ran");
}

/// Selecting a directory that holds members rather than sitting inside one (`-C crates`) scopes
/// the run to the members below it, and the excludes still apply to those.
/// A nested workspace of the same tool below the selection is in scope as well, and does not
/// push the enclosing workspace's members out of it.
#[test]
fn selecting_a_directory_above_members_scopes_to_the_members_below_it() {
    skip_if_missing!("cargo");
    let fixture = excluded_subtrees_fixture();
    let names = |items: &[&str]| {
        items
            .iter()
            .map(ToString::to_string)
            .collect::<BTreeSet<_>>()
    };
    let listed = |dir: Option<&str>| {
        let out = fixture.cooldown_json_in(dir, &["outdated", "--all", "--freeze", FREEZE]);
        assert!(out.ok(), "{dir:?}: {:?}", out.error_messages());
        out.item_names()
    };
    // `crates/core` lies below the selection and is reported; `crates/app` lies below it too but
    // stays excluded, because only the selected path itself outranks the excludes.
    assert_eq!(listed(Some("crates")), names(&["cfg-if"]));

    // An independent nested workspace below the selection: its own project, evaluated alongside
    // the enclosing workspace's members rather than instead of them.
    fixture
        .write(
            "crates/nested/Cargo.toml",
            indoc! {r#"
                [workspace]
                members = ["tool"]
                resolver = "2"
            "#},
        )
        .write(
            "crates/nested/tool/Cargo.toml",
            indoc! {r#"
                [package]
                name = "nested-tool"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                itoa = "1"
            "#},
        )
        .write("crates/nested/tool/src/lib.rs", "");
    fixture
        .run_tool(
            "cargo",
            &[
                "generate-lockfile",
                "--manifest-path",
                "crates/nested/Cargo.toml",
            ],
            &[],
        )
        .expect_success();
    assert_eq!(
        listed(Some("crates")),
        names(&["cfg-if", "itoa"]),
        "a nested workspace below the selection joins the enclosing members, not replaces them"
    );
    assert_eq!(listed(Some("crates/nested")), names(&["itoa"]));
    assert_eq!(listed(None), names(&["cfg-if", "itoa"]));
}

/// A selection the run cannot honor is an error, and one that evaluates nothing is reported: the
/// two ways a `-C` run could otherwise pass on zero dependencies.
#[test]
fn contradictory_or_empty_selections_are_reported() {
    skip_if_missing!("cargo");
    let fixture = excluded_subtrees_fixture();

    // The run's own `--exclude-folders` names the selected directory.
    let conflict = fixture.cooldown_in(
        Some("incubator"),
        &["check", "--latest", "--exclude-folders", "incubator"],
    );
    assert_eq!(conflict.status.code(), Some(2), "{}", conflict.stderr_str());
    assert!(
        conflict.stderr_str().contains("--exclude-folders excludes"),
        "{}",
        conflict.stderr_str()
    );

    // No project or member covers the selected directory.
    std::fs::create_dir_all(fixture.root().join("docs")).expect("docs dir");
    let empty = fixture.cooldown_json_in(Some("docs"), &["check", "--latest"]);
    assert!(empty.ok(), "{:?}", empty.error_messages());
    assert_eq!(empty.summary_checked(), 0);
    assert!(
        empty.warning_kinds().contains("config"),
        "an empty selection is called out, not passed silently: {:?}",
        empty.warning_kinds()
    );

    // A gitignored selection is never reached by the scan; the error names the flag that lifts the
    // rule, and with it the selection is evaluated.
    fixture.write(".gitignore", "incubator/\n");
    let ignored = fixture.cooldown_in(Some("incubator"), &["check", "--latest"]);
    assert_eq!(ignored.status.code(), Some(2), "{}", ignored.stderr_str());
    assert!(
        ignored.stderr_str().contains("--no-gitignore"),
        "{}",
        ignored.stderr_str()
    );
    let lifted =
        fixture.cooldown_json_in(Some("incubator"), &["check", "--latest", "--no-gitignore"]);
    assert!(lifted.ok(), "{:?}", lifted.error_messages());
    assert_eq!(lifted.summary_checked(), 1);
}

#[test]
fn fix_matures_too_fresh_deps_and_is_idempotent() {
    skip_if_missing!("cargo");

    // Seed at "newest now" (cargo has no cutoff), then evaluate under the past FREEZE: every dep
    // published after FREEZE is too-fresh and a cooldown violation `fix` must mature down. The later
    // constant documents the seeding intent even though cargo ignores it.
    let _ = FREEZE_LATER;
    let fixture = conflict_fixture();

    // `fix` matures the reducible too-fresh deps down to versions at or before the freeze cutoff and
    // re-locks. It applies at least one downgrade (a direct dep with a loose floor and a matured older
    // release) and never errors.
    let fixed = fixture.cooldown_json(&["fix", "--freeze", FREEZE]);
    assert!(
        fixed.ok(),
        "fix should succeed: {}",
        fixture.cooldown(&["fix", "--freeze", FREEZE]).stderr_str()
    );
    assert_eq!(fixed.lock_status(), Some("current"), "fix re-locks cleanly");
    assert_eq!(fixed.summary_errors(), 0, "fix should not error");
    assert!(
        fixed.summary_applied() >= 1,
        "fix should downgrade at least one reducible too-fresh dep, got {}",
        fixed.summary_applied()
    );

    // Any violations `check` still reports after `fix` must be graph-held: a `=`-pinned proc-macro
    // stack (serde_derive's own deps) pins fresh transitives the resolver cannot roll back without
    // breaking the lock — exactly the deps `fix` warns it must leave in place. No *direct* dep may
    // remain too-fresh, since a direct violation is always reducible by `fix`.
    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE]);
    assert_eq!(
        check.summary_direct_violations(),
        0,
        "no direct dep may remain too-fresh after fix (graph-held transitives may)"
    );

    let lock_after_fix = fixture.read_bytes("Cargo.lock");

    // Re-running fix is idempotent: only graph-held transitives remain (which fix leaves), so nothing
    // new is applied and the lock is byte-identical — the fixed point.
    let again = fixture.cooldown_json(&["fix", "--freeze", FREEZE]);
    assert_eq!(
        again.summary_applied(),
        0,
        "second fix must be a no-op (idempotent)"
    );
    assert_eq!(
        lock_after_fix,
        fixture.read_bytes("Cargo.lock"),
        "second fix must leave the lock byte-identical"
    );
}

/// The instant `pin-project-lite` 0.2.19 was the newest release, six days after it shipped and
/// its 0.2.7 to 0.2.18 were yanked.
const HELD_BY_PARENT_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2026-12-08T00:00:00Z",
    run: "2026-12-08T00:00:00Z",
};

/// Two weeks before [`HELD_BY_PARENT_AS_OF`], so `pin-project-lite` 0.2.19 is too fresh.
const HELD_BY_PARENT_FREEZE: &str = "2026-11-24T00:00:00Z";

const HELD_BY_PARENT_MANIFEST: &str = indoc! {r#"
    [package]
    name = "cargo-held-by-parent"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    tracing-error = "0.2"
"#};

/// `tracing` 0.1.44 requires `pin-project-lite = "^0.2.9"`, and every release that admits below
/// the too-fresh 0.2.19 is yanked.
/// `fix` moves `tracing` down to 0.1.35, whose `^0.2` admits the matured 0.2.6, reports that move
/// as made room for `pin-project-lite`, and leaves a graph `check` passes (#301).
#[test]
fn fix_moves_a_parent_down_to_admit_a_matured_release() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(HELD_BY_PARENT_AS_OF);
    fixture
        .write("Cargo.toml", HELD_BY_PARENT_MANIFEST)
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    let seeded = toml_lock_pins(&fixture.read_bytes("Cargo.lock"));
    assert_eq!(
        (
            seeded["tracing"].as_str(),
            seeded["pin-project-lite"].as_str()
        ),
        ("0.1.44", "0.2.19"),
        "{REGISTRY_HISTORY}"
    );

    let fixed = fixture.cooldown_json(&["fix", "--freeze", HELD_BY_PARENT_FREEZE]);
    assert!(fixed.ok(), "{fixed:?}");
    let locked = toml_lock_pins(&fixture.read_bytes("Cargo.lock"));
    assert_eq!(
        (
            locked["tracing"].as_str(),
            locked["pin-project-lite"].as_str()
        ),
        ("0.1.35", "0.2.6"),
        "{fixed:?}"
    );
    let tracing = fixed
        .items()
        .iter()
        .find(|item| item["name"] == "tracing")
        .unwrap_or_else(|| panic!("no tracing row: {fixed:?}"));
    assert_eq!(tracing["downgrade"], true, "{tracing}");
    assert_eq!(tracing["madeRoomFor"], "pin-project-lite", "{tracing}");
    // The held crate's only requirer moved too, and its row still reads as one downgrade.
    let held = fixed
        .items()
        .iter()
        .filter(|item| item["name"] == "pin-project-lite")
        .collect::<Vec<_>>();
    assert_eq!(held.len(), 1, "{fixed:?}");
    assert_eq!(
        (held[0]["from"].as_str(), held[0]["to"].as_str()),
        (Some("0.2.19"), Some("0.2.6")),
        "{fixed:?}"
    );

    let check = fixture.cooldown_json(&["check", "--freeze", HELD_BY_PARENT_FREEZE]);
    assert_eq!(check.summary_violations(), 0, "{check:?}");
    let again = fixture.cooldown_json(&["fix", "--freeze", HELD_BY_PARENT_FREEZE]);
    assert!(again.ok(), "{again:?}");
    assert!(again.items().is_empty(), "{again:?}");
}

/// Two days after `serde` 1.0.230 shipped, whose derive macro moved from `syn` 2 to `syn` 3.
const DERIVE_MOVED_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2026-12-11T00:00:00Z",
    run: "2026-12-11T00:00:00Z",
};

/// Before `serde` 1.0.230, and after every other release the fixture locks.
const DERIVE_MOVED_FREEZE: &str = "2026-12-01T00:00:00Z";

/// #417: the last `serde` before the too-fresh one needs `syn` 2, while the project declares
/// `syn` 3 itself.
/// `fix` rolls `serde` back all the same, lists the `syn` 2 it adds, and leaves the declared one
/// where it is.
#[test]
fn fix_adds_an_older_major_of_a_declared_crate() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(DERIVE_MOVED_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [package]
                name = "cargo-derive-moved"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                serde = { version = "1", features = ["derive"] }
                syn = "3"
            "#},
        )
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    let locked = |name: &str| cargo_lock_versions_of(name, &fixture.read_bytes("Cargo.lock"));
    assert_eq!(locked("serde_derive"), ["1.0.230"], "{REGISTRY_HISTORY}");
    assert_eq!(locked("syn"), ["3.0.10"], "{REGISTRY_HISTORY}");
    let manifest_before = fixture.read_bytes("Cargo.toml");

    let refused = fixture.cooldown_json(&[
        "fix",
        "--fail-on-new-duplicate",
        "--freeze",
        DERIVE_MOVED_FREEZE,
    ]);
    assert_eq!(refused.summary_applied(), 0, "{refused:?}");
    assert_eq!(locked("syn"), ["3.0.10"], "{refused:?}");

    let fixed = fixture.cooldown_json(&["fix", "--freeze", DERIVE_MOVED_FREEZE]);
    assert!(fixed.ok(), "{fixed:?}");
    assert_eq!(locked("serde_derive"), ["1.0.228"], "{fixed:?}");
    assert_eq!(locked("syn"), ["2.0.119", "3.0.10"], "{fixed:?}");
    let added = row_of(&fixed, "syn");
    assert_eq!(
        (added["from"].as_str(), added["to"].as_str()),
        (None, Some("2.0.119")),
        "{fixed:?}"
    );
    assert_eq!(manifest_before, fixture.read_bytes("Cargo.toml"));

    let check = fixture.cooldown_json(&["check", "--freeze", DERIVE_MOVED_FREEZE]);
    assert_eq!(check.summary_violations(), 0, "{check:?}");
}

/// The locked versions of `names`, in order.
fn locked_versions(fixture: &Fixture, names: &[&str]) -> Vec<String> {
    let locked = toml_lock_pins(&fixture.read_bytes("Cargo.lock"));
    names
        .iter()
        .map(|name| locked.get(*name).cloned().unwrap_or_default())
        .collect()
}

/// The applied row of `name` in `envelope`.
fn row_of<'a>(envelope: &'a Envelope, name: &str) -> &'a serde_json::Value {
    envelope
        .items()
        .iter()
        .find(|item| item["name"] == name)
        .unwrap_or_else(|| panic!("no {name} row: {envelope:?}"))
}

/// A dry run of `fix` reports the rows the real run lands, and changes no file.
#[test]
fn a_dry_run_fix_reports_the_parent_it_would_move() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(HELD_BY_PARENT_AS_OF);
    fixture
        .write("Cargo.toml", HELD_BY_PARENT_MANIFEST)
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    let before = fixture.read_bytes("Cargo.lock");

    let previewed = fixture.cooldown_json(&["fix", "--dry-run", "--freeze", HELD_BY_PARENT_FREEZE]);
    assert!(previewed.ok(), "{previewed:?}");
    assert_eq!(fixture.read_bytes("Cargo.lock"), before);
    let fixed = fixture.cooldown_json(&["fix", "--freeze", HELD_BY_PARENT_FREEZE]);
    assert_eq!(previewed.items(), fixed.items(), "{previewed:?}");
}

const HELD_BY_A_CHAIN_MANIFEST: &str = indoc! {r#"
    [package]
    name = "cargo-held-by-a-chain"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    tracing-subscriber = { version = "0.3", default-features = false, features = ["env-filter"] }
"#};

/// `tracing` 0.1.44 holds `pin-project-lite` 0.2.19, and the declared `tracing-subscriber`
/// 0.3.23's `^0.1.43` holds `tracing` in turn.
/// `fix` moves both requirers: `tracing` to 0.1.35, whose `^0.2` admits 0.2.6, and
/// `tracing-subscriber` to 0.3.18, the newest whose `^0.1.35` admits that (#301).
#[test]
fn fix_moves_a_chain_of_requirers_down() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(HELD_BY_PARENT_AS_OF);
    fixture
        .write("Cargo.toml", HELD_BY_A_CHAIN_MANIFEST)
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    let names = ["tracing-subscriber", "tracing", "pin-project-lite"];
    assert_eq!(
        locked_versions(&fixture, &names),
        ["0.3.23", "0.1.44", "0.2.19"],
        "{REGISTRY_HISTORY}"
    );

    let fixed = fixture.cooldown_json(&["fix", "--freeze", HELD_BY_PARENT_FREEZE]);
    assert!(fixed.ok(), "{fixed:?}");
    assert_eq!(
        locked_versions(&fixture, &names),
        ["0.3.18", "0.1.35", "0.2.6"],
        "{fixed:?}"
    );
    for requirer in ["tracing-subscriber", "tracing"] {
        let row = row_of(&fixed, requirer);
        assert_eq!(row["downgrade"], true, "{row}");
        assert_eq!(row["madeRoomFor"], "pin-project-lite", "{row}");
    }
    assert_eq!(row_of(&fixed, "pin-project-lite")["to"], "0.2.6");
    let check = fixture.cooldown_json(&["check", "--freeze", HELD_BY_PARENT_FREEZE]);
    assert_eq!(check.summary_violations(), 0, "{check:?}");
}

/// `tokio` 1.54.1 and the declared `tokio-util` 0.7.20 both hold `pin-project-lite` 0.2.19, and
/// `tokio-util` holds `tokio` too: `fix` moves `tokio` to 1.28.2, the newest that admits 0.2.6, and
/// `tokio-util` to 0.7.8, the newest that admits both (#301).
#[test]
fn fix_moves_requirers_that_share_a_held_crate() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(HELD_BY_PARENT_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [package]
                name = "cargo-held-by-a-diamond"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                tokio-util = "0.7"
            "#},
        )
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    let names = ["tokio-util", "tokio", "pin-project-lite"];
    assert_eq!(
        locked_versions(&fixture, &names),
        ["0.7.20", "1.54.1", "0.2.19"],
        "{REGISTRY_HISTORY}"
    );

    let fixed = fixture.cooldown_json(&["fix", "--freeze", HELD_BY_PARENT_FREEZE]);
    assert!(fixed.ok(), "{fixed:?}");
    assert_eq!(
        locked_versions(&fixture, &names),
        ["0.7.8", "1.28.2", "0.2.6"],
        "{fixed:?}"
    );
    for requirer in ["tokio-util", "tokio"] {
        assert_eq!(row_of(&fixed, requirer)["madeRoomFor"], "pin-project-lite");
    }
}

const PINNED_PARENT_MANIFEST: &str = indoc! {r#"
    [package]
    name = "cargo-held-by-a-pinned-parent"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    tracing-error = "0.2"
    tracing = "=0.1.44"
"#};

/// An exact pin on the requirer holds the crate: `fix` leaves the lock and the manifest as they
/// are and says the pin is the obstacle, and with `--downgrade-pinned` it moves the pin too.
#[test]
fn fix_moves_a_pinned_requirer_only_with_downgrade_pinned() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(HELD_BY_PARENT_AS_OF);
    fixture
        .write("Cargo.toml", PINNED_PARENT_MANIFEST)
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    let (lock, manifest) = (
        fixture.read_bytes("Cargo.lock"),
        fixture.read_bytes("Cargo.toml"),
    );

    let held = fixture.cooldown_json(&["fix", "--freeze", HELD_BY_PARENT_FREEZE]);
    assert_eq!(fixture.read_bytes("Cargo.lock"), lock, "{held:?}");
    assert_eq!(fixture.read_bytes("Cargo.toml"), manifest, "{held:?}");
    let messages = held.warning_messages();
    assert!(
        messages.iter().any(|message| message.contains(
            "tracing 0.1.44 requires `^0.2.9`, which excludes 0.2.6, the newest matured release \
             fix could move to, and tracing 0.1.44 is pinned (rerun with --downgrade-pinned to \
             move it)"
        )),
        "{held:?}"
    );

    let moved = fixture.cooldown_json(&[
        "fix",
        "--downgrade-pinned",
        "--freeze",
        HELD_BY_PARENT_FREEZE,
    ]);
    assert!(moved.ok(), "{moved:?}");
    assert_eq!(
        locked_versions(&fixture, &["tracing", "pin-project-lite"]),
        ["0.1.35", "0.2.6"],
        "{moved:?}"
    );
    let manifest = String::from_utf8(fixture.read_bytes("Cargo.toml")).expect("UTF-8 manifest");
    assert!(manifest.contains(r#"tracing = "=0.1.35""#), "{manifest}");
}

/// A declared `pin-project-lite` held by the transitive `tracing`: `--transitive allow` leaves
/// `tracing` in place and says so, and the default `fix` moves it to make room.
#[test]
fn transitive_allow_keeps_a_transitive_requirer_in_place() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(HELD_BY_PARENT_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [package]
                name = "cargo-held-by-a-transitive"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                tracing-error = "0.2"
                pin-project-lite = "0.2"
            "#},
        )
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    let lock = fixture.read_bytes("Cargo.lock");

    let allowed = fixture.cooldown_json(&[
        "fix",
        "--transitive",
        "allow",
        "--freeze",
        HELD_BY_PARENT_FREEZE,
    ]);
    assert_eq!(fixture.read_bytes("Cargo.lock"), lock, "{allowed:?}");
    assert!(
        allowed
            .warning_messages()
            .iter()
            .any(|message| message.contains("--transitive allow leaves tracing 0.1.44 in place")),
        "{allowed:?}"
    );

    let fixed = fixture.cooldown_json(&["fix", "--freeze", HELD_BY_PARENT_FREEZE]);
    assert!(fixed.ok(), "{fixed:?}");
    assert_eq!(
        locked_versions(&fixture, &["tracing", "pin-project-lite"]),
        ["0.1.35", "0.2.6"],
        "{fixed:?}"
    );
}

/// `upgrade` moving `tracing-error` to 0.2.1 floats `tracing` to 0.1.44 and its
/// `pin-project-lite` to the too-fresh 0.2.19; the reconcile moves `tracing` back to 0.1.35, which
/// 0.2.1's `^0.1.35` still admits, so the upgrade lands with a matured leaf (#301).
#[test]
fn upgrade_reconciles_a_floated_crate_by_moving_its_requirer() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(HELD_BY_PARENT_AS_OF);
    fixture
        .write("Cargo.toml", HELD_BY_PARENT_MANIFEST)
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    for (spec, precise) in [("tracing-error", "0.2.0"), ("tracing", "0.1.21")] {
        fixture
            .run_tool("cargo", &["update", "-p", spec, "--precise", precise], &[])
            .expect_success();
    }
    let names = ["tracing-error", "tracing", "pin-project-lite"];
    assert_eq!(
        locked_versions(&fixture, &names),
        ["0.2.0", "0.1.21", "0.1.12"],
        "{REGISTRY_HISTORY}"
    );

    let upgraded = fixture.cooldown_json(&["upgrade", "--freeze", HELD_BY_PARENT_FREEZE]);
    assert!(upgraded.ok(), "{upgraded:?}");
    assert_eq!(
        locked_versions(&fixture, &names),
        ["0.2.1", "0.1.35", "0.2.6"],
        "{upgraded:?}"
    );
    let check = fixture.cooldown_json(&["check", "--freeze", HELD_BY_PARENT_FREEZE]);
    assert_eq!(check.summary_violations(), 0, "{check:?}");
}

/// Two workspace members that depend on the SAME crate at DIFFERENT, semver-incompatible majors.
/// cargo keeps both versions in one `Cargo.lock` (like pnpm, unlike uv's single environment), so the
/// whole-graph resolve must preserve both lines. cooldown targets each instance with `update -p
/// <crate>@<from> --precise <to>`, so it moves one line without collapsing the other — this test locks
/// that property in alongside the pnpm multi-version test. (The existing fixtures already exercise
/// member-declared deps: `serde`/`log` live in `crates/app`, never the bare `[workspace]` root.)
const MULTI_VERSION_ROOT_MANIFEST: &str = indoc! {r#"
    [workspace]
    members = ["crates/old", "crates/new"]
    resolver = "2"
"#};

const MULTI_VERSION_OLD_MANIFEST: &str = indoc! {r#"
    [package]
    name = "old"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    bitflags = "1"
"#};

const MULTI_VERSION_NEW_MANIFEST: &str = indoc! {r#"
    [package]
    name = "new"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    bitflags = "2"
"#};

/// The instant the multi-version scenario was written.
const MULTI_VERSION_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2026-06-23T19:48:53Z",
    run: "2026-06-23T19:48:53Z",
};

fn multi_version_fixture() -> Fixture {
    let fixture = Fixture::cargo(MULTI_VERSION_AS_OF);
    fixture
        .write("Cargo.toml", MULTI_VERSION_ROOT_MANIFEST)
        .write("crates/old/Cargo.toml", MULTI_VERSION_OLD_MANIFEST)
        .write("crates/old/src/lib.rs", "")
        .write("crates/new/Cargo.toml", MULTI_VERSION_NEW_MANIFEST)
        .write("crates/new/src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    fixture
}

/// Every `version` recorded for `crate_name` in a `Cargo.lock` — a crate held at several majors has
/// one `[[package]]` block per version, so this returns them all (unlike `toml_lock_pins`, which keeps
/// only the newest).
fn cargo_lock_versions_of(crate_name: &str, lock: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(lock);
    let mut versions = Vec::new();
    let mut in_target = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("name = ") {
            in_target = rest.trim_matches('"') == crate_name;
        } else if in_target && let Some(rest) = line.strip_prefix("version = ") {
            versions.push(rest.trim_matches('"').to_string());
            in_target = false;
        }
    }
    versions
}

#[test]
fn upgrade_preserves_distinct_versions_across_members() {
    skip_if_missing!("cargo");
    let fixture = multi_version_fixture();

    // Sanity: the seed holds both major lines.
    let seed = fixture.read_bytes("Cargo.lock");
    let before = cargo_lock_versions_of("bitflags", &seed);
    assert!(
        before.iter().any(|v| v.starts_with("1.")),
        "seed must hold a bitflags v1 line, got {before:?}"
    );
    assert!(
        before.iter().any(|v| v.starts_with("2.")),
        "seed must hold a bitflags v2 line, got {before:?}"
    );

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(
        upgrade.ok(),
        "upgrade should succeed: {}",
        fixture
            .cooldown(&["upgrade", "--freeze", FREEZE])
            .stderr_str()
    );

    // BOTH lines must survive: `crates/old` keeps a bitflags v1, `crates/new` a bitflags v2. A naive
    // single-target pin would collapse one onto the other.
    let after = cargo_lock_versions_of("bitflags", &fixture.read_bytes("Cargo.lock"));
    assert!(
        after.iter().any(|v| v.starts_with("1.")),
        "bitflags v1 line must survive the upgrade, got {after:?}"
    );
    assert!(
        after.iter().any(|v| v.starts_with("2.")),
        "bitflags v2 line must survive the upgrade, got {after:?}"
    );
}

/// Two independent direct deps whose planned targets share one version string. `futures-core` and
/// `futures-io` release in lockstep (identical version numbers and publish dates) but neither
/// depends on the other, so nothing cascades one pin into the other: each crate only lands if its
/// own `cargo update --precise` pin is issued. Together with the wgpu-family fixture below this
/// guards the one-command-per-pin apply: cargo applies `--precise` to only one spec when several
/// dependency-connected `-p` specs share a single invocation.
const SHARED_TARGET_MANIFEST: &str = indoc! {r#"
    [package]
    name = "cargo-shared-target"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    futures-core = "0.3"
    futures-io = "0.3"
"#};

/// The seed is the newest graph between `futures-core` / `futures-io` 0.3.29 (2023-10-26) and
/// 0.3.30 (2023-12-24); the run horizon is the instant the scenario was written.
const SHARED_TARGET_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2023-11-01T00:00:00Z",
    run: "2026-07-09T21:55:24Z",
};

fn shared_target_fixture() -> Fixture {
    let fixture = Fixture::cargo(SHARED_TARGET_AS_OF);
    fixture
        .write("Cargo.toml", SHARED_TARGET_MANIFEST)
        .write("src/lib.rs", "");
    // The seed horizon holds both at 0.3.29 (2023-10-26) so the FREEZE cutoff (2024-06-01) plans
    // the same matured target for both: 0.3.30 (2023-12-24) — one shared target-version string.
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    let lock = fixture.read_bytes("Cargo.lock");
    for crate_name in ["futures-core", "futures-io"] {
        assert_eq!(
            cargo_lock_versions_of(crate_name, &lock),
            ["0.3.29"],
            "the seed horizon must hold {crate_name} at 0.3.29; {REGISTRY_HISTORY}"
        );
    }
    fixture
}

#[test]
fn upgrade_moves_every_crate_sharing_a_target_version() {
    skip_if_missing!("cargo");
    let fixture = shared_target_fixture();

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(
        upgrade.ok(),
        "upgrade should succeed: {}",
        fixture
            .cooldown(&["upgrade", "--freeze", FREEZE])
            .stderr_str()
    );
    let applied = upgrade.applied_names();
    assert!(
        applied.contains("futures-core") && applied.contains("futures-io"),
        "both crates sharing the target version must be applied, got {applied:?}"
    );

    let lock_after = fixture.read_bytes("Cargo.lock");
    for crate_name in ["futures-core", "futures-io"] {
        assert_eq!(
            cargo_lock_versions_of(crate_name, &lock_after),
            vec!["0.3.30".to_owned()],
            "{crate_name} must land on the shared matured target, not stay at the seed; {REGISTRY_HISTORY}"
        );
    }
}

/// The freeze the two float-and-reconcile regressions below pin: it falls between the wgpu family's
/// matured 29.0.3 (2026-05-02) / zbus family's matured 5.16.0+4.3.2 (2026-05-29 / 2026-04-26) and
/// the too-fresh 29.0.4 / 5.17.0+4.3.3 wave (2026-07-02 / 2026-07-07), so a re-lock floats the
/// families to versions the gate rejects while a matured target exists for every floated node.
const FAMILY_FREEZE: &str = "2026-06-20T00:00:00Z";

/// Just after the too-fresh wave both family regressions float into (wgpu 29.0.4 on 2026-07-02,
/// zbus 5.17.0 and `zbus_names` 4.3.3 on 2026-07-07) and before the next one (zbus 5.18.0 on
/// 2026-07-17), so a re-lock floats each family exactly to that wave.
const FAMILY_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2026-07-08T00:00:00Z",
    run: "2026-07-08T00:00:00Z",
};

/// The real-world shape behind the "0 applied · 58 skipped" regression: a cross-major bump of one
/// direct dep (`wgpu 26 → 29`) drags a whole family of same-versioned, dependency-connected
/// transitives (`wgpu-core`, `wgpu-hal`, `wgpu-types`, `naga`, …) into the lock at the newest
/// in-range version — too fresh under the freeze — and the reconcile pass must mature every one of
/// them down to the shared 29.0.3. Each downgrade must be its own `cargo update` invocation: with
/// the family batched into one multi-`-p --precise` call, cargo silently pinned only the first
/// crate, the residual gate saw the rest still fresh, and the entire upgrade rolled back.
const WGPU_FAMILY_MANIFEST: &str = indoc! {r#"
    [package]
    name = "cargo-wgpu-family"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    wgpu = "26"
"#};

#[test]
fn upgrade_reconciles_a_cross_major_family_float_instead_of_rolling_back() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(FAMILY_AS_OF);
    fixture
        .write("Cargo.toml", WGPU_FAMILY_MANIFEST)
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();

    let upgrade = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FAMILY_FREEZE]);
    assert!(
        upgrade.ok(),
        "upgrade should succeed: {}",
        fixture
            .cooldown(&["upgrade", "--major", "--freeze", FAMILY_FREEZE])
            .stderr_str()
    );
    assert!(
        upgrade.applied_names().contains("wgpu"),
        "the cross-major wgpu bump must land, got {:?}",
        upgrade.applied_names()
    );
    assert!(
        !upgrade.skipped_reasons().contains("transitive_in_cooldown"),
        "a fully reconcilable family float must not roll the batch back: {:?}",
        upgrade.skipped_reasons()
    );

    let lock_after = fixture.read_bytes("Cargo.lock");
    for crate_name in ["wgpu", "wgpu-core", "wgpu-hal", "wgpu-types"] {
        assert_eq!(
            cargo_lock_versions_of(crate_name, &lock_after),
            vec!["29.0.3".to_owned()],
            "{crate_name} must mature to the newest release under the freeze; {REGISTRY_HISTORY}"
        );
    }
}

/// A graph-held violation that only becomes fixable after an earlier reconcile round: upgrading
/// `zbus` 5.12.0 → 5.16.0 floats `zbus_macros` to the too-fresh 5.17.0 (newest satisfying
/// `^5.16.0`), which in turn demands `zbus_names ^4.3.3` — also too fresh, and graph-held at its
/// floor, so round one can only mature `zbus_macros` down. Only once macros sits at 5.16.0 (whose
/// requirement is `^4.3.2`) does `zbus_names` gain a matured target. The reconcile loop must keep
/// re-planning while rounds make progress — terminating on "no new violations" strands
/// `zbus_names` at 4.3.3 and the final gate rolls the whole upgrade back.
const ZBUS_CHAIN_MANIFEST: &str = indoc! {r#"
    [package]
    name = "cargo-zbus-chain"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    zbus = "5"
"#};

fn zbus_chain_fixture() -> Fixture {
    let fixture = Fixture::cargo(FAMILY_AS_OF);
    // The historical pin-project-lite releases this graph admits were yanked.
    // Cargo keeps the original release in the seed lock while resolving the rest of the graph.
    fixture
        .write("Cargo.toml", ZBUS_CHAIN_MANIFEST)
        .write("src/lib.rs", "")
        .write(
            "Cargo.lock",
            indoc! {r#"
                version = 4

                [[package]]
                name = "pin-project-lite"
                version = "0.2.17"
                source = "registry+https://github.com/rust-lang/crates.io-index"
                checksum = "a89322df9ebe1c1578d689c92318e070967d1042b512afbe49518723f4e6d5cd"
            "#},
        );
    fixture
        .run_tool("cargo", &["update", "--workspace"], &[])
        .expect_success();
    // Seed a fully matured (pre-freeze) zbus line: zbus 5.12.0 admits macros ^5.12 / names ^4.2, so
    // the seed holds no violation. The upgrade to 5.16.0 (`zbus_macros ^5.16.0`) then floats macros
    // to 5.17.0 and, through it, names to 4.3.3 — both past the freeze.
    for (spec, precise) in [
        ("zbus", "5.12.0"),
        ("zbus_macros", "5.15.0"),
        ("zbus_names", "4.3.2"),
        ("zvariant", "5.12.0"),
    ] {
        fixture
            .run_tool("cargo", &["update", "-p", spec, "--precise", precise], &[])
            .expect_success();
    }
    fixture
}

#[test]
fn upgrade_reconciles_a_violation_unblocked_by_an_earlier_round() {
    skip_if_missing!("cargo");
    let fixture = zbus_chain_fixture();

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", FAMILY_FREEZE]);
    assert!(
        upgrade.ok(),
        "upgrade should succeed: {}",
        fixture
            .cooldown(&["upgrade", "--freeze", FAMILY_FREEZE])
            .stderr_str()
    );
    assert!(
        upgrade.applied_names().contains("zbus"),
        "the zbus upgrade must land, got {:?}",
        upgrade.applied_names()
    );
    assert!(
        !upgrade.skipped_reasons().contains("transitive_in_cooldown"),
        "a chain reconcilable across rounds must not roll the batch back: {:?}",
        upgrade.skipped_reasons()
    );

    let lock_after = fixture.read_bytes("Cargo.lock");
    for (crate_name, expected) in [
        ("zbus", "5.16.0"),
        ("zbus_macros", "5.16.0"),
        ("zbus_names", "4.3.2"),
    ] {
        assert_eq!(
            cargo_lock_versions_of(crate_name, &lock_after),
            vec![expected.to_owned()],
            "{crate_name} must settle on the newest matured version under the freeze; {REGISTRY_HISTORY}"
        );
    }
}

/// One crate declared twice in a member — `[dependencies] itoa = "1"` beside `[dev-dependencies]
/// itoa = "0.4"` — so the lock holds two version lines and the member has a direct edge into the
/// target major *before* the planned `0.4.8 → 1.0.11` move is attempted (the 1.x line is seeded at
/// exactly the freeze target to recreate the masking shape). The apply must widen *both* manifest
/// entries (stopping at the first leaves `"0.4"` capping the old line forever) and the reach check
/// must demand the old line actually vacates (the pre-existing 1.x edge must not verify the move
/// as applied while the 0.4.8 line sits untouched — a phantom "upgraded" the lock never took,
/// re-reported on every subsequent run).
const DUAL_ENTRY_MANIFEST: &str = indoc! {r#"
    [package]
    name = "cargo-dual-entry"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    itoa = "1"

    [dev-dependencies]
    itoa = "0.4"
"#};

/// The seed is the newest graph between `itoa` 1.0.11 (2024-03-26) and 1.0.12 (2024-11-20); the
/// run horizon is the instant the scenario was written.
const DUAL_ENTRY_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2024-04-01T00:00:00Z",
    run: "2026-07-09T22:31:05Z",
};

fn dual_entry_fixture() -> Fixture {
    let fixture = Fixture::cargo(DUAL_ENTRY_AS_OF);
    fixture
        .write("Cargo.toml", DUAL_ENTRY_MANIFEST)
        .write("src/lib.rs", "");
    // The seed horizon holds the 1.x line at the exact version the freeze will target (itoa
    // 1.0.11, 2024-03-26), so the sibling edge sits precisely at the planned target — the masking
    // shape.
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    assert_eq!(
        cargo_lock_versions_of("itoa", &fixture.read_bytes("Cargo.lock")),
        ["0.4.8", "1.0.11"],
        "the seed horizon must hold both itoa lines, the 1.x one at the freeze target; {REGISTRY_HISTORY}"
    );
    fixture
}

#[test]
fn upgrade_moves_a_dual_entry_crate_for_real_and_converges() {
    skip_if_missing!("cargo");
    let fixture = dual_entry_fixture();

    let first = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert!(
        first.ok(),
        "first upgrade should succeed: {}",
        fixture
            .cooldown(&["upgrade", "--major", "--freeze", FREEZE])
            .stderr_str()
    );
    assert!(
        first.applied_names().contains("itoa"),
        "the dual-entry crate must land, got {:?}",
        first.applied_names()
    );
    assert_eq!(
        cargo_lock_versions_of("itoa", &fixture.read_bytes("Cargo.lock")),
        vec!["1.0.11".to_owned()],
        "the 0.4 line must vacate: both entries settle on the single matured 1.x line; {REGISTRY_HISTORY}"
    );

    // The move must persist: a second run has nothing left to do and the lock stays byte-stable.
    // (The masked variant reported the same phantom "upgraded" row on every run while the lock
    // never changed.)
    let lock_after_first = fixture.read_bytes("Cargo.lock");
    let second = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert_eq!(
        second.summary_applied(),
        0,
        "second upgrade must be a no-op (fixed point)"
    );
    assert_eq!(
        lock_after_first,
        fixture.read_bytes("Cargo.lock"),
        "lock must be byte-identical across the two converged runs"
    );
}

const VERSION_BOUND_MANIFEST: &str = indoc! {r#"
    [package]
    name = "cargo-version-bound"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    clap = { version = ">=3, <4", default-features = false }
"#};

/// The instant the explicit-bound scenario was written.
const VERSION_BOUND_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2026-07-24T13:50:15Z",
    run: "2026-07-24T13:50:15Z",
};

#[test]
fn explicit_upper_bound_holds_until_rewrite() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(VERSION_BOUND_AS_OF);
    fixture
        .write("Cargo.toml", VERSION_BOUND_MANIFEST)
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    let manifest_before = fixture.read_bytes("Cargo.toml");
    let lock_before = fixture.read_bytes("Cargo.lock");
    assert!(
        cargo_lock_versions_of("clap", &lock_before)
            .iter()
            .all(|version| version.starts_with("3.")),
        "the explicit bound must seed clap 3.x; {REGISTRY_HISTORY}"
    );

    let held = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert_eq!(
        held.skipped_reasons_for("clap"),
        ["declared_bound_held".to_owned()].into_iter().collect()
    );
    assert_eq!(manifest_before, fixture.read_bytes("Cargo.toml"));
    assert_eq!(lock_before, fixture.read_bytes("Cargo.lock"));

    let rewritten = fixture.cooldown_json(&["upgrade", "--major", "--rewrite", "--freeze", FREEZE]);
    assert!(rewritten.applied_names().contains("clap"));
    assert!(
        cargo_lock_versions_of("clap", &fixture.read_bytes("Cargo.lock"))
            .iter()
            .any(|version| version.starts_with("4.")),
        "--rewrite must cross the explicit bound"
    );
    assert!(
        !String::from_utf8_lossy(&fixture.read_bytes("Cargo.toml")).contains(">=3, <4"),
        "the crossed bound must be rewritten"
    );
}

/// Requirements that admit less of a line than a caret would, and a `0.0.z` crate, each release of
/// which is a line of its own.
const TIGHT_REQUIREMENT_MANIFEST: &str = indoc! {r#"
    [package]
    name = "cargo-tight-requirements"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    either = "=1.9"
    linux-raw-sys = "0.0.40"
    memchr = "~2.6"
"#};

/// #414: without `--rewrite`, `upgrade` lands only what a requirement admits, however the author
/// spelled it, and a `0.0.z` step is one only `--major` takes, as any other step Cargo treats as
/// incompatible.
#[test]
fn a_tight_requirement_holds_until_rewrite() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(VERSION_BOUND_AS_OF);
    fixture
        .write("Cargo.toml", TIGHT_REQUIREMENT_MANIFEST)
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    let lock_before = fixture.read_bytes("Cargo.lock");

    let plain = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert_eq!(plain.applied_names(), BTreeSet::new(), "{plain:#?}");
    for bounded in ["either", "memchr"] {
        assert_eq!(
            plain.skipped_reasons_for(bounded),
            BTreeSet::from(["declared_bound_held".to_owned()]),
            "{bounded} says what holds it"
        );
    }
    assert_eq!(
        String::from_utf8_lossy(&fixture.read_bytes("Cargo.toml")),
        TIGHT_REQUIREMENT_MANIFEST
    );
    assert_eq!(lock_before, fixture.read_bytes("Cargo.lock"));

    // `--major` takes the incompatible step, and still no requirement the author made tight.
    let major = fixture.cooldown_json(&[
        "upgrade",
        "--major",
        "--package",
        "linux-raw-sys",
        "--package",
        "memchr",
        "--freeze",
        FREEZE,
    ]);
    assert_eq!(
        major.applied_names(),
        BTreeSet::from(["linux-raw-sys".to_owned()]),
        "{major:#?}"
    );

    let rewritten = fixture.cooldown_json(&["upgrade", "--rewrite", "--freeze", FREEZE]);
    assert_eq!(
        rewritten.applied_names(),
        BTreeSet::from(["either".to_owned(), "memchr".to_owned()]),
        "{rewritten:#?}"
    );
}

/// A requirement tighter than a caret bounds an upgrade, not a rollback: `fix` lowers it in the
/// author's own spelling, for a `0.0.z` crate as well.
#[test]
fn fix_rolls_back_a_dependency_with_a_tight_requirement() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(VERSION_BOUND_AS_OF);
    fixture
        .write("Cargo.toml", TIGHT_REQUIREMENT_MANIFEST)
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();

    // Between linux-raw-sys 0.0.39 and 0.0.40, and before memchr 2.6 and either 1.9
    let cutoff = "2022-01-27T21:00:00Z";
    let fixed = fixture.cooldown_json(&["fix", "--freeze", cutoff]);

    assert!(fixed.ok(), "{fixed:#?}");
    assert_eq!(
        String::from_utf8_lossy(&fixture.read_bytes("Cargo.toml")),
        TIGHT_REQUIREMENT_MANIFEST
            .replace("=1.9", "=1.6.1")
            .replace("0.0.40", "0.0.39")
            .replace("~2.6", "~2.4.1")
    );
    let check = fixture.cooldown_json(&["check", "--freeze", cutoff]);
    assert!(check.ok(), "{check:#?}");
}

/// The seed locks bitflags 1.3.2 and itoa 1.0.1, both long before [`FREEZE`].
const RENAMED_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2022-01-01T00:00:00Z",
    run: "2026-07-24T13:50:15Z",
};

/// #415: `upgrade` edits the entry that declares a crate, which its `package` names and its key may
/// not: `bits` is bitflags, and `itoa` is ryu here.
#[test]
fn a_renamed_dependency_is_rewritten_where_it_is_declared() {
    skip_if_missing!("cargo");
    let manifest = indoc! {r#"
        [package]
        name = "cargo-renamed"
        version = "0.1.0"
        edition = "2021"

        [dependencies]
        bits = { package = "bitflags", version = "1.2" }
        digits = { package = "itoa", version = "1.0.1" }
        itoa = { package = "ryu", version = "1.0.5" }
    "#};
    let fixture = Fixture::cargo(RENAMED_AS_OF);
    fixture
        .write("Cargo.toml", manifest)
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();

    let major = fixture.cooldown_json(&[
        "upgrade",
        "--major",
        "--package",
        "bitflags",
        "--freeze",
        FREEZE,
    ]);
    assert_eq!(
        major.applied_names(),
        BTreeSet::from(["bitflags".to_owned()]),
        "{major:#?}"
    );
    let crossed = manifest.replace(
        r#""bitflags", version = "1.2""#,
        r#""bitflags", version = "2.5.0""#,
    );
    assert_eq!(
        String::from_utf8_lossy(&fixture.read_bytes("Cargo.toml")),
        crossed
    );

    let rewritten = fixture.cooldown_json(&[
        "upgrade",
        "--rewrite",
        "--package",
        "itoa",
        "--freeze",
        FREEZE,
    ]);
    assert_eq!(
        rewritten.applied_names(),
        BTreeSet::from(["itoa".to_owned()]),
        "{rewritten:#?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&fixture.read_bytes("Cargo.toml")),
        crossed.replace(
            r#""itoa", version = "1.0.1""#,
            r#""itoa", version = "1.0.11""#
        )
    );
}

/// A crate declared under two names to keep two majors side by side stays so under `--major`, since
/// Cargo refuses a crate that depends on one package under two names.
#[test]
fn two_majors_declared_under_two_names_stay_apart() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(RENAMED_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [package]
                name = "cargo-two-majors"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                itoa = "1"
                itoa04 = { package = "itoa", version = "0.4" }
            "#},
        )
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    let manifest_before = fixture.read_bytes("Cargo.toml");

    let major = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert!(major.ok(), "{major:#?}");
    assert_eq!(major.summary_applied(), 1, "{major:#?}");
    assert_eq!(manifest_before, fixture.read_bytes("Cargo.toml"));
    assert_eq!(
        cargo_lock_versions_of("itoa", &fixture.read_bytes("Cargo.lock")),
        ["0.4.8", "1.0.11"]
    );
}

/// The cutoff admits pest 2.9.3 (2026-10-09) but neither 2.9.4 (2026-10-16) nor 2.9.5, and every
/// version the shared-path-crate fixture seeds was published before it.
const SHARED_PATH_FREEZE: &str = "2026-10-12T00:00:00Z";

/// The seed is the newest graph after pest 2.9.2 (2026-09-21) and before 2.9.3 (2026-10-09):
/// handlebars 6.4.4, stacker 0.1.25, and the `psm` 0.1.32 stacker requires.
/// The run sees `pest_stack_guard` 1.0.1 (2026-11-03T07:13:36Z), which relaxed its `psm = "=0.1.24"`
/// to `^0.1.24`, so a pin of `pest_derive` floats the pest family to the too-fresh 2.9.5 without
/// moving `psm` — the drift the held pin must not let back in through a re-pin.
const SHARED_PATH_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2026-10-01T00:00:00Z",
    run: "2026-11-03T12:00:00Z",
};

/// The four crates of the pest family, which move together.
const PEST_FAMILY: [&str; 4] = ["pest", "pest_derive", "pest_generator", "pest_meta"];

/// The issue #5 layout: a root workspace of `shared` and `app`, and a standalone `nested`
/// workspace whose `tool` reaches `shared` by path, so both locks resolve `shared`'s requirements.
/// `shared` declares `pest = "2"`, which already admits the matured 2.9.3.
/// Both locks hold the pest family at 2.9.2 and `psm` at 0.1.32 through `stacker`, the newest graph
/// of [`SHARED_PATH_AS_OF`]'s seed horizon, while pest 2.9.3 requires `psm = "=0.1.24"`, so the
/// precise pin of pest is refused until `psm` moves too.
/// `consumer_extra` is appended to both consumers' `[dependencies]`.
fn shared_path_crate_fixture(consumer_extra: &str) -> Fixture {
    let consumer = |shared: &str, name: &str| {
        formatdoc! {r#"
            [package]
            name = "{name}"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            shared = {{ path = "{shared}", features = ["pest"] }}
            handlebars = "6"
            stacker = "0.1"
            {consumer_extra}
        "#}
    };
    let fixture = Fixture::cargo(SHARED_PATH_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [workspace]
                members = ["shared", "app"]
                exclude = ["nested"]
                resolver = "2"
            "#},
        )
        .write(
            "shared/Cargo.toml",
            indoc! {r#"
                [package]
                name = "shared"
                version = "0.1.0"
                edition = "2021"

                [features]
                default = []
                pest = ["dep:pest", "dep:pest_derive"]

                [dependencies]
                pest = { version = "2", optional = true }
                pest_derive = { version = "2", optional = true }
            "#},
        )
        .write("shared/src/lib.rs", "")
        .write("app/Cargo.toml", &consumer("../shared", "app"))
        .write("app/src/lib.rs", "")
        .write(
            "nested/Cargo.toml",
            indoc! {r#"
                [workspace]
                members = ["tool"]
                resolver = "2"
            "#},
        )
        .write("nested/tool/Cargo.toml", &consumer("../../shared", "tool"))
        .write("nested/tool/src/lib.rs", "");
    for manifest in ["Cargo.toml", "nested/Cargo.toml"] {
        fixture
            .run_tool(
                "cargo",
                &["generate-lockfile", "--manifest-path", manifest],
                &[],
            )
            .expect_success();
    }
    for lock in ["Cargo.lock", "nested/Cargo.lock"] {
        let pins = toml_lock_pins(&fixture.read_bytes(lock));
        for name in PEST_FAMILY {
            assert_eq!(
                pins.get(name).map(String::as_str),
                Some("2.9.2"),
                "{lock}; {REGISTRY_HISTORY}"
            );
        }
        for (name, version) in [
            ("psm", "0.1.32"),
            ("stacker", "0.1.25"),
            ("handlebars", "6.4.4"),
        ] {
            assert_eq!(
                pins.get(name).map(String::as_str),
                Some(version),
                "{lock}; {REGISTRY_HISTORY}"
            );
        }
    }
    fixture
}

/// Asserts both locks of a [`shared_path_crate_fixture`] hold the whole pest family at the matured
/// 2.9.3, and that cargo accepts the nested lock as it is.
fn assert_both_locks_land_pest(fixture: &Fixture) {
    for lock in ["Cargo.lock", "nested/Cargo.lock"] {
        let pins = toml_lock_pins(&fixture.read_bytes(lock));
        for name in PEST_FAMILY {
            assert_eq!(
                pins.get(name).map(String::as_str),
                Some("2.9.3"),
                "{lock}; {REGISTRY_HISTORY}"
            );
        }
    }
    fixture
        .run_tool(
            "cargo",
            &[
                "metadata",
                "--locked",
                "--format-version",
                "1",
                "--manifest-path",
                "nested/Cargo.toml",
            ],
            &[],
        )
        .expect_success();
}

/// Issue #5: a precise pin another locked crate blocks lands by releasing that crate, so the
/// default mode keeps `shared`'s `pest = "2"` instead of raising it to 2.9.3 and breaking the
/// nested lock that resolves the same manifest.
#[test]
fn upgrade_lands_a_blocked_in_range_pin_without_raising_a_shared_requirement() {
    skip_if_missing!("cargo");
    let fixture = shared_path_crate_fixture("");
    let shared_before = fixture.read_bytes("shared/Cargo.toml");

    let upgraded = fixture.cooldown_json(&["upgrade", "--major", "--freeze", SHARED_PATH_FREEZE]);

    assert_blocked_pin_landed(&fixture, &upgraded, &shared_before);
}

/// CI runners export `CARGO_TERM_COLOR=always`, under which cargo colors its conflict
/// diagnostics; the blocked pin must still land, because cooldown asks cargo for plain output
/// whatever the caller's environment holds.
#[test]
fn upgrade_lands_a_blocked_pin_when_the_environment_requests_cargo_color() {
    skip_if_missing!("cargo");
    let fixture = shared_path_crate_fixture("");
    let shared_before = fixture.read_bytes("shared/Cargo.toml");

    let upgraded = fixture.cooldown_json_env(
        &["upgrade", "--major", "--freeze", SHARED_PATH_FREEZE],
        &[("CARGO_TERM_COLOR", "always")],
    );

    assert_blocked_pin_landed(&fixture, &upgraded, &shared_before);
}

/// Asserts the outcome issue #5 asks for: `shared` keeps its admitting requirement, both locks
/// land the pest family, and the released `psm` is reported as collateral in each project.
fn assert_blocked_pin_landed(fixture: &Fixture, upgraded: &Envelope, shared_before: &[u8]) {
    assert!(upgraded.ok(), "{:?}", upgraded.error_messages());
    assert_eq!(
        String::from_utf8_lossy(&fixture.read_bytes("shared/Cargo.toml")),
        String::from_utf8_lossy(shared_before),
        "an admitting requirement stays as written"
    );
    assert_both_locks_land_pest(fixture);
    // The released `psm` is the collateral the pinned pest requires, reported in each project.
    assert_eq!(
        upgraded.changes_for("psm"),
        vec![ChangeVersions::new("0.1.32", "0.1.24"); 2]
    );
    assert!(
        upgraded.downgraded_names().contains("psm"),
        "{:?}",
        upgraded.downgraded_names()
    );
}

/// A blocker the consumers declare themselves is never moved outside the plan: with `psm = "0.1"`
/// declared beside `stacker`, the pin of pest 2.9.3 stays refused and is held, `psm` keeps its
/// matured 0.1.32, and no requirement is raised to force the move.
///
/// Issue #55: the run horizon sees `pest_stack_guard` 1.0.1, so the pins of the rest of the family
/// float pest to the too-fresh 2.9.5, and the re-pin down to 2.9.3 would then move the declared
/// `psm` after all; the whole family stays where it started instead.
#[test]
fn upgrade_holds_a_pin_whose_blocker_is_a_direct_dependency() {
    skip_if_missing!("cargo");
    let fixture = shared_path_crate_fixture(r#"psm = "0.1""#);
    let shared_before = fixture.read_bytes("shared/Cargo.toml");

    let upgraded = fixture.cooldown_json(&["upgrade", "--major", "--freeze", SHARED_PATH_FREEZE]);

    assert!(upgraded.ok(), "{:?}", upgraded.error_messages());
    assert_eq!(
        String::from_utf8_lossy(&fixture.read_bytes("shared/Cargo.toml")),
        String::from_utf8_lossy(&shared_before),
        "the admitting requirement is not raised to force the move"
    );
    for lock in ["Cargo.lock", "nested/Cargo.lock"] {
        let pins = toml_lock_pins(&fixture.read_bytes(lock));
        for name in PEST_FAMILY {
            assert_eq!(pins.get(name).map(String::as_str), Some("2.9.2"), "{lock}");
        }
        assert_eq!(
            pins.get("psm").map(String::as_str),
            Some("0.1.32"),
            "{lock}"
        );
    }
    assert!(upgraded.changes_for("psm").is_empty(), "{upgraded:?}");
    assert!(
        upgraded.held_conflict_names().contains("pest"),
        "{:?} {:?}",
        upgraded.held_conflict_names(),
        upgraded.skipped_reasons()
    );
}

/// `--rewrite` still raises `shared`'s floor to 2.9.3, which the nested lock — current when the
/// run began — no longer resolves against while `handlebars` binds its pest 2.9.2.
/// The run releases the conflicting locked crates, gates what they resolved to, and leaves both
/// locks on the matured pest.
#[test]
fn rewrite_refreshes_a_lock_a_raised_shared_floor_left_unresolvable() {
    skip_if_missing!("cargo");
    let fixture = shared_path_crate_fixture("");

    let upgraded = fixture.cooldown_json(&[
        "upgrade",
        "--major",
        "--rewrite",
        "--freeze",
        SHARED_PATH_FREEZE,
    ]);

    assert!(upgraded.ok(), "{:?}", upgraded.error_messages());
    let shared = String::from_utf8_lossy(&fixture.read_bytes("shared/Cargo.toml")).into_owned();
    assert!(
        shared.contains(r#"pest = { version = "2.9.3", optional = true }"#),
        "{shared}"
    );
    assert!(
        upgraded.warning_projects().contains("nested")
            && upgraded
                .warning_messages()
                .iter()
                .any(|message| message.contains("stopped resolving")),
        "{:?} {:?}",
        upgraded.warning_projects(),
        upgraded.warning_messages()
    );
    assert_both_locks_land_pest(&fixture);
}

/// `home` 0.5.9 is the newest release at the seed.
const RUST_VERSION_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2024-06-01T00:00:00Z",
    run: "2026-07-24T13:50:15Z",
};

/// After `home` 0.5.11 (2024-12-16), which needs Rust 1.81, and 0.5.12 (2025-10-23), which needs
/// 1.88.
const RUST_VERSION_FREEZE: &str = "2026-01-01T00:00:00Z";

/// #412: where Cargo would pass over a release for the project's `rust-version`, `upgrade` takes
/// the newest one below it and its row for the other says which Rust that needs.
/// A project whose resolver ignores `rust-version` takes the newest.
#[test]
fn a_release_past_the_rust_version_is_passed_over_as_cargo_does() {
    skip_if_missing!("cargo");
    let manifest = |resolver: &str| {
        formatdoc! {r#"
            [package]
            name = "cargo-rust-version"
            version = "0.1.0"
            edition = "2024"
            rust-version = "1.85"
            resolver = "{resolver}"

            [dependencies]
            home = "0.5"
        "#}
    };
    let fixture = Fixture::cargo(RUST_VERSION_AS_OF);
    fixture
        .write("Cargo.toml", &manifest("3"))
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    let locked = || cargo_lock_versions_of("home", &fixture.read_bytes("Cargo.lock"));
    let upgrade = || {
        fixture.cooldown_json(&[
            "upgrade",
            "--strict",
            "--package",
            "home",
            "--freeze",
            RUST_VERSION_FREEZE,
        ])
    };
    assert_eq!(locked(), ["0.5.9"], "{REGISTRY_HISTORY}");

    let supported = upgrade();
    assert!(supported.ok(), "{supported:#?}");
    assert_eq!(locked(), ["0.5.11"], "{supported:#?}");
    let held = supported
        .items()
        .iter()
        .find(|item| item["to"] == "0.5.12")
        .unwrap_or_else(|| panic!("no row for the newer release: {supported:#?}"));
    assert_eq!(held["skipped"]["reason"], "rust_version_held", "{held}");
    assert!(
        held["skipped"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("needs Rust 1.88")),
        "{held}"
    );

    fixture.write("Cargo.toml", &manifest("2"));
    let ignored = upgrade();
    assert!(ignored.ok(), "{ignored:#?}");
    assert_eq!(locked(), ["0.5.12"], "{ignored:#?}");
}

/// A horizon before `pest_stack_guard` 1.0.1 (2026-11-03T07:13:36Z), whose only `1.x` release is
/// then 1.0.0 (2026-10-26).
const HORIZON_PROBE_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2026-11-01T00:00:00Z",
    run: "2026-11-01T00:00:00Z",
};

/// Every cargo fixture relies on cargo honoring its horizon, both in the commands the fixture runs
/// itself and in those cooldown runs for it: `pest_stack_guard = "1"` resolves to 1.0.0 as of
/// 2026-11-01, not to the 1.0.1 the live index serves.
/// A toolchain whose cargo renames or drops `min-publish-age`, or a cooldown that stops honoring
/// `COOLDOWN_CARGO_MIN_PUBLISH_AGE`, fails here, rather than letting every fixture silently resolve
/// against the live index.
#[test]
fn cargo_resolves_as_of_the_fixture_horizon() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(HORIZON_PROBE_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [package]
                name = "cargo-horizon-probe"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                pest_stack_guard = "1"
            "#},
        )
        .write("src/lib.rs", "");
    let horizon_held = |phase: &str| {
        assert_eq!(
            cargo_lock_versions_of("pest_stack_guard", &fixture.read_bytes("Cargo.lock")),
            ["1.0.0"],
            "{phase} must resolve as of the horizon; does this cargo still honor \
             `min-publish-age`?"
        );
    };

    // The fixture's own seed
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    horizon_held("the seed");

    // The lock cooldown generates through `--lock`
    std::fs::remove_file(fixture.root().join("Cargo.lock")).expect("remove the seeded lock");
    let refreshed = fixture.cooldown_json(&["check", "--latest", "--lock"]);
    assert!(refreshed.ok(), "{:?}", refreshed.error_messages());
    horizon_held("cooldown's own lock refresh");
}

/// A crate manifest depending on `pest_stack_guard = "1"`, whose 1.0.0 (2026-10-26) and 1.0.1
/// (2026-11-03) give the native-age tests one release on each side of a fixture horizon.
const NATIVE_AGE_MANIFEST: &str = indoc! {r#"
    [package]
    name = "cargo-native-age"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    pest_stack_guard = "1"
"#};

/// A crates.io publish age older than every `pest_stack_guard` release for years to come, so
/// cargo enforcing it refuses each one, whatever crates.io has published since.
const UNREACHABLE_CARGO_AGE: &str = indoc! {r#"
    [registries.crates-io]
    min-publish-age = "100 months"
"#};

/// The `window` of the outdated row for `name`, as `(minAgeDays, source)`.
fn outdated_window(envelope: &Envelope, name: &str) -> Option<(f64, String)> {
    let window = envelope.items().iter().find_map(|item| {
        (item.get("name").and_then(serde_json::Value::as_str) == Some(name))
            .then(|| item.get("window").cloned())
            .flatten()
    })?;
    let days = window.get("minAgeDays")?.as_f64()?;
    let source = window.get("source")?.as_str()?.to_owned();
    Some((days, source))
}

/// Cargo's own `min-publish-age` is the project's native cooldown policy: with no `cooldown.toml`,
/// `outdated` judges against it instead of the built-in seven days.
#[test]
fn cargo_min_publish_age_is_native_policy() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(HORIZON_PROBE_AS_OF);
    fixture
        .write("Cargo.toml", NATIVE_AGE_MANIFEST)
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();

    // The age goes in after seeding, since a crates.io key would shadow the seed horizon.
    fixture.write(".cargo/config.toml", UNREACHABLE_CARGO_AGE);
    let outdated = fixture.cooldown_json(&["outdated"]);
    assert!(outdated.ok(), "{:?}", outdated.error_messages());
    assert_eq!(
        outdated_window(&outdated, "pest_stack_guard"),
        // Cargo's month is 2,629,746 seconds, so 100 months are 3043.69 days.
        Some((3043.69, "native".to_owned())),
        "cargo's 100-month age must govern the window"
    );

    // An explicit cooldown window outranks the native layer, as for every other tool.
    let overridden = fixture.cooldown_json(&["outdated", "--min-age", "3d"]);
    assert_eq!(
        outdated_window(&overridden, "pest_stack_guard").map(|(days, _)| days),
        Some(3.0)
    );

    // An explicit zero is cargo's opt-out, so it governs as a zero window rather than vanishing
    // in favor of the built-in seven days.
    fixture.write(
        ".cargo/config.toml",
        indoc! {r#"
            [registries.crates-io]
            min-publish-age = "0"
        "#},
    );
    let opted_out = fixture.cooldown_json(&["outdated"]);
    assert!(opted_out.ok(), "{:?}", opted_out.error_messages());
    assert_eq!(
        outdated_window(&opted_out, "pest_stack_guard"),
        Some((0.0, "native".to_owned()))
    );
}

/// cooldown enforces cargo's age itself and lifts it from the cargo commands it runs, so a native
/// age stricter than cooldown's policy cannot make cargo refuse a target the policy admits.
///
/// The run is deliberately unbounded: a fixture horizon reaches cooldown through
/// `COOLDOWN_CARGO_MIN_PUBLISH_AGE`, which replaces the very override under test.
/// The assertions hold for whatever crates.io serves, because cargo refuses every release under
/// the 100-month age; a control run with the age forced back on shows the move needs it lifted.
#[test]
fn cooldown_lands_past_a_stricter_cargo_publish_age() {
    skip_if_missing!("cargo");
    let fixture = Fixture::new();
    fixture
        .write("Cargo.toml", NATIVE_AGE_MANIFEST)
        .write("src/lib.rs", "");
    let unbounded = "the override under test only applies without a fixture horizon";
    fixture
        .run_unbounded(unbounded, "cargo", &["generate-lockfile"], &[])
        .expect_success();
    fixture
        .run_unbounded(
            unbounded,
            "cargo",
            &["update", "-p", "pest_stack_guard", "--precise", "1.0.0"],
            &[],
        )
        .expect_success();
    fixture.write(".cargo/config.toml", UNREACHABLE_CARGO_AGE);

    // Bare cargo refuses to move the crate under the age.
    let refused = fixture.run_unbounded(
        "proving cargo enforces the age on its own",
        "cargo",
        &["update", "-p", "pest_stack_guard", "--precise", "1.0.1"],
        &[],
    );
    assert!(
        !refused.status.success() && refused.stderr_str().contains("minimum age"),
        "cargo must enforce the native age: {}",
        refused.stderr_str()
    );

    // Control: with the age forced back onto cooldown's own cargo commands, the move needs a
    // release cargo refuses (pest_stack_guard 1.0.1 pins a newer psm), so nothing lands.
    let forced = fixture.cooldown_json_env(
        &["upgrade", "--min-age", "1d"],
        &[("COOLDOWN_CARGO_MIN_PUBLISH_AGE", "100 months")],
    );
    assert_eq!(
        cargo_lock_versions_of("pest_stack_guard", &fixture.read_bytes("Cargo.lock")),
        ["1.0.0"],
        "the scenario must need the age lifted: {:?}",
        forced.warning_messages()
    );

    // cooldown, told to use a one-day window, lands a newer release once the age is lifted.
    let upgraded = fixture.cooldown_json(&["upgrade", "--min-age", "1d"]);
    assert!(upgraded.ok(), "{:?}", upgraded.error_messages());
    let landed = cargo_lock_versions_of("pest_stack_guard", &fixture.read_bytes("Cargo.lock"));
    assert!(
        landed.len() == 1 && landed.iter().all(|version| version != "1.0.0"),
        "cooldown must move pest_stack_guard off 1.0.0 despite cargo's age, got {landed:?}"
    );
}

/// `sync` writes the repo-wide window into the cargo config file cargo actually reads, so a bare
/// cargo command honors it, and warns when cargo's resolver switch would ignore it.
#[test]
fn sync_writes_a_publish_age_bare_cargo_honors() {
    skip_if_missing!("cargo");
    // A modern layout, and one where the extensionless `.cargo/config` shadows `config.toml`
    for (existing, written) in [
        (None, ".cargo/config.toml"),
        (Some(".cargo/config"), ".cargo/config"),
    ] {
        let fixture = Fixture::cargo(HORIZON_PROBE_AS_OF);
        fixture
            .write("Cargo.toml", NATIVE_AGE_MANIFEST)
            .write("src/lib.rs", "")
            .write("cooldown.toml", "min-age = \"3000d\"\n");
        if let Some(existing) = existing {
            fixture.write(
                existing,
                indoc! {"
                [net]
                retry = 2
            "},
            );
        }
        fixture
            .run_tool("cargo", &["generate-lockfile"], &[])
            .expect_success();

        let synced = fixture
            .cooldown(&["sync", "--tool", "cargo"])
            .expect_success();
        let config = String::from_utf8_lossy(&fixture.read_bytes(written)).into_owned();
        assert!(
            config.contains(r#"min-publish-age = "3000 days""#),
            "unexpected {written} after sync: {config}, {}",
            synced.stderr_str()
        );
        if existing.is_some() {
            assert!(
                config.contains("retry = 2"),
                "sync must keep {written}: {config}"
            );
            assert!(
                !fixture.root().join(".cargo/config.toml").exists(),
                "sync must not write a config.toml cargo ignores"
            );
        }

        // A second sync finds nothing to change.
        let again = fixture.cooldown_json(&["sync", "--tool", "cargo"]);
        assert_eq!(
            again
                .first_item()
                .and_then(|item| item.get("status").cloned()),
            Some(serde_json::json!("unchanged"))
        );

        // A bare cargo resolve now refuses every release, as the synced age demands.
        std::fs::remove_file(fixture.root().join("Cargo.lock")).expect("remove the seeded lock");
        let refused = fixture.run_unbounded(
            "proving the synced age binds cargo regardless of registry history",
            "cargo",
            &["generate-lockfile"],
            &[],
        );
        assert!(
            !refused.status.success() && refused.stderr_str().contains("minimum age"),
            "bare cargo must honor the synced age: {}",
            refused.stderr_str()
        );
    }
}

/// With cargo's resolver switch set to `allow`, the synced age has no effect on a bare cargo, so
/// `sync` writes it but says so.
///
/// The fixture has no horizon, because a horizon pins the switch to `deny` and would mask the
/// file under test; sync itself resolves nothing.
#[test]
fn sync_warns_when_cargo_ignores_publish_ages() {
    skip_if_missing!("cargo");
    let fixture = Fixture::new();
    fixture
        .write("Cargo.toml", NATIVE_AGE_MANIFEST)
        .write("src/lib.rs", "")
        .write(
            ".cargo/config.toml",
            indoc! {r#"
                [resolver]
                incompatible-publish-age = "allow"
            "#},
        );
    fixture
        .run_unbounded(
            "the seed only makes the project detectable",
            "cargo",
            &["generate-lockfile"],
            &[],
        )
        .expect_success();

    let synced = fixture.cooldown_json(&["sync", "--tool", "cargo"]);
    assert!(synced.ok(), "{:?}", synced.error_messages());
    assert!(
        synced
            .warning_messages()
            .iter()
            .any(|message| message.contains("incompatible-publish-age")),
        "{:?}",
        synced.warning_messages()
    );
}

#[test]
fn a_transitive_can_cross_only_lines_all_its_requirers_admit() {
    skip_if_missing!("cargo");
    let fixture = Fixture::cargo(CONFLICT_AS_OF);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [package]
                name = "counter-board"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                counters = { path = "counters" }
                labels = { path = "labels" }
                itoa = "=1.0.10"
            "#},
        )
        .write("src/lib.rs", "");
    for (name, requirement) in [("counters", "0"), ("labels", ">=0.3, <0.4.8")] {
        fixture
            .write(
                Path::new(name).join("Cargo.toml").to_str().unwrap(),
                &formatdoc! {r#"
                [package]
                name = "{name}"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                digits = {{ package = "itoa", version = "{requirement}" }}
            "#},
            )
            .write(Path::new(name).join("src/lib.rs").to_str().unwrap(), "");
    }
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    fixture
        .run_tool(
            "cargo",
            &["update", "-p", "itoa@0.4.7", "--precise", "0.3.4"],
            &[],
        )
        .expect_success();

    let outdated = fixture.cooldown_json(&["outdated", "--transitive", "--freeze", FREEZE]);
    assert!(
        outdated.items().iter().any(|row| row["name"] == "itoa"
            && row["current"] == "0.3.4"
            && row["adoptableTarget"] == "0.4.7"),
        "{outdated:?}"
    );
    let upgrade = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE]);
    assert!(upgrade.ok(), "{upgrade:?}");
    assert_eq!(
        cargo_lock_versions_of("itoa", &fixture.read_bytes("Cargo.lock")),
        ["0.4.7", "1.0.10"]
    );
    fixture
        .run_tool(
            "cargo",
            &["metadata", "--locked", "--format-version", "1"],
            &[],
        )
        .expect_success();
}

/// nuid 0.4.1 admits rand >=0.8, but 0.5.0 requires ^0.8.
#[test]
fn a_transitive_crossing_cannot_cost_its_requirers_upgrade() {
    skip_if_missing!("cargo");
    let horizon = CargoAsOf {
        seed: "2024-12-01T00:00:00Z",
        run: "2025-03-01T00:00:00Z",
    };
    let fixture = Fixture::cargo(horizon);
    fixture
        .write(
            "Cargo.toml",
            indoc! {r#"
                [package]
                name = "tag-deck"
                version = "0.1.0"
                edition = "2021"
                [dependencies]
                nuid = "0.4"
            "#},
        )
        .write("src/lib.rs", "");
    fixture
        .run_tool("cargo", &["generate-lockfile"], &[])
        .expect_success();
    fixture
        .run_tool(
            "cargo",
            &["update", "-p", "rand", "--precise", "0.8.4"],
            &[],
        )
        .expect_success();
    // With nuid held at 0.4.1, rand can take its patch and then cross.
    let preview = fixture.cooldown_json(&[
        "outdated",
        "--transitive",
        "--freeze",
        horizon.run,
        "--package",
        "rand",
    ]);
    let row = preview.items().iter().find(|row| row["name"] == "rand");
    let row = row.unwrap_or_else(|| panic!("{preview:?}"));
    assert_eq!(row["current"], "0.8.4", "{preview:?}");
    assert_eq!(row["adoptableTarget"], "0.9.0", "{preview:?}");
    // The version that matures next is on the line that the crossing reaches.
    assert_eq!(row["cooldownVersion"], "0.9.1", "{preview:?}");
    let upgrade = fixture.cooldown_json(&[
        "upgrade",
        "--dry-run",
        "--major",
        "--freeze",
        horizon.run,
        "--package",
        "rand",
    ]);
    let rows: Vec<_> = upgrade
        .items()
        .iter()
        .filter(|row| row["name"] == "rand")
        .collect();
    assert_eq!(rows.len(), 1, "{upgrade:?}");
    assert_eq!(rows[0]["from"], "0.8.4");
    assert_eq!(rows[0]["to"], "0.9.0");
    let report = fixture.cooldown_json(&[
        "upgrade",
        "--major",
        "--freeze",
        horizon.run,
        "--package",
        "nuid",
        "--package",
        "rand",
    ]);
    assert!(report.ok(), "{report:?}");
    let lock = fixture.read_bytes("Cargo.lock");
    assert_eq!(
        cargo_lock_versions_of("nuid", &lock),
        ["0.5.0"],
        "{report:?}"
    );
    assert_eq!(cargo_lock_versions_of("rand", &lock), ["0.8.5"]);
}

const SCALE_AS_OF: CargoAsOf = CargoAsOf {
    seed: "2025-02-19T12:00:00Z",
    run: "2025-03-01T00:00:00Z",
};

const SCALE_UPGRADES: &[(&str, &str, &str)] = &[
    ("itoa", "0.4.8", "1.0.14"),
    ("bitflags", "1.3.2", "2.8.0"),
    ("cfg-if", "0.1.10", "1.0.0"),
    ("byteorder", "0.5.3", "1.5.0"),
    ("hex", "0.3.2", "0.4.3"),
];

fn large_workspace(members: &[(&str, &str, &str)]) -> Fixture {
    let fixture = Fixture::cargo(SCALE_AS_OF);
    let package = |dir: &str, name: &str, dependencies: &str| {
        let path = Path::new(dir);
        let manifest = formatdoc! {r#"
            [package]
            name = "{name}"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            {dependencies}
        "#};
        fixture
            .write(path.join("Cargo.toml").to_str().unwrap(), &manifest)
            .write(path.join("src/lib.rs").to_str().unwrap(), "");
    };
    // Each serde release requires exactly its matching serde_derive release.
    // The seed falls just before the pair's February 20 release.
    let root = indoc! {r#"
        serde = "1.0.217"
        serde_derive = "1.0.217"
        ryu = "=1.0.18"
        glint = { path = "glint" }

        [workspace]
        members = ["tiles/*"]
        exclude = ["glint", "kiosk"]
    "#};
    package(".", "nightglass", root);
    for (index, &(name, from, _)) in members.iter().enumerate() {
        let member = format!("tile-{index}");
        let requirement = format!(r#"{name} = "{from}""#);
        package(&format!("tiles/{member}"), &member, &requirement);
    }
    // Only the non-member glint declares base64, so crossing from 0.21 to 0.22
    // depends on cooldown reading its wide transitive requirement.
    package("glint", "glint", r#"base64 = "0""#);
    let nested = indoc! {r#"
        tile-0 = { path = "../tiles/tile-0" }
        memchr = "1.0.2"

        [workspace]
    "#};
    package("kiosk", "kiosk", nested);
    let cargo = |args: &[&str]| {
        fixture.run_tool("cargo", args, &[]).expect_success();
    };
    cargo(&["generate-lockfile"]);
    cargo(&["generate-lockfile", "--manifest-path", "kiosk/Cargo.toml"]);
    cargo(&["update", "-p", "base64", "--precise", "0.21.7"]);
    fixture
}

/// The nested workspace resolves tile-0 too, so changing its itoa requirement
/// must update both locks alongside the nested workspace's own upgrade.
#[test]
fn large_workspace_lands_every_independent_upgrade() {
    skip_if_missing!("cargo");
    let members = SCALE_UPGRADES.repeat(100);
    let fixture = large_workspace(&members);
    let before = fixture.read_bytes("Cargo.lock");
    assert_eq!(cargo_lock_versions_of("base64", &before), ["0.21.7"]);

    let freeze = SCALE_AS_OF.run;
    let args = ["upgrade", "--major", "--rewrite", "--freeze", freeze];
    let first = fixture.cooldown_json(&args);
    assert!(first.ok(), "{first:?}");
    let lock = fixture.read_bytes("Cargo.lock");
    let assert_requirement = |path: &str, name: &str, to: &str| {
        let text = String::from_utf8(fixture.read_bytes(path)).unwrap();
        let manifest: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(
            manifest["dependencies"][name].as_str(),
            Some(to),
            "{path} {name}"
        );
    };
    for (index, &(name, _, to)) in members.iter().enumerate() {
        assert_requirement(&format!("tiles/tile-{index}/Cargo.toml"), name, to);
    }
    for &(name, from, to) in SCALE_UPGRADES {
        let expected = ChangeVersions::new(from, to);
        assert_eq!(first.applied_change_for(name), Some(expected), "{name}");
        assert_eq!(cargo_lock_versions_of(name, &lock), [to], "{name}");
    }
    for name in ["serde", "serde_derive"] {
        assert_requirement("Cargo.toml", name, "1.0.218");
        let expected = ChangeVersions::new("1.0.217", "1.0.218");
        assert_eq!(first.applied_change_for(name), Some(expected), "{name}");
        assert_eq!(cargo_lock_versions_of(name, &lock), ["1.0.218"], "{name}");
    }
    // Only the non-member glint declares base64, so the report can prove
    // the two lock releases separately without pairing them through a member.
    let releases = first.lock_releases(".");
    for row in ["-base64 0.21.7", "+base64 0.22.1"] {
        assert!(
            releases.iter().any(|release| release == row),
            "{row}: {releases:?}"
        );
    }
    assert_eq!(cargo_lock_versions_of("base64", &lock), ["0.22.1"]);
    assert_eq!(cargo_lock_versions_of("ryu", &lock), ["1.0.18"]);
    let nested = fixture.read_bytes("kiosk/Cargo.lock");
    assert_eq!(
        first.applied_change_for("memchr"),
        Some(ChangeVersions::new("1.0.2", "2.7.4"))
    );
    assert_requirement("kiosk/Cargo.toml", "memchr", "2.7.4");
    assert_eq!(cargo_lock_versions_of("memchr", &nested), ["2.7.4"]);
    assert_eq!(cargo_lock_versions_of("itoa", &nested), ["1.0.14"]);

    for manifest in ["Cargo.toml", "kiosk/Cargo.toml"] {
        let metadata = [
            "metadata",
            "--locked",
            "--format-version",
            "1",
            "--manifest-path",
            manifest,
        ];
        fixture.run_tool("cargo", &metadata, &[]).expect_success();
    }
    let check = fixture.cooldown_json(&["check", "--freeze", freeze]);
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
    for report in [&first, &second] {
        assert_eq!(report.summary_skipped(), 1, "{report:?}");
        let detail = report.skip_detail_for("ryu").unwrap_or_default();
        assert!(detail.contains("pinned to exactly 1.0.18"), "{detail}");
    }
}
