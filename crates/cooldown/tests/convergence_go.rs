//! End-to-end convergence tests that drive the REAL `go` toolchain against fixtures generated on
//! the fly in temp dirs. These guard the Go adapter's whole-graph re-resolve: the adapter now hands
//! every planned `module@version` target to a single batched `go get module1@v1 module2@v2 …`
//! invocation (one minimal-version-selection pass over the whole graph), runs one `go mod tidy`, and
//! builds the report from the full before/after `go.mod` diff — so a candidate can never silently
//! move another module and a converged graph re-applies to a byte-stable fixed point.
//!
//! # Determinism
//!
//! Go has **no** publish-date cutoff flag (no `--exclude-newer`; GOPROXY has no server-side date
//! filter), so the window cannot be handed to `go`. cooldown realizes it out-of-band: each module's
//! available tags come from `go list -m -versions` and their publish instants from the GOPROXY
//! `@v/<ver>.info` timestamps, the core computes each module's newest-within-window target, and the
//! adapter hands that concrete `module@<version>` to `go get`. Every test pins the resolution clock
//! with `--freeze <FREEZE>` (an absolute cutoff the core applies to those publish instants), so the
//! set of matured versions — and therefore the concrete targets cooldown computes — is reproducible
//! from the immutable module proxy history. The starting `go.mod`/`go.sum` is seeded with the real
//! `go mod tidy`; the assertions check INVARIANTS (convergence, no-silent-change, cross-command
//! agreement, build-gate rejection), never hard-coded versions.
//!
//! # The conflict
//!
//! A SAT-style mutual-exclusion ping-pong cannot exist in MVS: there are no `<` upper bounds, so two
//! modules can never force each other down forever — `go get A@vA` only raises floors. The realistic
//! Go conflict is a COMPILE/API incompatibility surfaced by `go build`, not by the resolver. The
//! `k8s.io/*` family is the canonical case: `k8s.io/client-go` must move in lockstep with
//! `k8s.io/api`/`k8s.io/apimachinery`, and a `client-go` pinned older than the `apimachinery` the
//! graph selects fails to compile (the `structured-merge-diff/v4` vs `/v6` mismatch). The build-gate
//! test seeds exactly that incompatible pair and asserts `go build ./...` (wired via `--build`)
//! catches the break.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration-test code; a failing assertion or missing fixture SHOULD panic (clippy.toml allows unwrap/expect/panic in tests)"
)]

mod support;

use indoc::{formatdoc, indoc};
use support::{Fixture, changed_packages, go_mod_pins};

/// The absolute resolution cutoff for the upgrade tests. The module proxy's release history before
/// this instant is immutable, so the matured-version set — and the concrete targets cooldown computes
/// — reproduce forever. At this instant the `k8s.io` v0.30/v0.31 line is matured and the seed v0.29.0
/// is upgradable.
const FREEZE: &str = "2024-08-01T00:00:00Z";

/// An earlier cutoff for the `fix` test: the seed is resolved at a newer `k8s.io` line, so several
/// deps are younger than this instant and are cooldown violations to mature down.
const FREEZE_FIX: &str = "2024-05-01T00:00:00Z";

/// The `main.go` that imports the seeded modules so `go mod tidy` keeps them in the require graph
/// (an unused require is pruned). It touches `k8s.io/api` and `k8s.io/apimachinery` types directly.
const MAIN_GO: &str = indoc! {r#"
    package main

    import (
    	corev1 "k8s.io/api/core/v1"
    	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
    )

    func main() {
    	_ = corev1.Pod{}
    	_ = metav1.ObjectMeta{}
    }
"#};

/// The upgrade fixture: the `k8s.io/api` + `k8s.io/apimachinery` lockstep seeded at an older line
/// (v0.29.0). Under `FREEZE` the whole-graph re-resolve raises them and floor-raises several shared
/// indirects (`k8s.io/klog`, `golang.org/x/net`, …) — the collateral the before/after `go.mod` diff
/// must surface.
fn go_mod(api: &str) -> String {
    formatdoc! {"
        module example.com/cooldown-go-fixture

        go 1.23

        require (
        \tk8s.io/api {api}
        \tk8s.io/apimachinery {api}
        )
    "}
}

/// Seed a `go.mod`/`go.sum` by resolving the fixture with the real `go mod tidy`. `GOFLAGS` is
/// cleared so an ambient `-mod=mod`/`-mod=vendor` does not change the seed shape.
fn seed(fixture: &Fixture, api_version: &str) {
    fixture.write("go.mod", &go_mod(api_version));
    fixture.write("main.go", MAIN_GO);
    fixture
        .run_tool("go", &["mod", "tidy"], &[("GOFLAGS", "")])
        .expect_success();
}

fn upgrade_fixture() -> Fixture {
    let fixture = Fixture::new();
    seed(&fixture, "v0.29.0");
    fixture
}

#[test]
fn upgrade_converges_to_a_fixed_point() {
    skip_if_missing!("go");
    let fixture = upgrade_fixture();

    // First upgrade: cooldown re-resolves the whole graph under the freeze cutoff, applying every
    // planned `module@version` in one batched `go get` pass and reporting the full `go.mod` diff.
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
    assert!(
        first.summary_applied() >= 2,
        "first upgrade should apply the k8s lockstep moves, got {}",
        first.summary_applied()
    );
    let mod_after_first = fixture.read_bytes("go.mod");
    let sum_after_first = fixture.read_bytes("go.sum");

    // Second upgrade: already at the fixed point, so nothing moves and go.mod/go.sum are
    // byte-identical — MVS settled to a unique fixed point, no oscillation.
    let second = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert_eq!(
        second.summary_applied(),
        0,
        "second upgrade must be a no-op (fixed point)"
    );
    assert_eq!(
        mod_after_first,
        fixture.read_bytes("go.mod"),
        "go.mod must be byte-identical across the two converged runs"
    );
    assert_eq!(
        sum_after_first,
        fixture.read_bytes("go.sum"),
        "go.sum must be byte-identical across the two converged runs"
    );
}

#[test]
fn upgrade_reports_every_moved_version_no_silent_change() {
    skip_if_missing!("go");
    let fixture = upgrade_fixture();

    let mod_before = fixture.read_bytes("go.mod");
    let report = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(report.ok(), "upgrade should succeed");
    let mod_after = fixture.read_bytes("go.mod");

    // Every reported module moved in go.mod, computed independently of the report. A collateral
    // floor-raise another candidate (or `go mod tidy`) forced on an indirect the plan never named
    // gets no row, since go.mod cannot pair it yet, but is never silent: a warning says the
    // collateral changes are unavailable.
    let moved_in_mod = changed_packages(&mod_before, &mod_after, go_mod_pins);
    assert!(
        !moved_in_mod.is_empty(),
        "the upgrade should have moved at least one module"
    );
    let reported = report.applied_names();
    assert!(
        reported.is_subset(&moved_in_mod),
        "every reported module moved: reported={reported:?}, go.mod-diff={moved_in_mod:?}"
    );
    // The one batch that changed go.mod spans the run, so its verified planned row stands.
    assert!(
        reported.contains("k8s.io/api"),
        "the single batch's planned move is reported: {reported:?}"
    );
    if reported != moved_in_mod {
        assert_eq!(report.warnings_of_kind("unpaired_move").len(), 1);
    }
}

/// The `main.go` for the transitive-advance fixture: it imports only `k8s.io/api`, so the module
/// graph is exactly that require's closure — the transitive under test enters the graph solely
/// through the direct require's MVS floors, never through a declaration of its own.
const TRANSITIVE_ADVANCE_MAIN: &str = indoc! {r#"
    package main

    import corev1 "k8s.io/api/core/v1"

    func main() { _ = corev1.Pod{} }
"#};

/// The transitive-advance fixture, Go's analogue of the cargo `rand_core` shape: the single direct
/// require is seeded at the newest release matured under `FREEZE` (`k8s.io/api` v0.30.3,
/// 2024-07-17; v0.31.0 and v0.30.4 are 2024-08-13/15, past the cutoff), so the direct layer is
/// inert. `go mod tidy` places its undeclared transitive `k8s.io/klog/v2` at the MVS floor
/// v2.120.1 (2024-01-18, apimachinery v0.30.3's require) while klog v2.130.1 (2024-06-20) is
/// matured under the same cutoff — the standalone shape only graph-wide transitive advance can
/// move, since nothing direct ever plans and MVS alone never rises above a floor.
fn transitive_advance_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write(
        "go.mod",
        indoc! {"
            module example.com/cooldown-go-transitive

            go 1.23

            require k8s.io/api v0.30.3
        "},
    );
    fixture.write("main.go", TRANSITIVE_ADVANCE_MAIN);
    fixture
        .run_tool("go", &["mod", "tidy"], &[("GOFLAGS", "")])
        .expect_success();
    fixture
}

#[test]
fn upgrade_advances_a_matured_transitive_no_direct_require_drags() {
    skip_if_missing!("go");
    let fixture = transitive_advance_fixture();
    let pins_before = go_mod_pins(&fixture.read_bytes("go.mod"));
    assert_eq!(
        pins_before.get("k8s.io/api").map(String::as_str),
        Some("v0.30.3"),
        "seed sanity: the direct require"
    );
    assert_eq!(
        pins_before.get("k8s.io/klog/v2").map(String::as_str),
        Some("v2.120.1"),
        "the seed must hold the undeclared transitive at its MVS floor"
    );

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(upgrade.ok(), "upgrade should succeed");
    assert!(
        upgrade.applied_names().contains("k8s.io/klog/v2"),
        "the transitive advance must be its own applied row, got {:?}",
        upgrade.applied_names()
    );
    assert!(
        !upgrade.applied_names().contains("k8s.io/api"),
        "the already-matured direct require must not move"
    );
    let pins_after = go_mod_pins(&fixture.read_bytes("go.mod"));
    assert_eq!(
        pins_after.get("k8s.io/klog/v2").map(String::as_str),
        Some("v2.130.1"),
        "klog advances to the newest release matured under the freeze"
    );
    assert_eq!(
        pins_after.get("k8s.io/api").map(String::as_str),
        Some("v0.30.3"),
        "the direct require stays"
    );

    // Converged: a second run under the same freeze plans nothing new for the line.
    let second = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(second.ok(), "converged re-run should succeed");
    assert!(
        !second.applied_names().contains("k8s.io/klog/v2"),
        "a converged line re-applies to a fixed point, got {:?}",
        second.applied_names()
    );
}

#[test]
fn outdated_agrees_with_upgrade() {
    skip_if_missing!("go");
    let fixture = upgrade_fixture();

    // Converge first so `outdated` and `upgrade` describe the same stable state.
    fixture
        .cooldown(&["upgrade", "--freeze", FREEZE])
        .expect_success();

    let outdated = fixture.cooldown_json(&["outdated", "--freeze", FREEZE, "--transitive"]);
    let blocked = outdated.outdated_with_status("blocked");
    let adoptable = outdated.outdated_with_status("adoptable");

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE, "--dry-run"]);
    let held = upgrade.held_conflict_names();

    // Everything `upgrade` reports held, `outdated` must mark blocked. (`outdated --transitive`
    // can additionally mark statically-blocked candidates that `upgrade` — even with graph-wide
    // transitive advance — never plans, so `blocked` is a superset, not a strict equal.)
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
    skip_if_missing!("go");

    // Real upgrade converges one fixture; the held set on the converged state is the real held set.
    let real_fixture = upgrade_fixture();
    real_fixture
        .cooldown(&["upgrade", "--freeze", FREEZE])
        .expect_success();
    let real = real_fixture.cooldown_json(&["upgrade", "--freeze", FREEZE, "--dry-run"]);
    let real_held = real.held_conflict_names();

    // Dry-run on a separate converged fixture: the held set must match and go.mod is untouched.
    let dry_fixture = upgrade_fixture();
    dry_fixture
        .cooldown(&["upgrade", "--freeze", FREEZE])
        .expect_success();
    let mod_before = dry_fixture.read_bytes("go.mod");
    let dry = dry_fixture.cooldown_json(&["upgrade", "--freeze", FREEZE, "--dry-run"]);
    let dry_held = dry.held_conflict_names();
    let mod_after = dry_fixture.read_bytes("go.mod");

    assert_eq!(
        real_held, dry_held,
        "dry-run held set must equal the real upgrade held set: real={real_held:?}, dry={dry_held:?}"
    );
    assert_eq!(
        mod_before, mod_after,
        "--dry-run must leave go.mod byte-identical"
    );
    assert_eq!(
        dry.lock_status(),
        None,
        "--dry-run never re-locks, so lockStatus is null"
    );
}

#[test]
fn fix_is_idempotent_and_does_not_error() {
    skip_if_missing!("go");

    // Seed at a newer k8s line (v0.31.0) and evaluate under the earlier FREEZE_FIX: several deps are
    // younger than that cutoff and are cooldown violations. `fix` re-resolves the whole graph down to
    // the matured set in one batched pass.
    let fixture = Fixture::new();
    seed(&fixture, "v0.31.0");

    let fixed = fixture.cooldown_json(&["fix", "--freeze", FREEZE_FIX]);
    assert!(
        fixed.ok(),
        "fix should succeed: {}",
        fixture
            .cooldown(&["fix", "--freeze", FREEZE_FIX])
            .stderr_str()
    );
    assert_eq!(fixed.lock_status(), Some("current"), "fix re-locks cleanly");
    assert_eq!(fixed.summary_errors(), 0, "fix should not error");

    let mod_after_fix = fixture.read_bytes("go.mod");
    let sum_after_fix = fixture.read_bytes("go.sum");

    // Re-running fix is idempotent: whatever fix could reduce it already reduced, and whatever the
    // graph holds (MVS floors that cannot be lowered) it leaves — so nothing new is applied and the
    // lock is byte-identical, the fixed point.
    let again = fixture.cooldown_json(&["fix", "--freeze", FREEZE_FIX]);
    assert_eq!(
        again.summary_applied(),
        0,
        "second fix must be a no-op (idempotent)"
    );
    assert_eq!(
        mod_after_fix,
        fixture.read_bytes("go.mod"),
        "second fix must leave go.mod byte-identical"
    );
    assert_eq!(
        sum_after_fix,
        fixture.read_bytes("go.sum"),
        "second fix must leave go.sum byte-identical"
    );
}

/// The build-gate fixture: `k8s.io/client-go` pinned at v0.29.0 against `k8s.io/apimachinery`
/// v0.34.0. The two are API-incompatible (client-go v0.29's apply-configuration code references
/// `structured-merge-diff/v4` while apimachinery v0.34 moved to `/v6`), so `go build ./...` fails on
/// the joint resolve. A real git repo is initialized so `go build` does not fail on VCS stamping for
/// an unrelated reason — isolating the failure to the genuine API break.
const CLIENT_GO_MAIN: &str = indoc! {r#"
    package main

    import "k8s.io/client-go/kubernetes"

    func main() {
    	var _ *kubernetes.Clientset
    }
"#};

#[test]
fn build_gate_rejects_an_api_incompatible_joint_resolve() {
    skip_if_missing!("go");
    skip_if_missing!("git");

    let fixture = Fixture::new();
    fixture.write(
        "go.mod",
        indoc! {"
            module example.com/cooldown-go-buildgate

            go 1.23

            require (
            \tk8s.io/apimachinery v0.34.0
            \tk8s.io/client-go v0.29.0
            )
        "},
    );
    fixture.write("main.go", CLIENT_GO_MAIN);
    fixture
        .run_tool("go", &["mod", "tidy"], &[("GOFLAGS", "")])
        .expect_success();
    // A git repo so `go build ./...` stamps VCS cleanly; the only build failure is the API break.
    fixture
        .run_tool("git", &["init", "-q"], &[])
        .expect_success();

    // The incompatible pair compiles-breaks: the `--build` gate (`go build ./...`, wired via
    // finalize) must report the failure rather than declaring success on an uncompilable lock.
    let report = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE, "--build"]);
    assert_eq!(
        report.lock_status(),
        Some("current"),
        "the resolve itself re-locks; the failure is the compile gate, not the lock"
    );
    assert!(
        !report.ok(),
        "the API-incompatible joint resolve must not be reported ok"
    );
    assert!(
        report.summary_errors() >= 1,
        "the build gate must surface the compile break as an error, got {}",
        report.summary_errors()
    );
}

/// A monorepo of two INDEPENDENT Go modules, each with its own `go.mod`/`go.sum`. Go has no shared
/// lock — every module resolves on its own (`workspace_root` is false), so cooldown discovers each
/// `go.mod` as a separate project. This is Go's monorepo-conformance analog: a single `cooldown` run
/// at the repo root must upgrade EVERY module it discovers, not just the first.
const MULTI_MODULE_A_GO_MOD: &str = indoc! {"
        module example.com/a

        go 1.23

        require k8s.io/api v0.29.0
    "};

const MULTI_MODULE_A_MAIN: &str = indoc! {r#"
    package main

    import corev1 "k8s.io/api/core/v1"

    func main() { _ = corev1.Pod{} }
"#};

const MULTI_MODULE_B_GO_MOD: &str = indoc! {"
        module example.com/b

        go 1.23

        require k8s.io/apimachinery v0.29.0
    "};

const MULTI_MODULE_B_MAIN: &str = indoc! {r#"
    package main

    import metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"

    func main() { _ = metav1.ObjectMeta{} }
"#};

fn multi_module_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write("mod-a/go.mod", MULTI_MODULE_A_GO_MOD);
    fixture.write("mod-a/main.go", MULTI_MODULE_A_MAIN);
    fixture.write("mod-b/go.mod", MULTI_MODULE_B_GO_MOD);
    fixture.write("mod-b/main.go", MULTI_MODULE_B_MAIN);
    // Each module resolves independently (no shared lock), so seed each with its own `go mod tidy`
    // (`go -C <dir>` runs the command in that module directory).
    fixture
        .run_tool("go", &["-C", "mod-a", "mod", "tidy"], &[("GOFLAGS", "")])
        .expect_success();
    fixture
        .run_tool("go", &["-C", "mod-b", "mod", "tidy"], &[("GOFLAGS", "")])
        .expect_success();
    fixture
}

#[test]
fn upgrade_moves_every_module_in_a_multi_module_repo() {
    skip_if_missing!("go");
    let fixture = multi_module_fixture();

    let go_mod_before: Vec<Vec<u8>> = ["mod-a", "mod-b"]
        .iter()
        .map(|module| fixture.read_bytes(&format!("{module}/go.mod")))
        .collect();

    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(
        upgrade.ok(),
        "upgrade should succeed: {}",
        fixture
            .cooldown(&["upgrade", "--freeze", FREEZE])
            .stderr_str()
    );

    // A single run at the repo root must upgrade BOTH modules' deps — not just whichever it discovered
    // first. k8s.io/api is required only by mod-a, k8s.io/apimachinery only by mod-b.
    let applied = upgrade.applied_names();
    assert!(
        applied.contains("k8s.io/api"),
        "mod-a's k8s.io/api must be upgraded: applied={applied:?}"
    );
    assert!(
        applied.contains("k8s.io/apimachinery"),
        "mod-b's k8s.io/apimachinery must be upgraded: applied={applied:?}"
    );

    // Both modules' go.mod actually changed.
    for (module, before) in ["mod-a", "mod-b"].iter().zip(go_mod_before) {
        assert_ne!(
            before,
            fixture.read_bytes(&format!("{module}/go.mod")),
            "{module}/go.mod must change"
        );
    }
}

/// The cutoff for the commit-pin test: `sigs.k8s.io/kustomize/api` and `kyaml` v0.21.2 (published
/// 2026-09-30) are matured, v0.21.3 (2026-10-08, which needs Go 1.27) is not.
const FREEZE_COMMIT_PIN: &str = "2026-10-05T00:00:00Z";

/// The `k8s.io/kube-openapi` commit the commit-pin fixture requires directly.
/// kustomize v0.21.1 requires this commit too, while v0.21.2 requires the 2026-07 commit
/// `v0.0.0-20260721132016-d427ff9ee9ad`.
const KUBE_OPENAPI_PIN: &str = "v0.0.0-20241212222426-2c72e554b1e7";

const COMMIT_PIN_MAIN: &str = indoc::indoc! {r#"
    package main

    import (
    	"k8s.io/kube-openapi/pkg/validation/spec"
    	"sigs.k8s.io/kustomize/api/types"
    )

    func main() {
    	_ = spec.Schema{}
    	_ = types.Kustomization{}
    }
"#};

/// A project that requires `k8s.io/kube-openapi` directly at a commit and imports both modules, so
/// tidy keeps both requirements direct.
fn commit_pin_fixture() -> Fixture {
    let fixture = Fixture::new();
    write_commit_pin_module(&fixture, ".");
    fixture
}

/// Writes the commit-pin module into `dir` and seeds its `go.sum`.
fn write_commit_pin_module(fixture: &Fixture, dir: &str) {
    fixture.write(
        &format!("{dir}/go.mod"),
        &indoc::formatdoc! {"
            module example.com/cooldown-go-commit-pin

            go 1.24.0

            require (
            	k8s.io/kube-openapi {KUBE_OPENAPI_PIN}
            	sigs.k8s.io/kustomize/api v0.21.1
            )
        "},
    );
    fixture.write(&format!("{dir}/main.go"), COMMIT_PIN_MAIN);
    fixture
        .run_tool("go", &["-C", dir, "mod", "tidy"], &[("GOFLAGS", "")])
        .expect_success();
}

/// The workspace file of the workspace commit-pin fixture, on the Go its module declares.
const COMMIT_PIN_GO_WORK: &str = indoc! {"
    go 1.24.0

    use ./app
"};

/// The commit-pin module as the one module of a Go workspace, whose root `go.work` declares the
/// module's own `go 1.24.0`.
/// kustomize v0.21.2 declares `go 1.26.0`, so `go get` of either held candidate raises `go.work`
/// with the module's `go.mod`.
fn workspace_commit_pin_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write("go.work", COMMIT_PIN_GO_WORK);
    write_commit_pin_module(&fixture, "app");
    fixture
}

/// Runs the kustomize-only upgrade the commit-pin tests share, with `envs` added to cooldown's
/// environment.
fn upgrade_kustomize(fixture: &Fixture, envs: &[(&str, &str)]) -> support::Envelope {
    fixture.cooldown_json_env(
        &[
            "upgrade",
            "--freeze",
            FREEZE_COMMIT_PIN,
            "--package",
            "sigs.k8s.io/kustomize/*",
        ],
        envs,
    )
}

/// Both kustomize candidates are held for the kube-openapi pin, and the module's `go.mod` (at
/// `go_mod`) is unchanged.
fn assert_commit_pin_held(
    fixture: &Fixture,
    report: &support::Envelope,
    go_mod: &str,
    go_mod_before: &[u8],
) {
    assert!(report.ok(), "a held candidate is not a failure");
    assert_eq!(
        report
            .item_field_str("sigs.k8s.io/kustomize/api", "to")
            .as_deref(),
        Some("v0.21.2"),
        "the cutoff matures v0.21.2 only, so the held target is not the Go 1.27 release v0.21.3"
    );

    // Both candidates are held, and each says which pin it would have moved.
    for name in ["sigs.k8s.io/kustomize/api", "sigs.k8s.io/kustomize/kyaml"] {
        let detail = report.skip_detail_for(name).unwrap_or_default();
        assert!(
            detail.contains("k8s.io/kube-openapi") && detail.contains(KUBE_OPENAPI_PIN),
            "{name} must be held for moving the kube-openapi pin, got {detail:?}"
        );
    }
    assert!(
        report.applied_names().is_empty(),
        "nothing lands, got {:?}",
        report.applied_names()
    );
    assert_eq!(
        go_mod_before,
        fixture.read_bytes(go_mod),
        "go.mod keeps the pin and every other requirement"
    );
}

/// A planned upgrade that would drag a directly required commit pin to another commit is held,
/// leaving the pin where the project put it.
/// Commit pins are never upgrade candidates, so nothing else stops a dependent's minimum
/// requirement from moving one, and the moved commit can be API-incompatible with the rest of the
/// build (kube-openapi's later commits switch to `structured-merge-diff/v7`).
#[test]
fn upgrade_holds_a_candidate_that_would_move_a_direct_commit_pin() {
    skip_if_missing!("go");
    let fixture = commit_pin_fixture();
    let go_mod_before = fixture.read_bytes("go.mod");
    assert_eq!(
        go_mod_pins(&go_mod_before)
            .get("k8s.io/kube-openapi")
            .map(String::as_str),
        Some(KUBE_OPENAPI_PIN),
        "seed sanity: the direct commit pin"
    );

    // Scope the run to kustomize, so the only candidates are the two modules whose v0.21.2 raises
    // kube-openapi's minimum requirement.
    let report = upgrade_kustomize(&fixture, &[]);
    assert_commit_pin_held(&fixture, &report, "go.mod", &go_mod_before);
}

/// A `GOFLAGS` saved with `go env -w` reaches every `go` command even when the environment does not
/// set one.
/// An editing flag there makes `go mod edit -json` report a `go.mod` without the pin, while
/// `go get` ignores it and moves the pin all the same, so cooldown must neutralize saved flags too.
#[test]
fn upgrade_holds_a_commit_pin_that_saved_goflags_would_hide() {
    skip_if_missing!("go");
    let fixture = commit_pin_fixture();
    let go_mod_before = fixture.read_bytes("go.mod");
    fixture.write("goenv", "GOFLAGS=-droprequire=k8s.io/kube-openapi\n");
    let goenv = fixture.root().join("goenv");
    let goenv = goenv.to_str().expect("UTF-8 fixture path");

    let report = upgrade_kustomize(&fixture, &[("GOENV", goenv)]);
    assert_commit_pin_held(&fixture, &report, "go.mod", &go_mod_before);
}

/// The module only the testify fixture's module graph holds: testify's own `go.mod` requires it for
/// `testify/mock`, which the fixture does not import.
const OBJX: &str = "github.com/stretchr/objx";

/// The testify fixture's `main.go`, which imports only `testify/assert`.
const GRAPH_ONLY_MAIN: &str = indoc::indoc! {r#"
    package main

    import "github.com/stretchr/testify/assert"

    func main() { _ = assert.Equal }
"#};

/// A pruned (`go 1.21`) module on testify v1.8.4, which requires objx v0.5.0.
/// Under `FREEZE` both testify v1.9.0 and objx v0.5.2 have matured.
fn graph_only_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write(
        "go.mod",
        indoc::indoc! {"
            module example.com/cooldown-go-graph-only

            go 1.21

            require github.com/stretchr/testify v1.8.4
        "},
    );
    fixture.write("main.go", GRAPH_ONLY_MAIN);
    fixture
        .run_tool("go", &["mod", "tidy"], &[("GOFLAGS", "")])
        .expect_success();
    fixture
}

/// A module that is in the module graph but not required by a pruned `go.mod` builds nothing, and
/// `go mod tidy` drops a requirement an upgrade would add, so it is neither listed nor planned.
#[test]
fn a_module_only_the_graph_holds_is_neither_listed_nor_planned() {
    skip_if_missing!("go");
    let fixture = graph_only_fixture();

    // objx is in the module graph, while `go.mod` does not require it.
    let graph = fixture
        .run_tool("go", &["list", "-m", "all"], &[("GOFLAGS", "")])
        .expect_success()
        .stdout_str();
    assert!(graph.contains(OBJX), "{graph}");
    let go_mod = String::from_utf8(fixture.read_bytes("go.mod")).expect("UTF-8 go.mod");
    assert!(!go_mod.contains(OBJX), "{go_mod}");

    // The required testify upgrade is reported, and objx appears in neither report.
    let outdated = fixture.cooldown_json(&["outdated", "--freeze", FREEZE, "--transitive"]);
    let upgrade = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE, "--dry-run"]);
    for (command, report) in [("outdated", &outdated), ("upgrade", &upgrade)] {
        assert!(report.ok(), "{command} failed: {report:?}");
        assert_eq!(report.summary_errors(), 0, "{command}: {report:?}");
        let names = report.item_names();
        assert!(
            names.contains("github.com/stretchr/testify"),
            "{command}: {names:?}"
        );
        assert!(!names.contains(OBJX), "{command}: {names:?}");
    }
}

/// A `vendor` directory makes Go default to `-mod=vendor`, which can neither list the modules nor
/// build one that moved.
/// An upgrade leaves the directory out of date, says so once, and has nothing left to do once
/// `go mod vendor` has run (#397).
#[test]
fn a_vendored_module_is_read_and_upgraded() {
    skip_if_missing!("go");
    let fixture = graph_only_fixture();
    // Go stamps a program with the state of its repository, which the fixture's lacks.
    fixture.write(
        "main.go",
        &GRAPH_ONLY_MAIN.replace("package main", "package demo"),
    );
    let vendor = || {
        fixture
            .run_tool("go", &["mod", "vendor"], &[("GOFLAGS", "")])
            .expect_success();
    };
    vendor();

    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE]);
    assert!(check.ok(), "{check:?}");

    let upgrade = fixture.cooldown_json(&["upgrade", "--build", "--freeze", FREEZE]);
    assert!(upgrade.ok(), "{upgrade:?}");
    assert!(
        upgrade
            .applied_names()
            .contains("github.com/stretchr/testify"),
        "{upgrade:?}"
    );
    let warnings = upgrade.warnings_of_kind("stale_lock");
    assert_eq!(warnings.len(), 1, "{upgrade:?}");
    assert!(
        format!("{warnings:?}").contains("run `go mod vendor`"),
        "{warnings:?}"
    );

    vendor();
    let again = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(again.ok(), "{again:?}");
    assert!(again.applied_names().is_empty(), "{again:?}");
    assert!(again.warnings_of_kind("stale_lock").is_empty(), "{again:?}");
}

/// The cutoff for the `max-major` test, at which `go.opentelemetry.io/otel/sdk/metric` v1.19.0
/// has matured.
const FREEZE_MAX_MAJOR: &str = "2023-10-01T00:00:00Z";

/// A pruned (`go 1.21`) module on `sdk/metric` v0.38.0, which requires `otel/metric` v0.38.0,
/// with `otel/metric` capped at major 0.
/// `sdk/metric` v1.19.0 requires `otel/metric` v1.19.0, the same module path in Go.
fn max_major_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write(
        "go.mod",
        &indoc::formatdoc! {"
            module example.com/cooldown-go-max-major

            go 1.21

            require {OTEL_SDK_METRIC} v0.38.0
        "},
    );
    fixture.write(
        "main.go",
        &indoc::formatdoc! {r#"
            package main

            import "{OTEL_SDK_METRIC}"

            func main() {{ _ = metric.NewMeterProvider }}
        "#},
    );
    fixture.write(
        "cooldown.toml",
        &indoc::formatdoc! {r#"
            [tool.go.package."{OTEL_METRIC}"]
            max-major = 0
        "#},
    );
    fixture
        .run_tool("go", &["mod", "tidy"], &[("GOFLAGS", "")])
        .expect_success();
    fixture
}

/// An upgrade whose minimal version selection would raise a capped module onto its next major is
/// rolled back and held for that module, even though the cap names a module the plan never moves.
#[test]
fn upgrade_holds_a_candidate_that_would_lift_a_capped_module_across_its_max_major() {
    skip_if_missing!("go");
    let fixture = max_major_fixture();
    let go_mod_before = fixture.read_bytes("go.mod");
    assert!(
        go_mod_pins(&go_mod_before)
            .get(OTEL_METRIC)
            .is_some_and(|version| version.starts_with("v0.")),
        "seed sanity: the capped module starts on v0"
    );

    // Only `sdk/metric` is planned, so its move to v1 drags `otel/metric` along as collateral.
    let report = fixture.cooldown_json(&[
        "upgrade",
        "--major",
        "--freeze",
        FREEZE_MAX_MAJOR,
        "--package",
        OTEL_SDK_METRIC,
    ]);

    assert!(report.ok(), "a held candidate is not a failure: {report:?}");
    assert!(
        report
            .skipped_reasons_for(OTEL_SDK_METRIC)
            .contains("max_major_held"),
        "{:?}",
        report.skipped_reasons_for(OTEL_SDK_METRIC)
    );
    assert!(
        report
            .skipped_offending_for(OTEL_SDK_METRIC)
            .is_some_and(|offending| offending.starts_with(OTEL_METRIC)),
        "the hold names the capped module, got {:?}",
        report.skipped_offending_for(OTEL_SDK_METRIC)
    );
    assert!(
        report.applied_names().is_empty(),
        "nothing lands, got {:?}",
        report.applied_names()
    );
    assert_eq!(
        go_mod_before,
        fixture.read_bytes("go.mod"),
        "the rolled-back trial leaves go.mod as it was"
    );
}

/// The cutoff for the next-major-path test: `github.com/cenkalti/backoff/v4` v4.0.2 has matured.
const FREEZE_PATH_MAJOR: &str = "2020-06-01T00:00:00Z";

const BACKOFF_V3: &str = "github.com/cenkalti/backoff/v3";
const BACKOFF_V4: &str = "github.com/cenkalti/backoff/v4";

/// A module on `backoff/v3`, whose next major lives under the module path `backoff/v4`.
fn path_major_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write(
        "go.mod",
        &indoc::formatdoc! {"
            module example.com/cooldown-go-path-major

            go 1.21

            require {BACKOFF_V3} v3.2.2
        "},
    );
    fixture.write(
        "main.go",
        &indoc::formatdoc! {r#"
            package main

            import "{BACKOFF_V3}"

            func main() {{ _ = backoff.NewExponentialBackOff() }}
        "#},
    );
    fixture
        .run_tool("go", &["mod", "tidy"], &[("GOFLAGS", "")])
        .expect_success();
    fixture
}

/// `upgrade --major` moves a module onto its next major's module path, a name the `--package`
/// filter that selected the old path leaves out, and `outdated` still reports that move as the
/// row's landing (#173).
#[test]
fn outdated_reports_a_package_scoped_move_onto_the_next_major_path() {
    skip_if_missing!("go");
    let fixture = path_major_fixture();
    let scope = [
        "--major",
        "--freeze",
        FREEZE_PATH_MAJOR,
        "--package",
        BACKOFF_V3,
    ];

    let upgrade = fixture.cooldown_json(&[&["upgrade", "--dry-run"][..], &scope].concat());
    let outdated = fixture.cooldown_json(&[&["outdated"][..], &scope].concat());

    let landed = upgrade
        .applied_change_for(BACKOFF_V4)
        .unwrap_or_else(|| panic!("the dry run moves the module onto v4: {upgrade:?}"));
    assert!(landed.to.starts_with("v4."), "{landed:?}");
    assert_eq!(
        outdated.item_field_str(BACKOFF_V3, "status").as_deref(),
        Some("adoptable"),
        "{outdated:?}"
    );
    assert_eq!(
        outdated.item_field_str(BACKOFF_V3, "adoptableTarget"),
        Some(landed.to),
        "{outdated:?}"
    );
}

/// The cutoff for the requirer-follow test: `go.opentelemetry.io/otel/sdk/metric` v1.19.0 has
/// matured, and with it `go.opentelemetry.io/otel/metric` v1.19.0, which it requires.
const FREEZE_OTEL: &str = "2023-10-01T00:00:00Z";

const OTEL_SDK_METRIC: &str = "go.opentelemetry.io/otel/sdk/metric";
const OTEL_METRIC: &str = "go.opentelemetry.io/otel/metric";

/// A `go 1.21` module on `otel/sdk/metric` v0.38.0, which requires `otel/metric` v0.38.0 as an
/// indirect requirement.
fn otel_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write(
        "go.mod",
        &indoc::formatdoc! {"
            module example.com/cooldown-go-otel

            go 1.21

            require {OTEL_SDK_METRIC} v0.38.0
        "},
    );
    fixture.write(
        "main.go",
        &indoc::formatdoc! {r#"
            package main

            import "{OTEL_SDK_METRIC}"

            func main() {{ _ = metric.NewMeterProvider }}
        "#},
    );
    fixture
        .run_tool("go", &["mod", "tidy"], &[("GOFLAGS", "")])
        .expect_success();
    fixture
}

/// Under `--major`, `otel/sdk/metric` v1.19.0 requires `otel/metric` v1.19.0, while the plan
/// advances the indirect `otel/metric` only within v0, to v0.38.1.
/// The indirect module follows the requirer instead of holding it: the upgrade lands, and the
/// module, which went past its own target, is not reported as held (#348).
#[test]
fn an_indirect_module_follows_a_requirer_that_needs_it_newer() {
    skip_if_missing!("go");
    let fixture = otel_fixture();

    let report = fixture.cooldown_json(&["upgrade", "--major", "--freeze", FREEZE_OTEL]);

    assert!(report.ok(), "{report:?}");
    assert_eq!(report.summary_errors(), 0, "{report:?}");
    let pins = go_mod_pins(&fixture.read_bytes("go.mod"));
    assert_eq!(
        pins.get(OTEL_SDK_METRIC).map(String::as_str),
        Some("v1.19.0")
    );
    assert_eq!(pins.get(OTEL_METRIC).map(String::as_str), Some("v1.19.0"));
    for module in [OTEL_SDK_METRIC, OTEL_METRIC] {
        assert!(report.skipped_reasons_for(module).is_empty(), "{report:?}");
    }
    // Its real move follows its requirers, a collateral change go.mod cannot pair yet: no row
    // claims it, and the warning says so.
    assert!(!report.applied_names().contains(OTEL_METRIC), "{report:?}");
    assert_eq!(report.warnings_of_kind("unpaired_move").len(), 1);
}

/// Writes the tidy module `example.com/<name>` into the directory `name`.
/// It requires `dependency` at `version` and imports its root package.
fn write_module(fixture: &Fixture, name: &str, dependency: &str, version: &str) {
    fixture.write(
        &format!("{name}/go.mod"),
        &formatdoc! {"
            module example.com/{name}

            go 1.21

            require {dependency} {version}
        "},
    );
    fixture.write(
        &format!("{name}/{name}.go"),
        &formatdoc! {r#"
            package {name}

            import _ "{dependency}"
        "#},
    );
    fixture
        .run_tool("go", &["-C", name, "mod", "tidy"], &[("GOWORK", "off")])
        .expect_success();
}

/// The copy that a preview works on has the packages the module imports, also from a directory that
/// another tool would generate (#490) or that `./...` does not match (#504).
#[test]
fn a_preview_reads_packages_whatever_their_directory_is_named() {
    skip_if_missing!("go");
    let fixture = Fixture::new();
    write_module(&fixture, "app", "github.com/spf13/pflag", "v1.0.5");
    let directories = ["internal/target", "internal/vendor", "testdata/helper"];
    for (number, directory) in directories.iter().enumerate() {
        fixture.write(&format!("app/{directory}/package.go"), "package imported\n");
        fixture.write(
            &format!("app/import{number}.go"),
            &formatdoc! {r#"
                package app

                import _ "example.com/app/{directory}"
            "#},
        );
    }

    // pflag v1.0.6 is of 2025-01-09.
    let freeze = ["--freeze", "2025-02-01T00:00:00Z"];
    let preview = fixture.cooldown_json(&[&["upgrade", "--dry-run"][..], &freeze].concat());

    assert!(preview.ok(), "{preview:#?}");
    assert_eq!(preview.summary_applied(), 1, "{preview:#?}");
}

/// A module that the `go.work` above it does not list is judged and upgraded by its own `go.mod`:
/// left to itself, `go` answers for the listed module instead (#471).
/// `GOWORK` can name a workspace as well, which does not list the copy a dry run works on (#468).
#[test]
fn a_module_outside_the_workspace_is_judged_by_its_own_go_mod() {
    skip_if_missing!("go");
    let fixture = Fixture::new();
    fixture.write("go.work", "go 1.21\n\nuse ./app\n");
    write_module(&fixture, "app", "github.com/spf13/pflag", "v1.0.5");
    write_module(&fixture, "tools", "github.com/google/uuid", "v1.5.0");

    // uuid v1.5.0 was tagged on 2023-12-12, after the cutoff.
    let young = fixture.cooldown_json(&["check", "--freeze", "2023-12-01T00:00:00Z"]);
    assert_eq!(young.summary_errors(), 0, "{young:#?}");
    assert_eq!(young.summary_violations(), 1, "{young:#?}");
    let both = ["github.com/google/uuid", "github.com/spf13/pflag"].map(String::from);
    assert!(young.item_names().contains(&both[0]), "{young:#?}");

    // uuid v1.6.0 is of 2024-01-23, and pflag v1.0.6 of 2025-01-09.
    let freeze = ["--freeze", "2025-02-01T00:00:00Z"];
    let work = fixture.root().join("go.work");
    let work = [("GOWORK", work.to_str().expect("UTF-8 path"))];
    for env in [&[][..], &work] {
        let outdated = fixture.cooldown_json_env(&[&["outdated"][..], &freeze].concat(), env);
        let adoptable = outdated.outdated_with_status("adoptable");
        assert_eq!(adoptable, both.clone().into(), "{outdated:#?}");
        let preview = ["upgrade", "--dry-run"];
        let planned = fixture.cooldown_json_env(&[&preview[..], &freeze].concat(), env);
        assert!(planned.ok(), "{planned:#?}");
        assert_eq!(planned.applied_names(), both.clone().into(), "{planned:#?}");
    }
    let upgraded = fixture.cooldown_json(&[&["upgrade"][..], &freeze].concat());
    assert!(upgraded.ok(), "{upgraded:#?}");
    for (module, dependency, version) in [
        ("app", "github.com/spf13/pflag", "v1.0.6"),
        ("tools", "github.com/google/uuid", "v1.6.0"),
    ] {
        let pins = go_mod_pins(&fixture.read_bytes(&format!("{module}/go.mod")));
        assert_eq!(pins.get(dependency).map(String::as_str), Some(version));
    }
}

/// Each module of a workspace is judged and changed by its own `go.mod`, although `go list` answers
/// for all of them together (#476).
#[test]
fn every_workspace_module_is_judged_by_its_own_go_mod() {
    skip_if_missing!("go");
    let (pflag, uuid) = ("github.com/spf13/pflag", "github.com/google/uuid");
    let fixture = Fixture::new();
    fixture.write(
        "go.work",
        "go 1.21\n\nuse (\n\t./app\n\t./lib\n\t./tools\n)\n",
    );
    write_module(&fixture, "app", pflag, "v1.0.5");
    write_module(&fixture, "lib", pflag, "v1.0.5");
    write_module(&fixture, "tools", uuid, "v1.6.0");

    let work = fixture.root().join("go.work");
    let env = [("GOWORK", work.to_str().expect("UTF-8 path"))];

    // pflag v1.0.6 is of 2025-01-09.
    let upgrade = ["upgrade", "--freeze", "2025-02-01T00:00:00Z"];
    let upgraded = fixture.cooldown_json_env(&upgrade, &env);
    assert!(upgraded.ok(), "{upgraded:#?}");
    for module in ["app", "lib"] {
        let pins = go_mod_pins(&fixture.read_bytes(&format!("{module}/go.mod")));
        assert_eq!(pins.get(pflag).map(String::as_str), Some("v1.0.6"));
    }

    // Both require the version that is too young now, each by its own choice, and `tools` has
    // nothing to do with it.
    let check = ["check", "--freeze", "2025-01-01T00:00:00Z"];
    let young = fixture.cooldown_json_env(&check, &env);
    assert_eq!(young.summary_checked(), 3, "{young:#?}");
    assert_eq!(young.summary_direct_violations(), 2, "{young:#?}");
    assert_eq!(young.item_projects_for(pflag), ["app", "lib"], "{young:#?}");
    for item in young.items() {
        assert_eq!(item.get("graphFloor"), None, "{item:#?}");
    }
}

/// A version that only a dependency requires belongs to every module of the workspace. So an upgrade
/// of one module must not bring in a version that the policy of another one forbids (#498).
#[test]
fn an_upgrade_respects_the_policies_of_the_other_workspace_modules() {
    skip_if_missing!("go");
    let (cobra, md2man) = ("github.com/spf13/cobra", "github.com/cpuguy83/go-md2man/v2");
    let fixture = Fixture::new();
    fixture.write("go.work", "go 1.21\n\nuse (\n\t./app\n\t./docs\n)\n");
    write_module(&fixture, "app", cobra, "v1.7.0");
    write_module(&fixture, "docs", md2man, "v2.0.2");
    fixture.write("cooldown.toml", r#"freeze = "2026-01-01""#);
    let policy = formatdoc! {r#"
        [package."{md2man}"]
        freeze = "2024-01-01"
    "#};
    fixture.write("docs/cooldown.toml", &policy);
    let before = fixture.cooldown_json(&["check"]);
    assert!(before.ok(), "{before:#?}");

    // The newest cobra needs go-md2man v2.0.6 of 2024.
    let upgrade = ["upgrade", "--package", cobra];
    let assert_held = |held: &support::Envelope| {
        assert!(held.ok() && held.applied_names().is_empty(), "{held:#?}");
        let row = held.items().iter().find(|row| row["name"] == cobra);
        let offending = &row.expect("a row")["skipped"]["offending"];
        assert_eq!(offending, md2man, "{held:#?}");
    };
    let preview = [&upgrade[..], &["--dry-run"]].concat();
    assert_held(&fixture.cooldown_json(&preview));
    assert_held(&fixture.cooldown_json(&upgrade));
    let after = fixture.cooldown_json(&["check"]);
    assert!(after.ok(), "{after:#?}");

    // With a workspace of its own, `docs` does not build with that version, unless `GOWORK` names
    // the shared one.
    fixture.write("docs/go.work", "go 1.21\n\nuse .\n");
    let shared = fixture.root().join("go.work");
    let shared = [("GOWORK", shared.to_str().expect("a UTF-8 path"))];
    assert_held(&fixture.cooldown_json_env(&upgrade, &shared));
    let upgraded = fixture.cooldown_json(&upgrade);
    assert_eq!(
        upgraded.applied_names(),
        [cobra.to_string()].into(),
        "{upgraded:#?}"
    );
}

fn sibling_workspace() -> Fixture {
    let fixture = Fixture::new();
    // Seed valid sums before adding the import that only the workspace can resolve.
    write_module(&fixture, "app", "github.com/google/uuid", "v1.5.0");
    add_workspace_sibling(&fixture);
    fixture
}

fn add_workspace_sibling(fixture: &Fixture) {
    fixture.write(
        "go.work",
        indoc! {"
            go 1.21

            use (
                ./app
                ./lib
            )
        "},
    );
    fixture.write(
        "lib/go.mod",
        indoc! {"
            module example.com/seedbed

            go 1.21
        "},
    );
    fixture.write("lib/lib.go", "package seedbed");
    fixture.write(
        "app/sibling.go",
        indoc! {r#"
            package app

            import _ "example.com/seedbed"
        "#},
    );
}

#[test]
fn check_reports_a_young_pin_even_when_tidy_cannot_find_a_sibling() {
    skip_if_missing!("go");
    let fixture = sibling_workspace();
    // uuid v1.5.0 was released on 2023-12-12.
    let check = [
        "check",
        "--freeze",
        "2023-12-01T00:00:00Z",
        "--allow-stale-lock",
        "--json",
    ];
    let output = fixture.cooldown(&check);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("check report");
    assert_eq!(output.status.code(), Some(4), "{report:#}");
    assert_eq!(report["summary"]["violations"], 1, "{report:#}");
    assert_eq!(report["items"][0]["name"], "github.com/google/uuid");
    assert!(report["items"][0]["ageDays"].is_number(), "{report:#}");
    assert_eq!(report["errors"][0]["kind"], "tool_failed");
    assert_eq!(report["errors"][0]["project"], "app");
    assert_eq!(report["errors"][0]["path"], "go.mod");
    let message = report["errors"][0]["message"].as_str().expect("tidy error");
    assert!(message.contains("go mod tidy -diff"), "{message}");
    assert!(message.contains("example.com/seedbed"), "{message}");
}

#[test]
fn outdated_reports_a_failed_tidy_even_when_the_only_import_is_a_sibling() {
    skip_if_missing!("go");
    let fixture = Fixture::new();
    fixture.write(
        "app/go.mod",
        indoc! {"
            module example.com/app

            go 1.21
        "},
    );
    add_workspace_sibling(&fixture);
    let output = fixture.cooldown(&["outdated", "--no-progress"]);
    let report = output.stdout_str();
    assert_eq!(output.status.code(), Some(0), "{report}");
    assert_eq!(report.matches("ignores go.work").count(), 1, "{report}");
}

#[test]
fn a_workspace_only_import_stops_changes_and_previews_for_the_module() {
    skip_if_missing!("go");
    let fixture = sibling_workspace();
    // A version-specific workspace replacement lets Go read the graph even with a requirement.
    let require = "-require=example.com/seedbed@v0.0.0";
    fixture
        .run_tool("go", &["-C", "app", "mod", "edit", require], &[])
        .expect_success();
    let replace = "-replace=example.com/seedbed@v0.0.0=./lib";
    fixture
        .run_tool("go", &["work", "edit", replace], &[])
        .expect_success();
    let files = ["app/go.mod", "app/go.sum", "app/sibling.go", "go.work"];
    let before = files.map(|path| fixture.read_bytes(path));
    // An explicit workspace lists the source module, which a temporary copy cannot join.
    let work = fixture.root().join("go.work");
    let env = [("GOWORK", work.to_str().expect("UTF-8 path"))];
    for (command, code) in [
        (&["upgrade"][..], 4),
        (&["upgrade", "--dry-run"], 4),
        (&["outdated"], 0),
        (&["fix"], 4),
        (&["fix", "--dry-run"], 4),
    ] {
        let freeze = if command[0] == "fix" {
            "2023-12-01T00:00:00Z"
        } else {
            FREEZE
        };
        let output = fixture.cooldown_in_env(
            None,
            &[command, &["--freeze", freeze, "--no-progress"]].concat(),
            &env,
        );
        let report = output.stdout_str();
        assert_eq!(output.status.code(), Some(code), "{command:?} {report}");
        assert_eq!(report.matches("ignores go.work").count(), 1, "{report}");
        assert!(
            report.contains("No dependency changes were planned"),
            "{report}"
        );
        assert!(report.contains("replace"), "{report}");
        assert!(report.contains("publish the sibling"), "{report}");
        assert!(report.contains("example.com/seedbed"), "{report}");
        assert_eq!(files.map(|path| fixture.read_bytes(path)), before);
    }
    let outdated = fixture.cooldown_json(&["outdated", "--freeze", FREEZE]);
    assert!(outdated.items().is_empty(), "{outdated:#?}");
    assert_eq!(outdated.error_projects(), ["app".to_owned()].into());
}

#[test]
fn a_replace_in_the_module_lets_tidy_find_the_sibling() {
    skip_if_missing!("go");
    let fixture = sibling_workspace();
    let replace = "-replace=example.com/seedbed=../lib";
    fixture
        .run_tool("go", &["-C", "app", "mod", "edit", replace], &[])
        .expect_success();
    fixture
        .run_tool("go", &["-C", "app", "mod", "tidy"], &[])
        .expect_success();

    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE]);
    assert!(check.ok(), "{check:#?}");
    assert_eq!(check.summary_checked(), 1);
    let upgraded = fixture.cooldown_json(&["upgrade", "--freeze", FREEZE]);
    assert!(upgraded.ok(), "{upgraded:#?}");
    let pins = go_mod_pins(&fixture.read_bytes("app/go.mod"));
    assert_eq!(
        pins.get("github.com/google/uuid").map(String::as_str),
        Some("v1.6.0")
    );
    fixture
        .run_tool("go", &["-C", "app", "mod", "tidy", "-diff"], &[])
        .expect_success();
}

/// A preview works on a copy, which also has the directory that a `replace` names (#485).
#[test]
fn a_preview_reads_a_module_that_a_replace_takes_from_a_directory() {
    skip_if_missing!("go");
    let fixture = Fixture::new();
    fixture.write("lib/go.mod", "module example.com/lib\n\ngo 1.21\n");
    fixture.write("lib/lib.go", "package lib\n");
    assert_preview_agrees_with_upgrade(&fixture);
}

/// The `replace` can name a link to the directory (#503).
#[cfg(unix)]
#[test]
fn a_preview_reads_a_module_that_a_replace_takes_from_a_link() {
    skip_if_missing!("go");
    let fixture = Fixture::new();
    fixture.write("modules/lib/go.mod", "module example.com/lib\n\ngo 1.21\n");
    fixture.write("modules/lib/lib.go", "package lib\n");
    std::os::unix::fs::symlink("modules/lib", fixture.root().join("lib")).expect("link the module");
    assert_preview_agrees_with_upgrade(&fixture);
}

/// Asserts that a preview of `app`, which takes a module from `../lib`, finds the target that
/// `upgrade` lands.
fn assert_preview_agrees_with_upgrade(fixture: &Fixture) {
    fixture.write(
        "app/go.mod",
        indoc! {"
            module example.com/app

            go 1.21

            require (
                example.com/lib v0.0.0
                github.com/spf13/pflag v1.0.5
            )

            replace example.com/lib => ../lib
        "},
    );
    fixture.write(
        "app/app.go",
        indoc! {r#"
            package app

            import (
                _ "example.com/lib"
                _ "github.com/spf13/pflag"
            )
        "#},
    );
    fixture
        .run_tool("go", &["-C", "app", "mod", "tidy"], &[])
        .expect_success();

    let freeze = ["--freeze", "2025-02-01T00:00:00Z"];
    let before = fixture.read_bytes("app/go.mod");
    let outdated = fixture.cooldown_json(&[&["outdated"][..], &freeze].concat());
    assert_eq!(outdated.summary_errors(), 0, "{outdated:#?}");
    let row = outdated.first_item();
    let target = row.as_ref().and_then(|row| row["adoptableTarget"].as_str());
    assert_eq!(target, Some("v1.0.6"), "{outdated:#?}");
    let preview = fixture.cooldown_json(&[&["upgrade", "--dry-run"][..], &freeze].concat());
    assert!(preview.ok(), "{preview:#?}");
    assert_eq!(preview.summary_applied(), 1, "{preview:#?}");
    assert_eq!(fixture.read_bytes("app/go.mod"), before);

    let upgraded = fixture.cooldown_json(&[&["upgrade"][..], &freeze].concat());
    assert!(upgraded.ok(), "{upgraded:#?}");
    let pins = go_mod_pins(&fixture.read_bytes("app/go.mod"));
    let landed = pins.get("github.com/spf13/pflag").map(String::as_str);
    assert_eq!(landed, Some("v1.0.6"));
}

/// `go get` cannot move a module that a `replace` puts in place of another one, whichever file has
/// the rule. So `upgrade` leaves it there and names the `replace` (#505).
/// uuid v1.5.0 is of 2023-12-12, and v1.6.0 of 2024-01-23.
#[test]
fn an_upgrade_leaves_a_module_that_a_replace_pins() {
    skip_if_missing!("go");
    let rule = "\nreplace github.com/satori/go.uuid => github.com/google/uuid v1.5.0\n";
    for file in ["app/go.mod", "go.work"] {
        let fixture = Fixture::new();
        fixture.write("go.work", "go 1.21\n\nuse ./app\n");
        let requires = "require github.com/satori/go.uuid v1.2.0";
        let manifest = format!("module example.com/app\n\ngo 1.21\n\n{requires}\n");
        fixture.write("app/go.mod", &manifest);
        let import = "package app\n\nimport _ \"github.com/satori/go.uuid\"\n";
        fixture.write("app/app.go", import);
        let text = String::from_utf8(fixture.read_bytes(file)).expect("a UTF-8 file");
        fixture.write(file, &format!("{text}{rule}"));
        // `go mod tidy` ignores the `go.work`, and the build needs the checksum of the replacement.
        for command in ["tidy", "download"] {
            fixture
                .run_tool("go", &["-C", "app", "mod", command], &[])
                .expect_success();
        }
        let before = fixture.read_bytes("app/go.mod");

        let freeze = ["--freeze", "2024-03-01T00:00:00Z"];
        let outdated = fixture.cooldown_json(&[&["outdated"][..], &freeze].concat());
        let row = outdated.first_item().expect("a row");
        assert_eq!(row["name"], "github.com/google/uuid", "{outdated:#?}");
        assert_eq!(row["status"], "held", "{outdated:#?}");
        // The project itself holds the version, which is no failure.
        let held = fixture.cooldown_json(&[&["upgrade", "--strict"][..], &freeze].concat());
        assert!(held.ok(), "{held:#?}");
        let row = held.first_item().expect("a row");
        let message = "pinned to exactly v1.5.0 in a `replace`; raise the pin to adopt v1.6.0";
        assert_eq!(row["skipped"]["message"], message, "{held:#?}");
        assert_eq!(fixture.read_bytes("app/go.mod"), before);
    }
}

/// An `upgrade` in a workspace picks among the versions `go` lists there, not all the proxy has.
/// compress v1.18.1 is retracted, and the sibling `lib` excludes v1.18.0 for the whole workspace
/// (#473), and in the other cases the required version as well, so the workspace's list lacks it.
/// A replacement of that version alone still leaves the next one to choose.
#[test]
fn upgrade_in_a_workspace_picks_a_version_go_lists() {
    skip_if_missing!("go");
    let compress = "github.com/klauspost/compress";
    let exclude = format!("exclude {compress} v1.17.10\n");
    let replace = format!("\nreplace {compress} v1.17.10 => {compress} v1.17.9\n");
    for (excluded, replaced) in [("", ""), (&*exclude, ""), (&*exclude, &*replace)] {
        let fixture = Fixture::new();
        fixture.write("go.work", "go 1.21\n\nuse (\n\t./app\n\t./lib\n)\n");
        write_excluding_workspace(&fixture, excluded);
        let own = String::from_utf8(fixture.read_bytes("app/go.mod")).expect("UTF-8 go.mod");
        fixture.write("app/go.mod", &format!("{own}{replaced}"));
        assert_upgrade_and_preview_skip_the_excluded_version(&fixture, "go.work", &[]);
    }
}

/// A preview is in the workspace of the module also if the `go.work` names the module by its absolute
/// path, or `GOWORK` names a workspace that is not above the module (#502).
#[test]
fn a_preview_stays_in_the_workspace_that_names_the_module() {
    skip_if_missing!("go");
    let fixture = Fixture::new();
    write_workspace_with_absolute_module(&fixture);
    assert_upgrade_and_preview_skip_the_excluded_version(&fixture, "go.work", &[]);

    let fixture = Fixture::new();
    let file = "teams/go.work";
    fixture.write(file, "go 1.21\n\nuse (\n\t../app\n\t../lib\n)\n");
    write_excluding_workspace(&fixture, "");
    let named = canonical_root(&fixture).join(file).display().to_string();
    assert_upgrade_and_preview_skip_the_excluded_version(&fixture, file, &[("GOWORK", &named)]);
}

/// The workspace can lead to the module through a link.
#[cfg(unix)]
#[test]
fn a_preview_stays_in_a_workspace_that_links_to_the_module() {
    skip_if_missing!("go");
    let fixture = Fixture::new();
    fixture.write("go.work", "go 1.21\n\nuse (\n\tactive\n\t./lib\n)\n");
    std::os::unix::fs::symlink("app", fixture.root().join("active")).expect("link the module");
    write_excluding_workspace(&fixture, "");
    assert_upgrade_and_preview_skip_the_excluded_version(&fixture, "go.work", &[]);
}

/// The copy of a file that nobody may write is as read-only, and `go work edit` does not say when it
/// cannot write.
#[cfg(unix)]
#[test]
fn a_preview_replaces_its_copy_of_a_read_only_workspace_file() {
    use std::os::unix::fs::PermissionsExt as _;

    skip_if_missing!("go");
    let fixture = Fixture::new();
    write_workspace_with_absolute_module(&fixture);
    let file = fixture.root().join("go.work");
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o444)).expect("a mode");
    assert_upgrade_and_preview_skip_the_excluded_version(&fixture, "go.work", &[]);
}

/// The temporary directory of macOS is behind a link, and that of Windows can have a short name.
fn canonical_root(fixture: &Fixture) -> std::path::PathBuf {
    dunce::canonicalize(fixture.root()).expect("the fixture's root")
}

fn write_workspace_with_absolute_module(fixture: &Fixture) {
    fixture.write("go.work", "go 1.21\n\nuse ./lib\n");
    let own = format!("-use={}", canonical_root(fixture).join("app").display());
    fixture
        .run_tool("go", &["work", "edit", &own, "go.work"], &[])
        .expect_success();
    write_excluding_workspace(fixture, "");
}

/// Writes `app`, which requires compress v1.17.10, and `lib`, which excludes v1.18.0 of it and has the
/// further lines `excluded`.
fn write_excluding_workspace(fixture: &Fixture, excluded: &str) {
    let compress = "github.com/klauspost/compress";
    write_module(fixture, "app", compress, "v1.17.10");
    fixture.write(
        "lib/go.mod",
        &formatdoc! {"
            module example.com/lib

            go 1.21

            exclude {compress} v1.18.0
            {excluded}"
        },
    );
    fixture.write("lib/lib.go", "package lib\n");
}

/// v1.17.11 is of 2024-10-08, v1.18.1 of 2025-10-02, and v1.18.2 of 2025-12-01.
/// A preview has the workspace in its copy and names the same version (#485). It leaves the original
/// `workspace` file alone.
fn assert_upgrade_and_preview_skip_the_excluded_version(
    fixture: &Fixture,
    workspace: &str,
    envs: &[(&str, &str)],
) {
    let before = fixture.read_bytes(workspace);
    let upgrade = ["upgrade", "--freeze", "2025-11-20T00:00:00Z"];
    let preview = fixture.cooldown_json_env(&[&upgrade[..], &["--dry-run"]].concat(), envs);
    assert_eq!(fixture.read_bytes(workspace), before);
    let upgraded = fixture.cooldown_json_env(&upgrade, envs);

    assert!(preview.ok(), "{preview:#?}");
    assert_eq!(preview.summary_applied(), 1, "{preview:#?}");
    let first = preview.first_item();
    let target = first.as_ref().and_then(|item| item["to"].as_str());
    assert_eq!(target, Some("v1.17.11"), "{preview:#?}");
    assert!(upgraded.ok(), "{upgraded:#?}");
    let pins = go_mod_pins(&fixture.read_bytes("app/go.mod"));
    let landed = pins.get("github.com/klauspost/compress");
    assert_eq!(landed.map(String::as_str), Some("v1.17.11"));
}

/// `fix` rolls a dependency back that only the project's own `go.mod` requires, past the older
/// version that is too young as well (#475).
/// uuid v1.6.0 is of 2024-01-23, v1.5.0 of 2023-12-12, and v1.4.0 of 2023-10-26.
#[test]
fn fix_rolls_back_a_dependency_no_other_module_requires() {
    skip_if_missing!("go");
    let fixture = Fixture::new();
    fixture.write(
        "go.mod",
        indoc! {"
            module example.com/app

            go 1.21

            require github.com/google/uuid v1.6.0
        "},
    );
    fixture.write(
        "app.go",
        indoc! {r#"
            package app

            import _ "github.com/google/uuid"
        "#},
    );
    fixture
        .run_tool("go", &["mod", "tidy"], &[])
        .expect_success();

    let fixed = fixture.cooldown_json(&["fix", "--freeze", "2023-12-01T00:00:00Z"]);

    assert!(fixed.ok(), "{fixed:#?}");
    assert_eq!(fixed.warnings_of_kind("held").len(), 0, "{fixed:#?}");
    let pins = go_mod_pins(&fixture.read_bytes("go.mod"));
    let landed = pins.get("github.com/google/uuid");
    assert_eq!(landed.map(String::as_str), Some("v1.4.0"));
}

/// `fix` rolls back what a workspace module requires, although the build has a newer version for the
/// sibling's testify: `go get` changes the module's own `go.mod` alone (#476).
/// objx v0.5.1 is of 2023-08-08, and v0.5.2 and testify v1.9.0, which requires it, of 2024-02-29.
#[test]
fn fix_is_not_held_by_what_a_sibling_depends_on() {
    skip_if_missing!("go");
    let fixture = Fixture::new();
    fixture.write("go.work", "go 1.21\n\nuse (\n\t./app\n\t./lib\n)\n");
    write_module(&fixture, "app", "github.com/stretchr/objx", "v0.5.1");
    fixture.write(
        "lib/go.mod",
        indoc! {"
            module example.com/lib

            go 1.21

            require github.com/stretchr/testify v1.9.0
        "},
    );
    fixture.write(
        "lib/lib.go",
        indoc! {r#"
            package lib

            import _ "github.com/stretchr/testify/assert"
        "#},
    );
    fixture
        .run_tool("go", &["-C", "lib", "mod", "tidy"], &[("GOWORK", "off")])
        .expect_success();

    let freeze = ["--freeze", "2023-08-01T00:00:00Z"];
    let fixed = fixture.cooldown_json(&[&["fix"][..], &freeze].concat());

    assert!(fixed.ok(), "{fixed:#?}");
    let pins = go_mod_pins(&fixture.read_bytes("app/go.mod"));
    let landed = pins.get("github.com/stretchr/objx");
    assert_eq!(landed.map(String::as_str), Some("v0.5.0"));
    let checked = fixture.cooldown_json(&[&["check"][..], &freeze].concat());
    assert!(checked.ok(), "{checked:#?}");
}

/// A held upgrade of a workspace module leaves the workspace's `go.work` as it found it.
/// The trial's `go get` raises `go.work` to the Go the candidates need before the commit-pin
/// check refuses them, so the rollback must restore `go.work` along with the module's `go.mod`.
#[test]
fn a_held_upgrade_restores_the_workspace_go_work() {
    skip_if_missing!("go");

    // Control: the held targets' native `go get` does raise this workspace's `go` directive, so
    // an unchanged `go.work` below proves a rollback rather than a trial that never touched it.
    let control = workspace_commit_pin_fixture();
    control
        .run_tool(
            "go",
            &[
                "-C",
                "app",
                "get",
                "sigs.k8s.io/kustomize/api@v0.21.2",
                "sigs.k8s.io/kustomize/kyaml@v0.21.2",
            ],
            &[("GOFLAGS", "")],
        )
        .expect_success();
    assert_ne!(
        control.read_bytes("go.work"),
        COMMIT_PIN_GO_WORK.as_bytes(),
        "native go get raises the workspace's go directive"
    );

    let fixture = workspace_commit_pin_fixture();
    let go_mod_before = fixture.read_bytes("app/go.mod");

    let report = upgrade_kustomize(&fixture, &[]);

    assert_commit_pin_held(&fixture, &report, "app/go.mod", &go_mod_before);
    assert_eq!(
        String::from_utf8_lossy(&fixture.read_bytes("go.work")),
        COMMIT_PIN_GO_WORK,
        "the rolled-back trial leaves go.work unchanged"
    );
}

/// The same proxy chain serves both runs so the cached answers have the same keys.
/// Its first proxy drops every connection and counts even attempts that fall through.
#[test]
fn offline_go_reads_reuse_the_online_preview() {
    skip_if_missing!("go");
    let fixture = Fixture::new();
    write_module(&fixture, "briar", "github.com/spf13/pflag", "v1.0.5");
    write_module(&fixture, "rush", "github.com/google/uuid", "v1.5.0");
    let sum = fixture.read_bytes("briar/go.sum");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let proxy = format!(
        "http://{}|https://proxy.golang.org",
        listener.local_addr().unwrap()
    );
    let cache = tempfile::tempdir().unwrap();
    let env = [
        ("GOPROXY", proxy.as_str()),
        ("XDG_CACHE_HOME", cache.path().to_str().unwrap()),
        ("COOLDOWN_RETRY_FOR", "0s"),
    ];
    let run = |args: &[&str]| {
        std::thread::scope(|scope| {
            let process = scope.spawn(|| fixture.cooldown_json_env(args, &env));
            let mut attempts = 0;
            while !process.is_finished() {
                match listener.accept() {
                    Ok(_) => attempts += 1,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(err) => panic!("proxy: {err}"),
                }
            }
            let report = process.join().unwrap();
            assert_eq!(
                attempts == 0,
                args.contains(&"--offline"),
                "{args:?}: {attempts}"
            );
            assert!(report.ok(), "{report:#?}");
            assert_eq!(report.summary_errors(), 0, "{report:#?}");
            report
        })
    };
    let online = run(&["outdated", "--freeze", "2025-02-01T00:00:00Z", "--all"]);
    let offline = run(&[
        "outdated",
        "--freeze",
        "2025-02-01T00:00:00Z",
        "--all",
        "--offline",
    ]);
    assert_eq!(online.items().len(), 2);
    // When the second proxy has no listing, the first proxy's failure leaves a gap.
    let warnings = online.warnings_of_kind("transient");
    assert_eq!(warnings.len(), 2, "{online:#?}");
    for module in ["github.com/google/uuid", "github.com/spf13/pflag"] {
        assert!(
            warnings.iter().any(|warning| {
                warning.package.as_deref() == Some(module)
                    && warning.message.contains(&format!("{module}/v"))
            }),
            "{warnings:?}"
        );
    }
    let warnings = offline.warnings_of_kind("transient");
    assert_eq!(warnings.len(), 1, "{offline:#?}");
    assert!(warnings[0].package.is_none());
    assert!(warnings[0].message.contains("--offline"));
    // The ages grow between the two runs, and so does the window, which `--freeze` counts from now.
    let ageless = |report: &support::Envelope| {
        let mut items = report.items().to_vec();
        for item in &mut items {
            let _ = item["candidateAgeDays"].take();
            let _ = item["latest"]["ageDays"].take();
            let _ = item["window"]["minAgeDays"].take();
        }
        items
    };
    assert_eq!(ageless(&offline), ageless(&online));
    let checked = run(&["check", "--offline", "--freeze", "2025-02-01T00:00:00Z"]);
    assert_eq!(checked.summary_checked(), 2);
    assert_eq!(fixture.read_bytes("briar/go.sum"), sum);
}
