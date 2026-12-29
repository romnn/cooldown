//! End-to-end convergence tests that drive the REAL `uv` resolver against fixtures generated on
//! the fly in temp dirs. These guard the uv adapter's whole-graph re-resolve: an earlier band-aid
//! shipped a regression that broke `fix` precisely because no integration test exercised the real
//! tool.
//!
//! # Determinism
//!
//! Absolute cutoffs select releases from PyPI history.
//! The seed cutoff belongs to the fixture alone, so let uv drop it before the test.
//! Each project starts with a lock its own settings accept.
//!
//! # The conflict
//!
//! The fixture reproduces the proven resolver conflict: `huggingface-hub`'s 1.x line requires
//! `typer<0.26.0`, while typer's own newest matured release (0.26.7) is past it. At the freeze
//! cutoff the whole-graph upgrade resolve cannot land both newest-huggingface-hub and
//! newest-typer; cooldown adopts the newest typer and accepts a collateral huggingface-hub
//! downgrade, then holds huggingface-hub's newer line out (it would force typer back down).
//!
//! Sibling files cover the other adapters whose whole-graph re-resolve is now fixed, each reusing the
//! tool-agnostic `support/` harness: a fixture generator (manifest + seeding via the ecosystem's own
//! package manager) and a `PinParser`, then the same invariant assertions on the returned `Envelope`.
//! `convergence_cargo.rs` seeds via `cargo generate-lockfile` (`Cargo.lock` reuses
//! `support::toml_lock_pins`); `convergence_go.rs` seeds via `go mod tidy` (`support::go_mod_pins`);
//! `convergence_pnpm.rs` seeds via `pnpm install --lockfile-only --config.minimumReleaseAge=<m>`
//! (`support::pnpm_lock_pins`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration-test code; a failing assertion or missing fixture SHOULD panic (clippy.toml allows unwrap/expect/panic in tests)"
)]

mod support;

use indoc::{formatdoc, indoc};
use std::collections::BTreeMap;
use support::{ChangeVersions, Envelope, Fixture, changed_packages, toml_lock_pins};

/// The absolute resolution cutoff. At this instant the huggingface-hub/typer conflict exists in
/// PyPI's immutable history, so the resolve is reproducible forever.
const FREEZE: &str = "2026-06-07T00:00:00Z";

/// A later cutoff used only to seed a genuinely too-fresh starting lock for the `fix` test: deps
/// resolved here are newer than `FREEZE`, so evaluating them under `--freeze FREEZE` flags them as
/// cooldown violations to mature down.
const FREEZE_LATER: &str = "2026-06-20T00:00:00Z";

/// The Python interpreter the fixture pins. uv's resolution is sensitive to the interpreter's
/// environment markers, so pinning a fixed minor keeps both the seed `uv lock` and cooldown's
/// internal re-resolve on the same interpreter — a prerequisite for a byte-reproducible lock. uv
/// downloads this interpreter on demand if the machine lacks it.
const PYTHON_VERSION: &str = "3.12";

/// The conflict fixture manifest. `certifi` is a direct dep with a loose floor so the manifest
/// admits older matured versions (this is what makes the `fix` downgrades land); huggingface-hub
/// and typer carry the mutually-exclusive requirement that drives the upgrade conflict.
const PYPROJECT: &str = indoc! {r#"
    [project]
    name = "cooldown-conflict-fixture"
    version = "0.1.0"
    requires-python = ">=3.10"
    dependencies = [
        "huggingface-hub>=0.30.0",
        "typer>=0.24.0",
        "certifi>=2026.1.1",
    ]
"#};

/// Seed at a fixed date, then let the pinned uv keep those versions under the project's settings.
fn seed_lock(fixture: &Fixture, cutoff: &str) {
    fixture
        .run_tool("uv", &["lock", "--exclude-newer", cutoff], &[])
        .expect_success();
    fixture.run_tool("uv", &["lock"], &[]).expect_success();
}

fn check_lock(fixture: &Fixture) {
    fixture
        .run_tool("uv", &["lock", "--check"], &[])
        .expect_success();
}

/// The applied rows of `report` that name `name`.
fn applied_rows<'report>(
    report: &'report Envelope,
    name: &str,
) -> impl Iterator<Item = &'report serde_json::Value> {
    report.items().iter().filter(move |item| {
        item.get("name").and_then(serde_json::Value::as_str) == Some(name)
            && item.get("applied").and_then(serde_json::Value::as_bool) == Some(true)
    })
}

/// The member paths every applied row of `name` in `report` names, in report order.
fn member_paths<'report>(report: &'report Envelope, name: &str) -> Vec<&'report str> {
    applied_rows(report, name)
        .filter_map(|item| item.get("members").and_then(serde_json::Value::as_array))
        .flatten()
        .filter_map(|member| member.get("path").and_then(serde_json::Value::as_str))
        .collect()
}

/// The release rows a run whose every version change is a row gives between the locks `before`
/// and `after`, sorted: one per package it dropped, as `-name version`, and one per package it
/// added, as `+name version`, which uv.lock reports as no move.
fn added_or_dropped(before: &[u8], after: &[u8]) -> Vec<String> {
    let (before, after) = (toml_lock_pins(before), toml_lock_pins(after));
    let only = |sign: &str, pins: &BTreeMap<String, String>, other: &BTreeMap<String, String>| {
        pins.iter()
            .filter(|(name, _)| !other.contains_key(*name))
            .map(|(name, version)| format!("{sign}{name} {version}"))
            .collect::<Vec<_>>()
    };
    let mut releases = only("-", &before, &after);
    releases.extend(only("+", &after, &before));
    releases.sort();
    releases
}

/// The release rows of `report`'s root project, sorted.
fn sorted_releases(report: &Envelope) -> Vec<String> {
    let mut releases = report.lock_releases(".");
    releases.sort();
    releases
}

fn conflict_fixture(seed_cutoff: &str) -> Fixture {
    let fixture = Fixture::new();
    fixture.write("pyproject.toml", PYPROJECT);
    fixture.write(".python-version", PYTHON_VERSION);
    seed_lock(&fixture, seed_cutoff);
    fixture
}

#[test]
fn upgrade_converges_to_a_fixed_point() {
    skip_if_missing!("uv");
    let fixture = conflict_fixture(FREEZE);
    let lock_before = fixture.read_bytes("uv.lock");

    // First upgrade: cooldown re-resolves the whole graph under the freeze cutoff.
    // It cannot land both newest-huggingface-hub and newest-typer, so it adopts newest typer and
    // accepts a collateral huggingface-hub downgrade.
    // The project's own declarations of both continue in uv.lock, so each move is a row, and only
    // a package the re-resolve added or dropped is a release row of its own.
    let first = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(first.ok(), "first upgrade should succeed");
    assert_eq!(
        first.lock_status(),
        Some("current"),
        "first upgrade re-locks"
    );
    assert!(
        first.summary_applied() >= 1,
        "first upgrade should apply the conflict move, got {}",
        first.summary_applied()
    );
    let lock_after_first = fixture.read_bytes("uv.lock");
    assert_eq!(
        sorted_releases(&first),
        added_or_dropped(&lock_before, &lock_after_first)
    );
    assert!(first.warnings_of_kind("unpaired_move").is_empty());

    // Second upgrade: already at the fixed point, so nothing moves and the lock is byte-identical.
    let second = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert_eq!(
        second.summary_applied(),
        0,
        "second upgrade must be a no-op (fixed point)"
    );
    let lock_after_second = fixture.read_bytes("uv.lock");
    assert_eq!(
        lock_after_first, lock_after_second,
        "lock must be byte-identical across the two converged runs"
    );
}

/// An upgrade moves the packages it planned and leaves the others alone: one whose only update is a
/// major stays without `--major`, and `--package` keeps every other package where it is (#425).
#[test]
fn upgrade_moves_only_the_planned_packages() {
    skip_if_missing!("uv");
    let fixture = Fixture::new();
    fixture.write(
        "pyproject.toml",
        indoc! {r#"
            [project]
            name = "cooldown-uv-open-requirements"
            version = "0.1.0"
            requires-python = ">=3.10"
            dependencies = ["attrs>=22", "click>=8.0", "idna>=3"]
        "#},
    );
    fixture.write(".python-version", PYTHON_VERSION);
    seed_lock(&fixture, "2024-01-15T00:00:00Z");
    let seeded = fixture.read_bytes("uv.lock");
    let moved = |fixture: &Fixture| {
        changed_packages(&seeded, &fixture.read_bytes("uv.lock"), toml_lock_pins)
            .into_iter()
            .collect::<Vec<_>>()
    };

    let one = fixture.cooldown_json(&["upgrade", "--package", "click", "--freeze", FREEZE]);
    assert!(one.ok(), "{one:?}");
    assert_eq!(moved(&fixture), ["click"]);

    // attrs numbers its releases by year, so each new year is a major.
    let all = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(all.ok(), "{all:?}");
    assert_eq!(moved(&fixture), ["click", "idna"]);
    check_lock(&fixture);
}

#[test]
fn upgrade_reports_every_moved_version_no_silent_change() {
    skip_if_missing!("uv");
    let fixture = conflict_fixture(FREEZE);

    let lock_before = fixture.read_bytes("uv.lock");
    let report = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    let lock_after = fixture.read_bytes("uv.lock");

    // Compute the packages whose pinned version changed in the lock, independent of the report:
    // each is exactly one applied row, from its pin before the run to its pin after it, since the
    // project's own declaration of each continues in uv.lock.
    // Only a package the re-resolve added or dropped is a release row instead, as the click the
    // new typer no longer needs is at this freeze.
    let moved_in_lock = changed_packages(&lock_before, &lock_after, toml_lock_pins);
    assert!(
        !moved_in_lock.is_empty(),
        "the upgrade should have moved at least one package"
    );
    let (pins_before, pins_after) = (toml_lock_pins(&lock_before), toml_lock_pins(&lock_after));
    for name in &moved_in_lock {
        let rows: Vec<ChangeVersions> = applied_rows(&report, name)
            .filter_map(|item| {
                Some(ChangeVersions::new(
                    item.get("from")?.as_str()?,
                    item.get("to")?.as_str()?,
                ))
            })
            .collect();
        assert_eq!(
            rows,
            [ChangeVersions::new(&pins_before[name], &pins_after[name])],
            "{name}: {report:?}"
        );
        // The root declares every package the conflict moves.
        assert_eq!(member_paths(&report, name), ["."], "{name}: {report:?}");
    }
    assert_eq!(
        report.applied_names(),
        moved_in_lock,
        "no row reports a package the lock did not move"
    );
    assert_eq!(
        sorted_releases(&report),
        added_or_dropped(&lock_before, &lock_after),
        "{report:?}"
    );
    assert!(
        report.warnings_of_kind("unpaired_move").is_empty(),
        "{report:?}"
    );

    // The collateral move specifically: huggingface-hub is downgraded to make room for newest
    // typer.
    assert!(
        report.downgraded_names().contains("huggingface-hub"),
        "{report:?}"
    );
}

/// The cutoff pair for the transitive-advance fixture. Seeding at the earlier cutoff locks the
/// undeclared transitive `certifi` at 2024.8.30 (2024-08-30, the newest release then);
/// 2024.12.14 matures under the later cutoff while 2025.1.31 stays outside it.
const TRANSITIVE_ADVANCE_SEED: &str = "2024-10-01T00:00:00Z";
const TRANSITIVE_ADVANCE_FREEZE: &str = "2025-01-01T00:00:00Z";

/// The transitive-advance manifest, uv's analogue of the cargo `rand_core` shape: `requests` is
/// exact-pinned so the direct layer is inert (2.32.3, 2024-05-29, is also its own newest release
/// under both cutoffs — 2.32.4 is 2025-06-09), and no project requirement declares its transitive
/// `certifi` (requests admits `certifi>=2017.4.17`). Only graph-wide transitive advance can move
/// the standalone certifi line.
const TRANSITIVE_ADVANCE_PYPROJECT: &str = indoc! {r#"
    [project]
    name = "cooldown-uv-transitive-advance"
    version = "0.1.0"
    requires-python = ">=3.10"
    dependencies = [
        "requests==2.32.3",
    ]
"#};

#[test]
fn upgrade_advances_a_matured_transitive_no_direct_pin_drags() {
    skip_if_missing!("uv");
    let fixture = Fixture::new();
    fixture.write("pyproject.toml", TRANSITIVE_ADVANCE_PYPROJECT);
    // uv would also admit certifi 2025.1.31 under this project's own cutoff.
    fixture.write("uv.toml", r#"exclude-newer = "2025-02-01T00:00:00Z""#);
    fixture.write(".python-version", PYTHON_VERSION);
    seed_lock(&fixture, TRANSITIVE_ADVANCE_SEED);
    let pins_before = toml_lock_pins(&fixture.read_bytes("uv.lock"));
    assert_eq!(
        pins_before.get("certifi").map(String::as_str),
        Some("2024.8.30"),
        "seed sanity: PyPI history as of the seed cutoff locks certifi at 2024.8.30"
    );
    assert_eq!(
        pins_before.get("requests").map(String::as_str),
        Some("2.32.3"),
        "seed sanity: the exact pin"
    );

    let report = fixture.cooldown_json(&["upgrade", "--freeze", TRANSITIVE_ADVANCE_FREEZE]);
    assert!(report.ok(), "upgrade should succeed");
    assert!(
        report.applied_names().contains("certifi"),
        "the transitive advance must be its own applied row, got {:?}",
        report.applied_names()
    );
    assert!(
        !report.applied_names().contains("requests"),
        "the exact-pinned parent must not move"
    );
    check_lock(&fixture);
    let pins_after = toml_lock_pins(&fixture.read_bytes("uv.lock"));
    assert_eq!(
        pins_after.get("certifi").map(String::as_str),
        Some("2024.12.14"),
        "certifi advances to the newest release matured under the freeze"
    );
    assert_eq!(
        pins_after.get("requests").map(String::as_str),
        Some("2.32.3"),
        "the exact pin stays"
    );

    // Converged: a second run under the same freeze plans nothing new.
    let second = fixture.cooldown_json(&["upgrade", "--freeze", TRANSITIVE_ADVANCE_FREEZE]);
    assert!(second.ok(), "converged re-run should succeed");
    assert!(
        second.applied_names().is_empty(),
        "a converged graph re-applies to a fixed point, got {:?}",
        second.applied_names()
    );
}

/// The transitive-advance project with `certifi` held at its seeded version by the project's own
/// `[tool.uv] constraint-dependencies`: `requests` is the only package that reaches `certifi`,
/// and it admits every newer release, so it has nothing to do with the hold.
const CONSTRAINT_PIN_PYPROJECT: &str = indoc! {r#"
    [project]
    name = "cooldown-uv-constraint-pin"
    version = "0.1.0"
    requires-python = ">=3.10"
    dependencies = [
        "requests==2.32.3",
    ]

    [tool.uv]
    constraint-dependencies = ["certifi==2024.8.30"]
"#};

/// The constraint that holds `certifi` in [`CONSTRAINT_PIN_PYPROJECT`], as its held row names it.
const CONSTRAINT_PIN_DETAIL: &str = "held: pyproject.toml [tool.uv] constraint-dependencies declares certifi==2024.8.30, which excludes 2024.12.14";

/// A hold caused by the project's own exact constraint names that constraint and its manifest,
/// in `upgrade` and in `outdated`, and never blames the package that merely pulls the candidate
/// in (issue #97).
#[test]
fn a_constraint_pin_is_named_as_the_hold_not_its_requirer() {
    skip_if_missing!("uv");
    let fixture = Fixture::new();
    fixture.write("pyproject.toml", CONSTRAINT_PIN_PYPROJECT);
    fixture.write(".python-version", PYTHON_VERSION);
    seed_lock(&fixture, TRANSITIVE_ADVANCE_SEED);
    assert_eq!(
        toml_lock_pins(&fixture.read_bytes("uv.lock"))
            .get("certifi")
            .map(String::as_str),
        Some("2024.8.30"),
        "seed sanity: the constraint locks certifi at its pin"
    );

    // certifi 2024.12.14 matured under the freeze, so it is planned; the resolve keeps the
    // constraint's version, and the row says which declaration holds it.
    let report = fixture.cooldown_json(&["upgrade", "--freeze", TRANSITIVE_ADVANCE_FREEZE]);
    assert!(report.ok(), "upgrade should succeed");
    assert_eq!(
        report.skipped_reasons_for("certifi"),
        ["pin_held".to_owned()].into_iter().collect()
    );
    assert_eq!(
        report.skip_detail_for("certifi").as_deref(),
        Some(CONSTRAINT_PIN_DETAIL)
    );
    assert_ne!(
        report.skipped_offending_for("certifi").as_deref(),
        Some("requests"),
        "the hold is the candidate's own, not requests'"
    );
    assert_eq!(
        toml_lock_pins(&fixture.read_bytes("uv.lock"))
            .get("certifi")
            .map(String::as_str),
        Some("2024.8.30"),
        "the constraint keeps certifi in place"
    );

    // `outdated` verifies the same target and blocks it with the same reason.
    let outdated = fixture.cooldown_json(&[
        "outdated",
        "--transitive",
        "--freeze",
        TRANSITIVE_ADVANCE_FREEZE,
    ]);
    assert_eq!(
        outdated
            .item_field_str("certifi", "blockedReason")
            .as_deref(),
        Some(CONSTRAINT_PIN_DETAIL)
    );
}

/// A direct dependency whose own requirement admits newer releases while the project's
/// `[tool.uv] constraint-dependencies` caps it below them.
const CONSTRAINT_BOUND_PYPROJECT: &str = indoc! {r#"
    [project]
    name = "cooldown-uv-constraint-bound"
    version = "0.1.0"
    requires-python = ">=3.10"
    dependencies = [
        "requests==2.32.3",
        "certifi>=2024.2.2",
    ]

    [tool.uv]
    constraint-dependencies = ["certifi<2024.12"]
"#};

/// A project constraint that bounds a direct dependency holds it as a declared bound, and the
/// upgrade leaves the dependency's own requirement alone: raising its floor past the constraint
/// would only make the resolve unsatisfiable.
#[test]
fn a_constraint_bound_holds_a_direct_dependency_without_rewriting_it() {
    skip_if_missing!("uv");
    let fixture = Fixture::new();
    fixture.write("pyproject.toml", CONSTRAINT_BOUND_PYPROJECT);
    fixture.write(".python-version", PYTHON_VERSION);
    seed_lock(&fixture, TRANSITIVE_ADVANCE_SEED);
    let manifest_before = fixture.read_bytes("pyproject.toml");

    let report = fixture.cooldown_json(&["upgrade", "--freeze", TRANSITIVE_ADVANCE_FREEZE]);
    assert!(report.ok(), "upgrade should succeed");
    assert_eq!(
        report.summary_errors(),
        0,
        "the resolve must stay satisfiable"
    );
    assert_eq!(
        report.skipped_reasons_for("certifi"),
        ["declared_bound_held".to_owned()].into_iter().collect()
    );
    assert_eq!(
        report.skip_detail_for("certifi").as_deref(),
        Some(
            "held: pyproject.toml [tool.uv] constraint-dependencies declares certifi<2024.12, which excludes 2024.12.14"
        )
    );
    assert_eq!(
        manifest_before,
        fixture.read_bytes("pyproject.toml"),
        "the project's own certifi requirement is not widened against its constraint"
    );
    assert_eq!(
        toml_lock_pins(&fixture.read_bytes("uv.lock"))
            .get("certifi")
            .map(String::as_str),
        Some("2024.8.30")
    );
}

#[test]
fn outdated_agrees_with_upgrade() {
    skip_if_missing!("uv");
    let fixture = conflict_fixture(FREEZE);

    // Converge to the fixed point first, so `outdated` and `upgrade` describe the same stable state.
    fixture
        .cooldown(&["upgrade", "--freeze", FREEZE])
        .expect_success();

    let outdated = fixture.cooldown_json(&["outdated", "--freeze", FREEZE, "--transitive"]);
    let blocked = outdated.outdated_with_status("blocked");
    let adoptable = outdated.outdated_with_status("adoptable");

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE, "--dry-run"]);
    let held = upgrade.held_conflict_names();

    assert!(
        !blocked.is_empty(),
        "the conflict should leave at least one blocked dep (huggingface-hub)"
    );
    assert!(
        held.is_subset(&blocked),
        "every held candidate must be blocked by outdated: held={held:?}, blocked={blocked:?}"
    );
    assert!(
        adoptable.is_disjoint(&held),
        "nothing `outdated` calls adoptable may be held by upgrade: adoptable={adoptable:?}, held={held:?}"
    );
}

#[test]
fn upgrade_dry_run_agrees_with_real_upgrade() {
    skip_if_missing!("uv");

    // Real upgrade on one fixture.
    let real_fixture = conflict_fixture(FREEZE);
    real_fixture
        .cooldown(&["upgrade", "--freeze", FREEZE])
        .expect_success();
    let real = real_fixture.cooldown_json(&["upgrade", "--freeze", FREEZE, "--dry-run"]);
    let real_held = real.held_conflict_names();

    // Dry-run on a separate identical fixture (same converged state): the held set must match and
    // the lock must be untouched by the dry run.
    let dry_fixture = conflict_fixture(FREEZE);
    dry_fixture
        .cooldown(&["upgrade", "--freeze", FREEZE])
        .expect_success();
    let lock_before = dry_fixture.read_bytes("uv.lock");
    let dry = dry_fixture.cooldown_json(&["upgrade", "--freeze", FREEZE, "--dry-run"]);
    let dry_held = dry.held_conflict_names();
    let lock_after = dry_fixture.read_bytes("uv.lock");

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
    skip_if_missing!("uv");

    // Seed a genuinely too-fresh lock: resolved at the LATER cutoff, so several deps are newer than
    // FREEZE and are cooldown violations under it.
    let fixture = conflict_fixture(FREEZE_LATER);

    // `fix` matures the too-fresh deps down to versions at or before the freeze cutoff and re-locks.
    let fixed = fixture.cooldown_json(&["fix", "--freeze", FREEZE]);
    assert!(fixed.ok(), "fix should succeed");
    assert_eq!(fixed.lock_status(), Some("current"), "fix re-locks cleanly");
    assert!(
        fixed.summary_applied() >= 1,
        "fix should downgrade at least one too-fresh dep, got {}",
        fixed.summary_applied()
    );
    assert_eq!(fixed.summary_errors(), 0, "fix should not error");
    check_lock(&fixture);

    // check now passes: nothing in the lock is younger than the freeze cutoff.
    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE]);
    assert!(check.ok(), "check must pass after fix");
    assert_eq!(check.summary_violations(), 0, "no violations remain");

    let lock_after_fix = fixture.read_bytes("uv.lock");

    // Re-running fix is idempotent: nothing left to mature, lock byte-identical.
    let again = fixture.cooldown_json(&["fix", "--freeze", FREEZE]);
    assert_eq!(
        again.summary_applied(),
        0,
        "second fix must be a no-op (idempotent)"
    );
    assert_eq!(
        lock_after_fix,
        fixture.read_bytes("uv.lock"),
        "second fix must leave the lock byte-identical"
    );
}

/// A project whose build backend is declared with a deliberately old floor in
/// `[build-system].requires`, alongside one ordinary dependency. uv resolves the build backend in an
/// isolated environment and never records it in `uv.lock`, so only cooldown's manifest-constraint
/// path can surface it — these tests exercise that path end to end against the real resolver.
const BUILD_BACKEND_PYPROJECT: &str = indoc! {r#"
    [project]
    name = "cooldown-build-backend-fixture"
    version = "0.1.0"
    requires-python = ">=3.10"
    dependencies = [
        "certifi>=2024.1.1",
    ]

    [build-system]
    requires = ["hatchling>=1.18.0"]
    build-backend = "hatchling.build"
"#};

/// Seed the lock at `FREEZE` so the ordinary dependency (`certifi`) is already at its newest matured
/// version: the only thing left to move is the build-backend floor, isolating the manifest-constraint
/// path (no lock change at all).
fn build_backend_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write("pyproject.toml", BUILD_BACKEND_PYPROJECT);
    fixture.write(".python-version", PYTHON_VERSION);
    seed_lock(&fixture, FREEZE);
    fixture
}

/// The `name>=X` lower-bound version declared anywhere in a `pyproject.toml`, as a list of numeric
/// components for order-correct comparison (`1.30.1` > `1.18.0`, which a string compare misorders).
fn requirement_floor(pyproject: &str, name: &str) -> Option<Vec<u64>> {
    let needle = format!("{name}>=");
    let start = pyproject.find(&needle)? + needle.len();
    let rest = &pyproject[start..];
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(rest.len());
    Some(
        rest[..end]
            .split('.')
            .map(|component| component.parse().unwrap_or(0))
            .collect(),
    )
}

#[test]
fn outdated_surfaces_a_build_backend_requirement() {
    skip_if_missing!("uv");
    let fixture = build_backend_fixture();

    // hatchling lives only in `[build-system].requires` and is absent from `uv.lock`, yet `outdated`
    // must report it adoptable — the local flow now sees the same update Dependabot opens a PR for.
    let outdated = fixture.cooldown_json(&["outdated", "--freeze", FREEZE]);
    let adoptable = outdated.outdated_with_status("adoptable");
    assert!(
        adoptable.contains("hatchling"),
        "outdated must surface the build-backend requirement as adoptable, got {adoptable:?}"
    );
}

#[test]
fn upgrade_raises_the_build_backend_floor_without_touching_the_lock() {
    skip_if_missing!("uv");
    let fixture = build_backend_fixture();
    let seed_floor =
        requirement_floor(BUILD_BACKEND_PYPROJECT, "hatchling").expect("seed floor parses");
    let lock_before = fixture.read_bytes("uv.lock");

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(
        upgrade.ok(),
        "upgrade should succeed: {}",
        upgrade.held_conflict_names().len()
    );
    // The floor row stands on the manifest alone, so it survives the replacement of the lock's
    // rows by its proven moves, of which an identical lock has none, nor any release it gained
    // or lost.
    assert_eq!(
        upgrade.applied_names(),
        ["hatchling".to_owned()].into_iter().collect(),
        "upgrade must report the build-backend floor as its only applied row"
    );
    assert!(
        upgrade.warnings_of_kind("unpaired_move").is_empty(),
        "{upgrade:?}"
    );

    // The floor was raised in pyproject.toml…
    let after = String::from_utf8(fixture.read_bytes("pyproject.toml")).expect("utf8 pyproject");
    let new_floor = requirement_floor(&after, "hatchling").expect("new floor parses");
    assert!(
        new_floor > seed_floor,
        "build-backend floor must be raised above the seed {seed_floor:?}, got {new_floor:?}"
    );

    // …and the lock is byte-identical: uv never records the build backend, so adopting a newer one
    // is a manifest-only change with no resolution to redo.
    assert_eq!(
        lock_before,
        fixture.read_bytes("uv.lock"),
        "raising a build-backend floor must not touch uv.lock"
    );
    assert!(
        !String::from_utf8_lossy(&fixture.read_bytes("uv.lock")).contains("hatchling"),
        "the build backend is never locked"
    );

    // Re-running is idempotent: the floor is already current, so nothing moves.
    let again = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(
        !again.applied_names().contains("hatchling"),
        "a second upgrade must not move the already-current build-backend floor"
    );
    assert_eq!(
        after,
        String::from_utf8(fixture.read_bytes("pyproject.toml")).expect("utf8 pyproject"),
        "a converged build-backend floor leaves pyproject.toml byte-identical"
    );
}

/// A uv workspace whose dependency is declared in a MEMBER (`packages/app`), never the virtual root.
/// uv resolves the whole workspace into one shared `uv.lock` (a single flat environment — unlike
/// cargo/pnpm it cannot hold two versions of one package), so the upgrade must reach the member's
/// declaration. This is the monorepo-conformance analog of the pnpm member-dep regression.
const WORKSPACE_ROOT_PYPROJECT: &str = indoc! {r#"
    [tool.uv.workspace]
    members = ["packages/app"]
"#};

/// The member that actually declares `certifi`, with a loose floor so an older seed is a clear
/// forward move. Declared only here — the workspace root carries no dependencies of its own.
const WORKSPACE_MEMBER_PYPROJECT: &str = indoc! {r#"
    [project]
    name = "cooldown-uv-workspace-member"
    version = "0.1.0"
    requires-python = ">=3.10"
    dependencies = [
        "certifi>=2024.1.1",
    ]
"#};

/// An early seed cutoff so the member's `certifi` resolves to an old version, strictly below the
/// newest matured under `FREEZE` — a clear forward move the upgrade must land.
const WORKSPACE_SEED: &str = "2024-06-01T00:00:00Z";

fn workspace_member_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write("pyproject.toml", WORKSPACE_ROOT_PYPROJECT);
    fixture.write("packages/app/pyproject.toml", WORKSPACE_MEMBER_PYPROJECT);
    fixture.write(".python-version", PYTHON_VERSION);
    seed_lock(&fixture, WORKSPACE_SEED);
    fixture
}

#[test]
fn upgrade_moves_a_member_declared_dependency() {
    skip_if_missing!("uv");
    let fixture = workspace_member_fixture();

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(
        upgrade.ok(),
        "upgrade should succeed: {}",
        fixture
            .cooldown(&["upgrade", "--freeze", FREEZE])
            .stderr_str()
    );

    // certifi is declared only in `packages/app`, never the workspace root. The whole-workspace
    // re-resolve MUST reach the member and move it forward.
    assert!(
        upgrade.applied_names().contains("certifi"),
        "member-declared certifi must be upgraded: applied={:?}, held={:?}",
        upgrade.applied_names(),
        upgrade.held_conflict_names()
    );
    let ChangeVersions { from, to } = upgrade
        .change_for("certifi")
        .expect("certifi should be in the report");
    assert_ne!(from, to, "certifi must move to a newer matured version");
    check_lock(&fixture);
    // Without --major, certifi stays on the 2024 line.
    assert_eq!(
        toml_lock_pins(&fixture.read_bytes("uv.lock"))["certifi"],
        "2024.12.14"
    );
    // The lock lists the member among its workspace members, so the row names it by its path.
    assert_eq!(
        member_paths(&upgrade, "certifi"),
        ["packages/app"],
        "{upgrade:?}"
    );

    // The landed version is within the cooldown window (no overshoot): `check` is clean.
    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE]);
    assert_eq!(
        check.summary_violations(),
        0,
        "the member upgrade must leave the graph cooldown-clean"
    );

    // Converged: a second upgrade is a byte-stable no-op.
    let lock_after_first = fixture.read_bytes("uv.lock");
    let second = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert_eq!(
        second.summary_applied(),
        0,
        "second upgrade must be a fixed point"
    );
    assert_eq!(
        lock_after_first,
        fixture.read_bytes("uv.lock"),
        "lock must be byte-identical across the two converged runs"
    );
}

#[test]
fn outdated_does_not_falsely_block_a_member_declared_dependency() {
    skip_if_missing!("uv");
    let fixture = workspace_member_fixture();

    let outdated = fixture.cooldown_json(&["outdated", "--freeze", FREEZE]);
    let adoptable = outdated.outdated_with_status("adoptable");
    let blocked = outdated.outdated_with_status("blocked");

    assert!(
        adoptable.contains("certifi"),
        "member-declared certifi must be adoptable: adoptable={adoptable:?}, blocked={blocked:?}"
    );
    assert!(
        !blocked.contains("certifi"),
        "member-declared certifi must NOT be falsely blocked: blocked={blocked:?}"
    );
}

const VERSION_BOUND_FREEZE: &str = "2024-06-01T00:00:00Z";

const VERSION_BOUND_PYPROJECT: &str = indoc! {r#"
    [project]
    name = "cooldown-uv-version-bound"
    version = "0.1.0"
    requires-python = ">=3.10"
    dependencies = [
        "tomli>=1,<2",
    ]
"#};

#[test]
fn explicit_upper_bound_holds_until_rewrite() {
    skip_if_missing!("uv");
    let fixture = Fixture::new();
    fixture.write("pyproject.toml", VERSION_BOUND_PYPROJECT);
    fixture.write(".python-version", PYTHON_VERSION);
    seed_lock(&fixture, VERSION_BOUND_FREEZE);
    let manifest_before = fixture.read_bytes("pyproject.toml");
    let lock_before = fixture.read_bytes("uv.lock");
    assert!(
        toml_lock_pins(&lock_before)
            .get("tomli")
            .is_some_and(|version| version.starts_with("1.")),
        "the explicit bound must seed tomli 1.x"
    );

    let held = fixture.cooldown_json(&["upgrade", "--major", "--freeze", VERSION_BOUND_FREEZE]);
    assert_eq!(
        held.skipped_reasons_for("tomli"),
        ["declared_bound_held".to_owned()].into_iter().collect()
    );
    assert_eq!(manifest_before, fixture.read_bytes("pyproject.toml"));
    assert_eq!(lock_before, fixture.read_bytes("uv.lock"));

    let rewritten = fixture.cooldown_json(&[
        "upgrade",
        "--major",
        "--rewrite",
        "--freeze",
        VERSION_BOUND_FREEZE,
    ]);
    assert!(rewritten.applied_names().contains("tomli"));
    assert!(
        toml_lock_pins(&fixture.read_bytes("uv.lock"))
            .get("tomli")
            .is_some_and(|version| version.starts_with("2.")),
        "--rewrite must cross the explicit bound"
    );
    assert!(
        !String::from_utf8_lossy(&fixture.read_bytes("pyproject.toml")).contains("tomli>=1,<2"),
        "the crossed bound must be rewritten"
    );
}

/// The freeze the package-exemption fixture resolves under: `certifi` 2026.6.17 (uploaded
/// 2026-06-17) is younger than it, so only a per-package exemption admits the pin below.
const EXEMPTION_FREEZE: &str = "2026-06-07T00:00:00Z";

/// A repo policy that freezes every uv package at [`EXEMPTION_FREEZE`] but exempts `certifi`.
const EXEMPTION_POLICY: &str = indoc! {r#"
    freeze = "2026-06-07T00:00:00Z"

    [tool.uv.package."certifi"]
    min-age = "0d"
"#};

/// The policy with the exemption removed again.
const FROZEN_POLICY: &str = indoc! {r#"
    freeze = "2026-06-07T00:00:00Z"
"#};

const EXEMPTION_PYPROJECT: &str = indoc! {r#"
    [project]
    name = "cooldown-uv-package-exemption"
    version = "0.1.0"
    requires-python = ">=3.10"
    dependencies = [
        "certifi==2026.6.17",
    ]
"#};

/// A package-level exemption reaches uv's own per-package cutoff through `sync`: written into the
/// repo `uv.toml`, it lets a plain `uv lock` resolve the exempted pin, and cooldown's own
/// `uv lock --check` accepts exactly that lock.
/// Removing the exemption removes the synced entry again and the gate refuses the pin.
#[test]
fn package_exemption_reaches_uv_through_sync_and_cooldown_commands() {
    skip_if_missing!("uv");
    let fixture = Fixture::new();
    fixture.write("cooldown.toml", EXEMPTION_POLICY);
    fixture.write(".python-version", PYTHON_VERSION);
    // Seed a lock under the freeze from a loose requirement, so the project is detected, then pin
    // the release only the exemption admits.
    fixture.write(
        "pyproject.toml",
        &EXEMPTION_PYPROJECT.replace("certifi==2026.6.17", "certifi>=2024.1.1"),
    );
    seed_lock(&fixture, EXEMPTION_FREEZE);
    fixture.write("pyproject.toml", EXEMPTION_PYPROJECT);

    // Sync writes the exemption next to the default cutoff, as uv's `false`.
    let synced = fixture.cooldown(&["sync", "--tool", "uv"]).expect_success();
    let uv_toml = String::from_utf8_lossy(&fixture.read_bytes("uv.toml")).into_owned();
    assert!(
        uv_toml.contains(r#"exclude-newer = "2026-06-07T00:00:00Z""#)
            && uv_toml.contains("exclude-newer-package = { certifi = false }"),
        "unexpected uv.toml after sync: {uv_toml}, {}",
        synced.stderr_str()
    );

    // A plain `uv lock` under the synced config adopts the exempted pin.
    fixture.run_tool("uv", &["lock"], &[]).expect_success();
    let plain_lock = fixture.read_bytes("uv.lock");
    assert_eq!(
        toml_lock_pins(&plain_lock)
            .get("certifi")
            .map(String::as_str),
        Some("2026.6.17")
    );

    // cooldown's own `uv lock --check` agrees with that lock, and the gate exempts the pin.
    let check = fixture.cooldown_json(&["check", "--tool", "uv"]);
    assert!(check.ok(), "check must accept the synced lock");
    assert_eq!(check.summary_errors(), 0);
    assert_eq!(check.summary_violations(), 0);

    // The gate exempts the pin, so `fix` has nothing to mature and leaves that lock alone.
    let fixed = fixture.cooldown_json(&["fix", "--tool", "uv"]);
    assert_eq!(fixed.summary_errors(), 0, "fix must not fail");
    assert_eq!(fixed.summary_applied(), 0);
    assert_eq!(plain_lock, fixture.read_bytes("uv.lock"));

    // Without the exemption, sync drops the entry it owns and the pin is too fresh again.
    fixture.write("cooldown.toml", FROZEN_POLICY);
    // Check before sync changes uv's own settings and invalidates the lock.
    check_lock(&fixture);
    let refused = fixture.cooldown_json(&["check", "--tool", "uv"]);
    assert_eq!(refused.summary_violations(), 1, "{refused:?}");
    assert!(refused.error_kinds().is_empty(), "{refused:?}");

    fixture.cooldown(&["sync", "--tool", "uv"]).expect_success();
    let uv_toml = String::from_utf8_lossy(&fixture.read_bytes("uv.toml")).into_owned();
    assert!(
        !uv_toml.contains("exclude-newer-package"),
        "sync must remove the entry it wrote: {uv_toml}"
    );
}

/// A manifest that admits the exempted `certifi` 2026.6.17 but nothing newer, and whose own
/// `[tool.uv]` table makes uv ignore the repo `uv.toml` above it.
const SHADOWING_PYPROJECT: &str = indoc! {r#"
    [project]
    name = "cooldown-uv-shadowing-exemption"
    version = "0.1.0"
    requires-python = ">=3.10"
    dependencies = [
        "certifi>=2024.1.1,<2026.7",
    ]

    [tool.uv]
    constraint-dependencies = []
"#};

/// A project below the repo root with its own `[tool.uv]` table ignores the synced repo `uv.toml`,
/// so the exemption applies only while choosing versions.
/// The resulting lock has to pass uv's own check without that exemption.
#[test]
fn package_exemption_reaches_uv_in_a_project_that_shadows_the_repo_config() {
    skip_if_missing!("uv");
    let fixture = Fixture::new();
    fixture.write("cooldown.toml", EXEMPTION_POLICY);
    fixture.write("app/.python-version", PYTHON_VERSION);
    fixture.write("app/pyproject.toml", SHADOWING_PYPROJECT);
    // Seed under the freeze alone, so the lock starts on the last release before it.
    fixture
        .run_tool(
            "uv",
            &["lock", "--directory", "app"],
            &[("UV_EXCLUDE_NEWER", EXEMPTION_FREEZE)],
        )
        .expect_success();
    assert_eq!(
        toml_lock_pins(&fixture.read_bytes("app/uv.lock"))
            .get("certifi")
            .map(String::as_str),
        Some("2026.5.20")
    );
    // The repo `uv.toml` carries the exemption, but uv never reads it for this project.
    fixture.cooldown(&["sync", "--tool", "uv"]).expect_success();
    assert!(
        String::from_utf8_lossy(&fixture.read_bytes("uv.toml"))
            .contains("exclude-newer-package = { certifi = false }")
    );

    // The exemption makes 2026.6.17 adoptable under cooldown's freeze.
    let upgraded = fixture.cooldown_json(&["upgrade", "--tool", "uv"]);
    assert_eq!(upgraded.summary_errors(), 0, "upgrade must not fail");
    assert!(upgraded.applied_names().contains("certifi"));
    assert_eq!(
        toml_lock_pins(&fixture.read_bytes("app/uv.lock"))
            .get("certifi")
            .map(String::as_str),
        Some("2026.6.17")
    );

    fixture
        .run_tool("uv", &["lock", "--directory", "app", "--check"], &[])
        .expect_success();
    let check = fixture.cooldown_json(&["check", "--tool", "uv"]);
    assert!(check.ok(), "check must accept the lock upgrade produced");
    assert_eq!(check.summary_violations(), 0);
}

const CLIENT: &str = indoc! {r#"
    [project]
    name = "azure-quill"
    version = "1.0"
    requires-python = ">=3.10"
    dependencies = ["idna>=3.6"]
"#};

#[test]
fn a_package_pattern_admits_a_release_after_the_default_freeze() {
    skip_if_missing!("uv");
    let fixture = Fixture::new();
    fixture.write("pyproject.toml", CLIENT);
    fixture.write(
        "cooldown.toml",
        indoc! {r#"
            freeze = "2024-01-01"
            [package."idn*"]
            freeze = "2024-05-01"
        "#},
    );
    seed_lock(&fixture, "2024-01-01T00:00:00Z");

    let report = fixture.cooldown_json(&["upgrade", "--package", "idna"]);
    assert!(report.applied_names().contains("idna"), "{report:?}");
    assert_eq!(
        toml_lock_pins(&fixture.read_bytes("uv.lock"))["idna"],
        "3.7"
    );
    check_lock(&fixture);
}

#[cfg(unix)]
#[test]
fn zero_age_and_latest_reach_uv_as_exemptions() {
    use std::os::unix::fs::PermissionsExt as _;
    skip_if_missing!("uv");
    for rule in [r#"min-age = "0d""#, "latest = true"] {
        let fixture = Fixture::new();
        fixture.write("pyproject.toml", CLIENT);
        fixture.write(
            "cooldown.toml",
            &formatdoc! {r#"
                freeze = "2024-01-01"
                [package."idn*"]
                {rule}
            "#},
        );
        fixture
            .run_tool("uv", &["lock", "-P", "idna==3.6"], &[])
            .expect_success();
        fixture.write(
            "record-uv",
            indoc! {r#"
                #!/bin/sh
                echo "$*" >> commands
                exec uv "$@"
            "#},
        );
        let script = fixture.root().join("record-uv");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let report =
            fixture.cooldown_json_env(&["upgrade"], &[("COOLDOWN_UV", script.to_str().unwrap())]);
        assert!(report.applied_names().contains("idna"), "{report:?}");
        let commands = String::from_utf8(fixture.read_bytes("commands")).unwrap();
        assert!(
            commands.contains("--exclude-newer-package idna=false"),
            "{commands}"
        );
        check_lock(&fixture);
    }
}

#[test]
fn a_plain_member_manifest_keeps_the_nested_project_independent_in_previews() {
    skip_if_missing!("uv");
    let fixture = Fixture::new();
    fixture.write(
        "pyproject.toml",
        indoc! {r#"
            [tool.uv.workspace]
            members = ["studio", "studio/*"]
        "#},
    );
    // The outer glob also matches the nested project. uv stops looking for a
    // workspace at this manifest, even though it has no uv settings.
    fixture.write(
        "studio/pyproject.toml",
        indoc! {r#"
            [project]
            name = "ochre-palette"
            version = "1.0"
            requires-python = ">=3.10"
        "#},
    );
    fixture.write("studio/ink/pyproject.toml", CLIENT);
    let dir = "studio/ink";
    fixture
        .run_tool("uv", &["lock", "--directory", dir, "-P", "idna==3.6"], &[])
        .expect_success();
    let before = fixture.read_bytes("studio/ink/uv.lock");
    let freeze = "2024-05-01";
    let outdated = fixture.cooldown_json_in(Some(dir), &["outdated", "--freeze", freeze]);
    assert!(
        outdated.outdated_with_status("adoptable").contains("idna"),
        "{outdated:?}"
    );
    let preview =
        fixture.cooldown_json_in(Some(dir), &["upgrade", "--freeze", freeze, "--dry-run"]);
    assert_eq!(fixture.read_bytes("studio/ink/uv.lock"), before);
    let upgrade = fixture.cooldown_json_in(Some(dir), &["upgrade", "--freeze", freeze]);
    for report in [&preview, &upgrade] {
        assert_eq!(
            report.applied_change_for("idna").unwrap().to,
            "3.7",
            "{report:?}"
        );
    }
    assert_eq!(outdated.first_item().unwrap()["adoptableTarget"], "3.7");
    assert_eq!(
        toml_lock_pins(&fixture.read_bytes("studio/ink/uv.lock"))["idna"],
        "3.7"
    );
    fixture
        .run_tool("uv", &["lock", "--directory", dir, "--check"], &[])
        .expect_success();
}

const GIT_CLIENT: &str = indoc! {r#"
    [project]
    name = "client"
    version = "0.1.0"
    requires-python = ">=3.12"
    dependencies = ["idna", "sampleproject"]

    [tool.uv.sources]
    sampleproject = { git = "https://github.com/pypa/sampleproject" }
"#};

#[test]
fn a_cold_uv_cache_is_an_offline_error_even_when_cooldown_knows_the_releases() {
    skip_if_missing!("uv");
    // Warm cooldown's registry cache. Each offline invocation gets an empty uv cache.
    for (command, pin, freeze) in [
        ("upgrade", "idna==3.6", "2024-05-01"),
        ("fix", "idna==3.7", "2024-01-01"),
        ("check", "idna==3.6", "2024-05-01"),
    ] {
        let fixture = Fixture::new();
        fixture.write("pyproject.toml", CLIENT);
        if command == "check" {
            // uv words a missing Git checkout differently from a missing registry answer.
            fixture.write("pyproject.toml", GIT_CLIENT);
        }
        fixture
            .run_tool("uv", &["lock", "-P", pin], &[])
            .expect_success();
        fixture
            .cooldown(&["outdated", "--freeze", freeze])
            .expect_success();
        if command == "check" {
            // A changed cutoff makes even the currency check resolve.
            fixture.write("uv.toml", r#"exclude-newer = "2024-05-01""#);
        }
        let before = fixture.read_bytes("uv.lock");
        let run = fixture.cooldown_in_env(
            None,
            &[command, "--freeze", freeze, "--offline", "--json"],
            &[("UV_NO_CACHE", "1")],
        );
        assert_eq!(
            run.status.code(),
            Some(4),
            "{command}: {}",
            run.stdout_str()
        );
        let report: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
        let error = if command == "check" {
            &report["errors"][0]
        } else {
            &report["items"][0]["error"]
        };
        assert_eq!(error["kind"], "transient", "{report}");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("offline cache miss: uv"),
            "{report}"
        );
        assert_eq!(fixture.read_bytes("uv.lock"), before);
    }
}

#[test]
fn a_shadowed_repo_rule_stays_out_of_the_nested_lock() {
    skip_if_missing!("uv");
    let fixture = Fixture::new();
    fixture.write(
        "cooldown.toml",
        indoc! {r#"
            freeze = "2024-05-01"
            [package."violet-ink"]
            min-age = "2d"
        "#},
    );
    fixture.write(
        "desk/pyproject.toml",
        &formatdoc! {r#"
            {CLIENT}
            [tool.uv]
            exclude-newer = "14 days"
        "#},
    );
    fixture
        .run_tool(
            "uv",
            &["lock", "--directory", "desk", "-P", "idna==3.6"],
            &[],
        )
        .expect_success();
    let check = || {
        fixture
            .run_tool("uv", &["lock", "--directory", "desk", "--check"], &[])
            .expect_success()
    };
    check();
    let report = fixture.cooldown_json(&["upgrade", "--sync"]);
    assert!(report.applied_names().contains("idna"), "{report:?}");
    assert!(String::from_utf8_lossy(&fixture.read_bytes("uv.toml")).contains("violet-ink"));
    assert_eq!(
        toml_lock_pins(&fixture.read_bytes("desk/uv.lock"))["idna"],
        "3.7"
    );
    check();
}

#[test]
fn a_stricter_uv_environment_refuses_the_upgrade_and_restores_the_project() {
    skip_if_missing!("uv");
    let fixture = Fixture::new();
    fixture.write("ink/pyproject.toml", CLIENT);
    let env = [("UV_EXCLUDE_NEWER", "2024-01-01T00:00:00Z")];
    fixture
        .run_tool("uv", &["lock", "--directory", "ink"], &env)
        .expect_success();
    let before = fixture.read_bytes("ink/uv.lock");

    // Only the environment that selected this cutoff considers the lock current.
    let stale = fixture.cooldown_json(&["check"]);
    assert!(stale.error_kinds().contains("stale_lock"), "{stale:?}");
    let report =
        fixture.cooldown_json_env(&["upgrade", "--freeze", "2024-05-01", "--rewrite"], &env);
    assert!(report.ok(), "{report:?}");
    assert!(
        report
            .skip_detail_for("idna")
            .is_some_and(|detail| detail.contains("3.7")),
        "{report:?}"
    );
    assert_eq!(fixture.read_bytes("ink/uv.lock"), before);
    assert_eq!(fixture.read_bytes("ink/pyproject.toml"), CLIENT.as_bytes());
    fixture
        .run_tool("uv", &["lock", "--directory", "ink", "--check"], &env)
        .expect_success();

    // A preview must see the same restriction when it comes from a parent file.
    fixture.write("uv.toml", r#"exclude-newer = "2024-01-01T00:00:00Z""#);
    let preview = fixture.cooldown_json(&["upgrade", "--freeze", "2024-05-01", "--dry-run"]);
    assert!(
        preview.held_conflict_names().contains("idna"),
        "{preview:?}"
    );
}

#[test]
fn a_new_transitive_stays_within_the_freeze() {
    skip_if_missing!("uv");
    let fixture = Fixture::new();
    fixture.write(
        "pyproject.toml",
        &CLIENT.replace("idna>=3.6", "httpx>=0.13"),
    );
    seed_lock(&fixture, "2020-12-01T00:00:00Z");
    let before = fixture.read_bytes("uv.lock");
    assert!(!toml_lock_pins(&before).contains_key("anyio"));
    let upgrade = ["upgrade", "--major", "--package", "httpx"];

    // The new httpx needs anyio, which did not exist at its own cutoff.
    // The graph gate must see it even though only httpx was requested.
    fixture.write(
        "cooldown.toml",
        indoc! {r#"
            freeze = "2024-05-01"
            [package."anyi*"]
            freeze = "2015-01-01"
        "#},
    );
    let held = fixture.cooldown_json(&upgrade);
    assert!(
        held.skipped_reasons_for("httpx")
            .contains("transitive_in_cooldown"),
        "{held:?}"
    );
    assert!(
        held.skip_detail_for("httpx")
            .is_some_and(|detail| detail.contains("anyio"))
    );
    assert_eq!(fixture.read_bytes("uv.lock"), before);

    // The exact rule must reach uv before anyio has ever appeared in the lock.
    // The default alone would choose 4.3.0 and the gate would reject the upgrade.
    fixture.write(
        "cooldown.toml",
        indoc! {r#"
        freeze = "2024-05-01"
        [package.anyio]
        freeze = "2024-01-15"
    "#},
    );
    let report = fixture.cooldown_json(&upgrade);
    let pins = toml_lock_pins(&fixture.read_bytes("uv.lock"));
    assert_eq!(pins["httpx"], "0.27.0", "{report:?}");
    assert_eq!(pins["anyio"], "4.2.0");
    check_lock(&fixture);
}

/// A lock current for uv can be judged under different cooldown windows.
#[test]
fn check_judges_a_lock_that_was_resolved_without_a_window() {
    skip_if_missing!("uv");
    let manifest = |dependencies: &str| {
        formatdoc! {r#"
            [project]
            name = "cooldown-uv-plain-lock"
            version = "0.1.0"
            requires-python = ">=3.12"
            dependencies = [{dependencies}]
        "#}
    };
    let fixture = Fixture::new();
    fixture.write(
        "pyproject.toml",
        &manifest(r#""iniconfig==2.0.0", "six==1.16.0""#),
    );
    fixture.write(".python-version", PYTHON_VERSION);
    fixture.run_tool("uv", &["lock"], &[]).expect_success();

    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE]);
    assert!(check.ok(), "{check:#?}");
    assert_eq!(check.summary_checked(), 2, "{check:#?}");

    // iniconfig 2.0.0 is from January 2023, and six 1.16.0 from May 2021
    let young = fixture.cooldown_json(&["check", "--freeze", "2022-01-01T00:00:00Z"]);
    assert_eq!(young.summary_violations(), 1, "{young:#?}");
    assert!(young.error_kinds().is_empty(), "{young:#?}");

    fixture.write(
        "pyproject.toml",
        &manifest(r#""iniconfig==2.0.0", "six==1.16.0", "idna==3.7""#),
    );
    let stale = fixture.cooldown_json(&["check", "--freeze", FREEZE]);
    assert!(stale.error_kinds().contains("stale_lock"), "{stale:#?}");
}

/// A requirement that keeps a package below its target is rewritten where it is declared, which in
/// a workspace is mostly a member's manifest.
#[test]
fn upgrade_rewrites_a_requirement_in_the_member_that_declares_it() {
    skip_if_missing!("uv");
    let fixture = Fixture::new();
    fixture.write("pyproject.toml", WORKSPACE_ROOT_PYPROJECT);
    fixture.write(
        "packages/app/pyproject.toml",
        indoc! {r#"
            [project]
            name = "cooldown-uv-workspace-member"
            version = "0.1.0"
            requires-python = ">=3.12"
            dependencies = ["idna~=3.4.0", "packaging>=23,<24"]
        "#},
    );
    fixture.write(".python-version", PYTHON_VERSION);
    seed_lock(&fixture, WORKSPACE_SEED);
    let seeded = toml_lock_pins(&fixture.read_bytes("uv.lock"));

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE, "--major", "--rewrite"]);
    let landed = toml_lock_pins(&fixture.read_bytes("uv.lock"));
    for name in ["idna", "packaging"] {
        assert!(upgrade.applied_names().contains(name), "{upgrade:#?}");
        assert_ne!(landed[name], seeded[name]);
    }
    let member = String::from_utf8(fixture.read_bytes("packages/app/pyproject.toml")).unwrap();
    assert!(
        !member.contains("~=3.4.0") && !member.contains("<24"),
        "{member}"
    );
    assert_eq!(
        String::from_utf8(fixture.read_bytes("pyproject.toml")).unwrap(),
        WORKSPACE_ROOT_PYPROJECT
    );
    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE]);
    assert!(check.ok(), "{check:#?}");
}

/// A sibling can change both the index and the major of a declared dependency.
#[cfg(unix)]
#[test]
fn a_change_of_index_does_not_bypass_the_major_gate() {
    use std::os::unix::fs::PermissionsExt as _;
    skip_if_missing!("uv");
    let fixture = Fixture::new();
    fixture.write(
        "pyproject.toml",
        &CLIENT.replace(r#""idna>=3.6""#, r#""idna>=3.6", "packaging>=23""#),
    );
    fixture.write(".python-version", PYTHON_VERSION);
    let resolve = |idna, packaging| {
        fixture
            .run_tool("uv", &["lock", "-P", idna, "-P", packaging], &[])
            .expect_success();
        String::from_utf8(fixture.read_bytes("uv.lock")).unwrap()
    };
    let before = resolve("idna==3.6", "packaging==23.0");
    let after = resolve("idna==3.7", "packaging==24.0");
    // The resolver moves packaging to a different index when idna moves.
    fixture.write("uv.lock", &before);
    let (prefix, tail) = after.rsplit_once(r#"name = "packaging""#).unwrap();
    let tail = tail.replacen(
        "https://pypi.org/simple",
        "https://wheels.example/simple",
        1,
    );
    fixture.write(
        "selected.lock",
        &format!(r#"{prefix}name = "packaging"{tail}"#),
    );
    fixture.write(
        "resolve",
        indoc! {r#"
            #!/bin/sh
            [ "$2" = --check ] || cp selected.lock uv.lock
        "#},
    );
    let script = fixture.root().join("resolve");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let env = [("COOLDOWN_UV", script.to_str().unwrap())];
    let args = ["upgrade", "--package", "idna", "--freeze", "2024-05-01"];
    let held = fixture.cooldown_json_env(&args, &env);
    assert!(
        held.skipped_reasons_for("idna").contains("needs_major"),
        "{held:#?}"
    );
    assert_eq!(fixture.read_bytes("uv.lock"), before.as_bytes());
    let permitted = fixture.cooldown_json_env(&[&args[..], &["--major"]].concat(), &env);
    assert!(permitted.applied_names().contains("idna"), "{permitted:#?}");
}

fn torch_project() -> Fixture {
    let fixture = Fixture::new();
    fixture.write(
        "pyproject.toml",
        indoc! {r#"
        [project]
        name = "moon-ferry"
        version = "0.1.0"
        requires-python = "==3.12.*"
        dependencies = ["torch>=2.6", "idna>=3.5"]

        [tool.uv]
        environments = [
            "sys_platform == 'linux' and platform_machine == 'x86_64'",
            "sys_platform == 'win32' and platform_machine == 'AMD64'",
        ]

        [tool.uv.sources]
        torch = [{ index = "wheels", marker = "sys_platform == 'linux'" }]

        [[tool.uv.index]]
        name = "wheels"
        url = "https://download.pytorch.org/whl/cpu"
        explicit = true
    "#},
    );
    fixture.write(".python-version", PYTHON_VERSION);
    fixture
        .run_tool(
            "uv",
            &[
                "lock",
                "-P",
                "torch==2.6.0+cpu; sys_platform == 'linux'",
                "-P",
                "torch==2.6.0; sys_platform == 'win32'",
                "-P",
                "idna==3.5",
            ],
            &[],
        )
        .expect_success();
    fixture
}

/// Only the CPU index offers these local versions. A PyPI package shares the trial.
#[test]
fn upgrade_uses_each_locked_index_and_keeps_the_local_version() {
    skip_if_missing!("uv");
    let fixture = torch_project();
    // PyPI had 2.8.0 in August. The CPU index published its build in October.
    let freeze = "2025-09-01T00:00:00Z";
    let outdated = fixture.cooldown_json(&["outdated", "--freeze", freeze, "--major"]);
    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", freeze, "--major", "--rewrite"]);
    check_lock(&fixture);
    let lock = String::from_utf8(fixture.read_bytes("uv.lock")).unwrap();
    let lock = cooldown_uv::lock::UvLock::parse(&lock).unwrap();
    let manifest = String::from_utf8(fixture.read_bytes("pyproject.toml")).unwrap();
    assert!(manifest.contains(r#""torch>=2.7.1""#), "{manifest}");
    for (from, target) in [("2.6.0", "2.8.0"), ("2.6.0+cpu", "2.7.1+cpu")] {
        assert!(
            applied_rows(&upgrade, "torch").any(|row| row["from"] == from && row["to"] == target),
            "{upgrade:#?}"
        );
        assert!(
            lock.packages
                .iter()
                .any(|p| p.name == "torch" && p.version.as_deref() == Some(target))
        );
        assert!(
            outdated.items().iter().any(|r| r["name"] == "torch"
                && r["registry"] == "pypi"
                && r["current"] == from
                && r["adoptableTarget"] == target),
            "{outdated:#?}"
        );
    }
    assert!(upgrade.applied_names().contains("idna"), "{upgrade:#?}");
}

const LANTERN: [&str; 3] = ["1.0.0", "1.0.0+quay", "1.1.0"];

/// An index that offers each [`LANTERN`] without an upload date.
fn serve_undated_lantern() -> std::io::Result<String> {
    use std::io::{BufRead as _, Write as _};

    let wheel = |version| format!("lantern-{version}-py3-none-any.whl");
    let mut routes = std::collections::BTreeMap::new();
    for version in LANTERN {
        routes.insert(
            format!("/files/{}.metadata", wheel(version)),
            format!("Metadata-Version: 2.1\nName: lantern\nVersion: {version}\n"),
        );
    }
    let files = LANTERN.map(|version| {
        serde_json::json!({
            "filename": wheel(version),
            "url": format!("/files/{}", wheel(version)),
            "hashes": {"sha256": "0".repeat(64)},
            "core-metadata": true,
        })
    });
    let page = serde_json::json!({
        "meta": {"api-version": "1.0"},
        "name": "lantern",
        "files": files,
    });
    routes.insert("/simple/lantern/".into(), page.to_string());

    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let base = format!("http://{}", listener.local_addr()?);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let request = std::io::BufReader::new(&stream)
                .lines()
                .map_while(Result::ok);
            let head: Vec<_> = request.take_while(|line| !line.is_empty()).collect();
            let path = head.first().and_then(|line| line.split(' ').nth(1));
            let (status, body) = match path.and_then(|path| routes.get(path)) {
                Some(body) => ("200 OK", body.as_str()),
                None => ("404 Not Found", ""),
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\ncontent-type: application/vnd.pypi.simple.v1+json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    Ok(base)
}

/// uv finds no release without an upload date under a cutoff. The package keeps exactly its locked
/// build, and the others move.
#[test]
fn an_index_without_upload_dates_blocks_no_other_upgrade() -> std::io::Result<()> {
    skip_if_missing!("uv", Ok(()));
    let base = serve_undated_lantern()?;
    let fixture = Fixture::new();
    fixture.write(
        "pyproject.toml",
        &formatdoc! {r#"
            [project]
            name = "harbor"
            version = "0.1.0"
            requires-python = ">=3.11"
            dependencies = ["lantern>=1.0", "packaging>=23"]

            [[tool.uv.index]]
            name = "quay"
            url = "{base}/simple"
            explicit = true

            [tool.uv.sources]
            lantern = {{ index = "quay" }}
        "#},
    );
    // A cutoff in the user's own uv settings would make uv itself refuse the project.
    let config = tempfile::tempdir()?;
    let env = [("XDG_CONFIG_HOME", config.path().to_str().unwrap())];
    fixture
        .run_tool(
            "uv",
            &["lock", "-P", "lantern===1.0.0", "-P", "packaging==23.0"],
            &env,
        )
        .expect_success();

    let report = fixture.cooldown_json_env(
        &["upgrade", "--major", "--freeze", "2025-09-01T00:00:00Z"],
        &env,
    );

    assert_eq!(report.applied_names(), ["packaging".to_string()].into());
    fixture
        .run_tool("uv", &["lock", "--check"], &env)
        .expect_success();
    let pins = support::toml_lock_pins(&fixture.read_bytes("uv.lock"));
    assert_eq!(pins["lantern"], "1.0.0");
    Ok(())
}

/// The project declares `idna` for old Python versions, and `requests` needs another copy on newer
/// ones, which is no direct dependency.
#[test]
fn a_copy_that_only_another_package_needs_is_transitive() {
    skip_if_missing!("uv");
    let fixture = Fixture::new();
    fixture.write(
        "pyproject.toml",
        indoc! {r#"
            [project]
            name = "harbor"
            version = "0.1.0"
            requires-python = ">=3.10"
            dependencies = [
                "idna==3.6 ; python_version < '3.12'",
                "requests==2.32.3 ; python_version >= '3.12'",
            ]

            [tool.uv]
            constraint-dependencies = ["idna==3.7 ; python_version >= '3.12'"]
        "#},
    );
    fixture.run_tool("uv", &["lock"], &[]).expect_success();

    // idna 3.6 is of November 2023, and 3.7 of April 2024.
    let check = |arguments: &[&str]| {
        let idna = ["--package", "idna", "--freeze", "2024-01-01T00:00:00Z"];
        fixture.cooldown_json(&[&["check"][..], &idna, arguments].concat())
    };
    let hide = check(&["--transitive", "hide"]);
    assert!(hide.ok(), "{hide:#?}");
    assert_eq!(hide.summary_checked(), 1, "{hide:#?}");
    let allow = check(&["--transitive", "allow"]);
    assert!(allow.ok(), "{allow:#?}");
    let row = allow.first_item().expect("a row for the other copy");
    assert_eq!(row["current"], "3.7", "{allow:#?}");
    assert_eq!(row["status"], "allowed", "{allow:#?}");
    assert_eq!(row["direct"], false, "{allow:#?}");
    let enforce = check(&[]);
    assert_eq!(enforce.summary_violations(), 1, "{enforce:#?}");
    assert_eq!(enforce.summary_direct_violations(), 0, "{enforce:#?}");

    // `baseline` acknowledges what `check` reports, also if the project itself is excluded.
    fixture.write(
        "cooldown.toml",
        "[global]\nexclude-packages = [\"harbor\"]\n",
    );
    let excluded = check(&[]);
    assert_eq!(excluded.summary_violations(), 1, "{excluded:#?}");
    let baseline = ["baseline", "--freeze", "2024-01-01T00:00:00Z"];
    let recorded = fixture.cooldown_json(&baseline);
    assert!(recorded.ok(), "{recorded:#?}");
    let acknowledged = check(&[]);
    assert!(acknowledged.ok(), "{acknowledged:#?}");
}
