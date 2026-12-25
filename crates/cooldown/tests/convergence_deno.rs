//! End-to-end convergence tests that drive the REAL `deno` resolver against fixtures generated on
//! the fly in temp dirs. These guard the Deno adapter's whole-graph re-resolve: the adapter now
//! pins every planned candidate to its EXACT per-package target in `deno.json`, settles the entire
//! graph — direct and transitive — in one `deno install --lockfile-only --minimum-dependency-age
//! <cutoff>` pass, then builds the report from the full before/after `deno.lock` diff. So a candidate
//! can never silently move another package and a converged graph re-applies to a byte-stable lock.
//!
//! # Determinism
//!
//! Unlike cargo/go/pnpm, deno has a NATIVE absolute publish-date cutoff: `--minimum-dependency-age`
//! accepts an RFC3339 instant verbatim and excludes everything published after it — the uv model. So
//! cooldown hands deno the freeze instant directly and deno windows the whole graph itself, replaying
//! the npm registry's immutable history as of that instant. Every test pins the resolution clock with
//! `--freeze <FREEZE>` (which the adapter forwards as `--minimum-dependency-age FREEZE`), so the
//! matured-version set reproduces forever. The starting lock is seeded with the real `deno` against
//! the live npm registry; the assertions check INVARIANTS (convergence, no-silent-change,
//! cross-command agreement), never hard-coded versions.
//!
//! # The fixture
//!
//! `npm:debug` (with its single transitive `ms`) is a clean, dependency-light package whose 4.3.x
//! release cadence straddles the chosen cutoffs: at `SEED_EARLY` it resolves old (4.3.2), at `FREEZE`
//! a within-major forward move is matured (4.3.6), and at `FREEZE_LATER` it is genuinely too-fresh
//! (4.4.x) so `fix` matures it back down. Deno resolves like npm — a transitive floats up unless a
//! manifest pins it, so there is no transitive `==` ceiling and therefore no structural "blocked"
//! case (the `graph_ceiling` audit is intentionally absent for the npm family, exactly as for pnpm).
//! The agreement invariant is asserted as the subset/disjoint contract pnpm uses; on this
//! conflict-free fixture both the blocked and held sets are empty, which is still agreement and guards
//! that the generic conflict path never fabricates a spurious hold.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration-test code; a failing assertion or missing fixture SHOULD panic (clippy.toml allows unwrap/expect/panic in tests)"
)]

mod support;

use indoc::indoc;
use support::{ChangeVersions, Fixture, changed_packages, deno_lock_pins, project_files};

/// The absolute resolution cutoff. The npm registry's release history before this instant is
/// immutable, so the matured-version set reproduces forever. `debug` 4.3.6 is the newest matured here.
const FREEZE: &str = "2024-09-01T00:00:00Z";

/// An earlier cutoff used to seed a genuinely old starting lock for the upgrade tests: `debug`
/// resolves to 4.3.2 here, strictly below the 4.3.6 the `FREEZE` window admits, so the upgrade is a
/// clear within-major forward move (the `^4.0.0` range admits it, so no `--major` is needed).
const SEED_EARLY: &str = "2021-06-01T00:00:00Z";

/// A later cutoff used only to seed a too-fresh starting lock for the `fix` test: `debug` resolves to
/// 4.4.x here, which is newer than `FREEZE`, so evaluating it under `--freeze FREEZE` flags it as a
/// cooldown violation to mature down.
const FREEZE_LATER: &str = "2025-09-01T00:00:00Z";

/// The fixture manifest: a single direct `debug` on the 4.x line with a caret range, so cooldown is
/// free to float it within the major (an exact pin would be `held`, which a plan-respecting apply
/// would never touch). `debug` pulls exactly one transitive (`ms`), keeping the resolve fast and the
/// collateral diff small but non-empty.
const DENO_JSON: &str = indoc! {r#"
    {
      "imports": {
        "debug": "npm:debug@^4.0.0"
      }
    }
"#};

/// Seed a `deno.lock` by resolving the fixture under `cutoff`'s native publish-date floor, so the
/// starting state itself reproduces from the npm registry history as of `cutoff` and every seeded
/// entry is already within that window.
fn seed_lock(fixture: &Fixture, cutoff: &str) {
    fixture
        .run_tool(
            "deno",
            &[
                "install",
                "--lockfile-only",
                "--minimum-dependency-age",
                cutoff,
            ],
            &[],
        )
        .expect_success();
}

fn fixture(seed_cutoff: &str) -> Fixture {
    let fixture = Fixture::new();
    fixture.write("deno.json", DENO_JSON);
    seed_lock(&fixture, seed_cutoff);
    fixture
}

fn jsonc_fixture(seed_cutoff: &str) -> Fixture {
    let fixture = Fixture::new();
    fixture.write("deno.jsonc", DENO_JSON);
    seed_lock(&fixture, seed_cutoff);
    fixture
}

/// `check` proves a lock Deno wrote current with Deno's own `install --lockfile-only --frozen`,
/// and writes nothing into the project.
#[test]
fn check_proves_deno_lock_current_without_writing_the_project() {
    skip_if_missing!("deno");
    let fixture = fixture(SEED_EARLY);
    let before = project_files(fixture.root());

    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE]);

    let kinds = check.error_kinds();
    assert!(
        !kinds.contains("lock_unknown") && !kinds.contains("stale_lock"),
        "{check:#?}"
    );
    assert!(check.summary_checked() > 0, "{check:#?}");
    assert!(check.ok(), "{check:#?}");
    assert_eq!(project_files(fixture.root()), before);
}

/// A dependency only a source file imports, which no configuration declares, is part of what Deno
/// checks too: a code import the lock lacks is Deno's own stale verdict.
#[test]
fn check_reports_a_code_import_the_lock_lacks_as_stale() {
    skip_if_missing!("deno");
    let fixture = fixture(SEED_EARLY);
    fixture.write(
        "main.ts",
        indoc! {r#"
            import isNumber from "npm:is-number@7.0.0";
            console.log(isNumber(1));
        "#},
    );

    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE]);

    assert!(check.error_kinds().contains("stale_lock"), "{check:#?}");
}

/// A configuration the lock no longer satisfies is Deno's own stale verdict, which
/// `--allow-stale-lock` waives, and on a `deno.jsonc`-only project its diagnostic points at
/// `deno.jsonc`.
#[test]
fn check_reports_a_lock_a_jsonc_project_outgrew_as_stale() {
    skip_if_missing!("deno");
    let fixture = jsonc_fixture(SEED_EARLY);
    fixture.write("deno.jsonc", &DENO_JSON.replace("^4.0.0", "^3.0.0"));
    let before = project_files(fixture.root());

    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE]);
    let waived = fixture.cooldown_json(&["check", "--freeze", FREEZE, "--allow-stale-lock"]);

    assert!(check.error_kinds().contains("stale_lock"), "{check:#?}");
    assert!(
        check
            .error_paths()
            .iter()
            .any(|path| path.ends_with("deno.jsonc")),
        "jsonc-only project diagnostics must point at deno.jsonc, got {:?}",
        check.error_paths()
    );
    assert!(waived.warning_kinds().contains("stale_lock"), "{waived:#?}");
    assert!(!waived.error_kinds().contains("stale_lock"), "{waived:#?}");
    assert_eq!(project_files(fixture.root()), before);
}

#[test]
fn upgrade_converges_to_a_fixed_point() {
    skip_if_missing!("deno");
    let fixture = fixture(SEED_EARLY);

    // First upgrade: cooldown pins `debug` to its matured target and re-resolves the whole graph under
    // the freeze cutoff in one pass.
    let first = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(
        first.ok(),
        "first upgrade should succeed: {}",
        fixture
            .cooldown(&["upgrade", "--freeze", FREEZE])
            .stderr_str()
    );
    assert_eq!(first.lock_status(), Some("current"), "{first:#?}");
    assert!(
        first.summary_applied() >= 1,
        "first upgrade should apply the matured debug move, got {}",
        first.summary_applied()
    );
    let lock_after_first = fixture.read_bytes("deno.lock");

    // Second upgrade: already at the fixed point, so nothing moves and the lock is byte-identical.
    let second = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert_eq!(
        second.summary_applied(),
        0,
        "second upgrade must be a no-op (fixed point), no ping-pong"
    );
    assert_eq!(
        lock_after_first,
        fixture.read_bytes("deno.lock"),
        "lock must be byte-identical across the two converged runs"
    );
}

#[test]
fn upgrade_reports_every_moved_version_no_silent_change() {
    skip_if_missing!("deno");
    let fixture = fixture(SEED_EARLY);

    let lock_before = fixture.read_bytes("deno.lock");
    let report = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(report.ok(), "upgrade should succeed");
    let lock_after = fixture.read_bytes("deno.lock");

    // The set of packages whose pinned version changed in the lock, computed independently of the
    // report, must equal the report's applied set — including any collateral the joint resolve forced
    // on a transitive the plan never named (e.g. `ms`), never silent.
    let moved_in_lock = changed_packages(&lock_before, &lock_after, deno_lock_pins);
    assert!(
        !moved_in_lock.is_empty(),
        "the upgrade should have moved at least one package"
    );
    let reported = report.applied_names();
    assert_eq!(
        reported, moved_in_lock,
        "report set must equal the lock-diff set (no silent change): reported={reported:?}, lock-diff={moved_in_lock:?}"
    );
}

#[test]
fn outdated_agrees_with_upgrade() {
    skip_if_missing!("deno");
    let fixture = fixture(SEED_EARLY);

    // Converge first so `outdated` and `upgrade` describe the same stable state.
    fixture
        .cooldown(&["upgrade", "--freeze", FREEZE])
        .expect_success();

    let outdated = fixture.cooldown_json(&["outdated", "--freeze", FREEZE, "--transitive"]);
    let blocked = outdated.outdated_with_status("blocked");
    let adoptable = outdated.outdated_with_status("adoptable");

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE, "--dry-run"]);
    let held = upgrade.held_conflict_names();

    // Everything `upgrade` reports held, `outdated` must mark blocked (a superset is allowed). On this
    // conflict-free fixture both are empty — still agreement, and a guard that the generic conflict
    // path never fabricates a spurious hold.
    assert!(
        held.is_subset(&blocked),
        "every held candidate must be blocked by outdated: held={held:?}, blocked={blocked:?}"
    );
    assert!(
        adoptable.is_disjoint(&held),
        "nothing outdated calls adoptable may be held by upgrade: adoptable={adoptable:?}, held={held:?}"
    );
}

#[test]
fn upgrade_dry_run_agrees_with_real_upgrade() {
    skip_if_missing!("deno");

    // Real upgrade converges one fixture; the held set on the converged state is the real held set.
    let real_fixture = fixture(SEED_EARLY);
    real_fixture
        .cooldown(&["upgrade", "--freeze", FREEZE])
        .expect_success();
    let real = real_fixture.cooldown_json(&["upgrade", "--freeze", FREEZE, "--dry-run"]);
    let real_held = real.held_conflict_names();

    // Dry-run on a separate converged fixture: the held set must match and the lock is untouched.
    let dry_fixture = fixture(SEED_EARLY);
    dry_fixture
        .cooldown(&["upgrade", "--freeze", FREEZE])
        .expect_success();
    let lock_before = dry_fixture.read_bytes("deno.lock");
    let dry = dry_fixture.cooldown_json(&["upgrade", "--freeze", FREEZE, "--dry-run"]);
    let dry_held = dry.held_conflict_names();
    let lock_after = dry_fixture.read_bytes("deno.lock");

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
    skip_if_missing!("deno");

    // Seed a genuinely too-fresh lock: resolved at the LATER cutoff, so `debug` is newer than FREEZE
    // and is a cooldown violation under it.
    let fixture = fixture(FREEZE_LATER);

    // `fix` matures the too-fresh dep down to a version at or before the freeze cutoff and re-locks.
    let fixed = fixture.cooldown_json(&["fix", "--freeze", FREEZE]);
    assert!(
        fixed.ok(),
        "fix should succeed: {}",
        fixture.cooldown(&["fix", "--freeze", FREEZE]).stderr_str()
    );
    assert_eq!(fixed.lock_status(), Some("current"), "{fixed:#?}");
    assert_eq!(fixed.summary_errors(), 0, "fix should not error");
    assert!(
        fixed.summary_applied() >= 1,
        "fix should mature the too-fresh debug down, got {}",
        fixed.summary_applied()
    );

    let lock_after_fix = fixture.read_bytes("deno.lock");

    // Re-running fix is idempotent: nothing left to mature, lock byte-identical.
    let again = fixture.cooldown_json(&["fix", "--freeze", FREEZE]);
    assert_eq!(
        again.summary_applied(),
        0,
        "second fix must be a no-op (idempotent)"
    );
    assert_eq!(
        lock_after_fix,
        fixture.read_bytes("deno.lock"),
        "second fix must leave the lock byte-identical"
    );
}

/// A deno workspace whose dependency is declared in a MEMBER (`member/deno.json`), never the root.
/// deno resolves the whole workspace into one shared `deno.lock`, so the upgrade must reach the
/// member's import. The monorepo-conformance analog of the pnpm member-dep regression.
const WORKSPACE_ROOT_DENO_JSON: &str = indoc! {r#"
    {
      "workspace": ["./member"]
    }
"#};

const WORKSPACE_MEMBER_DENO_JSON: &str = indoc! {r#"
    {
      "name": "@cooldown/member",
      "version": "0.1.0",
      "exports": "./mod.ts",
      "imports": {
        "debug": "npm:debug@^4.0.0"
      }
    }
"#};

fn workspace_member_fixture(seed_cutoff: &str) -> Fixture {
    let fixture = Fixture::new();
    fixture.write("deno.json", WORKSPACE_ROOT_DENO_JSON);
    fixture.write("member/deno.json", WORKSPACE_MEMBER_DENO_JSON);
    fixture.write("member/mod.ts", "");
    seed_lock(&fixture, seed_cutoff);
    fixture
}

#[test]
fn upgrade_moves_a_member_declared_dependency() {
    skip_if_missing!("deno");
    let fixture = workspace_member_fixture(SEED_EARLY);

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(
        upgrade.ok(),
        "upgrade should succeed: {}",
        fixture
            .cooldown(&["upgrade", "--freeze", FREEZE])
            .stderr_str()
    );

    // debug is imported only by the member, never the workspace root. The whole-workspace re-resolve
    // MUST reach the member and move it forward within its major.
    assert!(
        upgrade.applied_names().contains("debug"),
        "member-declared debug must be upgraded: applied={:?}, held={:?}",
        upgrade.applied_names(),
        upgrade.held_conflict_names()
    );
    let ChangeVersions { from, to } = upgrade
        .change_for("debug")
        .expect("debug should be in the report");
    assert_ne!(from, to, "debug must move to a newer matured version");

    // Converged: a second upgrade is a byte-stable no-op.
    let lock_after_first = fixture.read_bytes("deno.lock");
    let second = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert_eq!(
        second.summary_applied(),
        0,
        "second upgrade must be a fixed point"
    );
    assert_eq!(
        lock_after_first,
        fixture.read_bytes("deno.lock"),
        "lock must be byte-identical across the two converged runs"
    );
}

#[test]
fn outdated_does_not_falsely_block_a_member_declared_dependency() {
    skip_if_missing!("deno");
    let fixture = workspace_member_fixture(SEED_EARLY);

    let outdated = fixture.cooldown_json(&["outdated", "--freeze", FREEZE]);
    let adoptable = outdated.outdated_with_status("adoptable");
    let blocked = outdated.outdated_with_status("blocked");

    assert!(
        adoptable.contains("debug"),
        "member-declared debug must be adoptable: adoptable={adoptable:?}, blocked={blocked:?}"
    );
    assert!(
        !blocked.contains("debug"),
        "member-declared debug must NOT be falsely blocked: blocked={blocked:?}"
    );
}

/// An upgrade changes the version in every import of a package and nothing else in it: a subpath
/// and a range that admits the target stay, and the project keeps one version of each package.
#[test]
fn upgrade_keeps_the_subpath_and_range_of_every_import() {
    skip_if_missing!("deno");
    let manifest = indoc! {r#"
        {
          "imports": {
            "@std/path": "jsr:@std/path@~1.0.5",
            "@std/path/posix": "jsr:@std/path@~1.0.5/posix",
            "fmt": "jsr:@std/fmt@^1.0.0/colors",
            "pinned": "jsr:@std/assert@1.0.5"
          }
        }
    "#};
    let fixture = Fixture::new();
    fixture.write("deno.json", manifest);
    seed_lock(&fixture, "2024-10-01T00:00:00Z");

    let freeze = "2025-06-01T00:00:00Z";
    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", freeze]);
    let landed = |name: &str| {
        let ChangeVersions { to, .. } = upgrade
            .change_for(name)
            .unwrap_or_else(|| panic!("{name} should move: {upgrade:#?}"));
        to
    };
    let path = landed("@std/path");
    landed("@std/fmt");
    assert!(
        !upgrade.applied_names().contains("@std/assert"),
        "{upgrade:#?}"
    );

    assert_eq!(
        String::from_utf8(fixture.read_bytes("deno.json")).unwrap(),
        manifest.replace("~1.0.5", &format!("~{path}"))
    );
    let lock = String::from_utf8(fixture.read_bytes("deno.lock")).unwrap();
    assert_eq!(lock.matches("\"@std/path@").count(), 1, "{lock}");
    let check = fixture.cooldown_json(&["check", "--freeze", freeze]);
    assert!(check.ok(), "{check:#?}");

    let again = fixture.cooldown_json(&["upgrade", "--freeze", freeze]);
    assert_eq!(again.summary_applied(), 0, "{again:#?}");
    assert_eq!(
        String::from_utf8(fixture.read_bytes("deno.lock")).unwrap(),
        lock
    );
}

/// A package with a window of its own lands on its target although its range and the project's
/// window admit a newer release, and the lock has nothing that only the newer one needs.
#[test]
fn upgrade_lands_an_older_target_than_the_range_admits() {
    skip_if_missing!("deno");
    let manifest = indoc! {r#"
        {
          "imports": {
            "@std/path": "jsr:@std/path@^1.0.0",
            "posix/": "jsr:/@std/path@^1.0.0/posix/"
          }
        }
    "#};
    let fixture = Fixture::new();
    fixture.write("deno.json", manifest);
    seed_lock(&fixture, "2024-08-01T00:00:00Z");
    fixture.write(
        "cooldown.toml",
        indoc! {r#"
            freeze = "2025-07-20T00:00:00Z"

            [package."@std/path"]
            freeze = "2025-06-20T00:00:00Z"
        "#},
    );

    // 1.1.1 came between the two dates and is the first release that needs `@std/internal`.
    let upgrade = fixture.cooldown_json(&["upgrade"]);

    let ChangeVersions { to, .. } = upgrade
        .change_for("@std/path")
        .unwrap_or_else(|| panic!("@std/path should move: {upgrade:#?}"));
    assert_eq!(to, "1.1.0");
    assert_eq!(
        String::from_utf8(fixture.read_bytes("deno.json")).unwrap(),
        manifest
    );
    let lock = String::from_utf8(fixture.read_bytes("deno.lock")).unwrap();
    assert!(lock.contains(r#""jsr:@std/path@1": "1.1.0""#), "{lock}");
    assert!(!lock.contains("@std/internal"), "{lock}");
    assert!(!lock.contains("jsr:@std/path@1.1.0"), "{lock}");
    let check = fixture.cooldown_json(&["check"]);
    assert!(check.ok(), "{check:#?}");
}
