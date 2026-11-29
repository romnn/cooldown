//! Real-`swift` convergence tests: cooldown's `check` against the lock-currency verdict of the
//! Swift package manager itself, on a `Package.resolved` it wrote.
//!
//! They run where CI's runner images ship a Swift toolchain, Linux and macOS; the Windows image has
//! none.
#![cfg(not(windows))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration-test code; a failing assertion or missing fixture SHOULD panic (clippy.toml allows unwrap/expect/panic in tests)"
)]

mod support;

use indoc::{formatdoc, indoc};
use support::{Fixture, project_files};

/// The cutoff the tests evaluate under.
const FREEZE: &str = "2026-01-01T00:00:00Z";

/// A package depending on `swift-argument-parser` from `version`.
fn package_swift(version: &str) -> String {
    formatdoc! {r#"
        // swift-tools-version:5.9
        import PackageDescription
        let package = Package(
          name: "Demo",
          dependencies: [
            .package(url: "https://github.com/apple/swift-argument-parser", from: "{version}")
          ],
          targets: [
            .target(
              name: "Demo",
              dependencies: [.product(name: "ArgumentParser", package: "swift-argument-parser")]
            )
          ]
        )
    "#}
}

/// A package whose `Package.resolved` the real `swift package resolve` wrote, with the checkout
/// it leaves in `.build/` removed, as a fresh clone has it.
fn fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write("Package.swift", &package_swift("1.3.0"));
    fixture.write("Sources/Demo/Demo.swift", "public func demo() {}\n");
    fixture
        .run_tool("swift", &["package", "resolve"], &[])
        .expect_success();
    std::fs::remove_dir_all(fixture.root().join(".build")).expect("remove .build");
    fixture
}

/// `check` proves a `Package.resolved` Swift wrote current with Swift's own
/// `resolve --force-resolved-versions`, and writes nothing into the package.
#[test]
fn check_proves_package_resolved_current_without_writing_the_project() {
    skip_if_missing!("swift");
    let fixture = fixture();
    let before = project_files(fixture.root());

    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE]);

    // Release history comes from GitHub, which may refuse an unauthenticated runner, so only the
    // lock's own verdict is asserted.
    let kinds = check.error_kinds();
    assert!(
        !kinds.contains("lock_unknown") && !kinds.contains("stale_lock"),
        "{check:#?}"
    );
    assert_eq!(check.summary_checked(), 1, "{check:#?}");
    assert_eq!(project_files(fixture.root()), before);
}

/// A requirement the pins no longer satisfy is Swift's own stale verdict, which
/// `--allow-stale-lock` waives, and the check still writes nothing.
#[test]
fn check_reports_pins_the_manifest_outgrew_as_stale() {
    skip_if_missing!("swift");
    let fixture = fixture();
    fixture.write("Package.swift", &package_swift("99.0.0"));
    let before = project_files(fixture.root());

    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE]);
    let waived = fixture.cooldown_json(&["check", "--freeze", FREEZE, "--allow-stale-lock"]);

    assert!(check.error_kinds().contains("stale_lock"), "{check:#?}");
    assert!(!check.error_kinds().contains("lock_unknown"), "{check:#?}");
    assert!(waived.warning_kinds().contains("stale_lock"), "{waived:#?}");
    assert!(!waived.error_kinds().contains("stale_lock"), "{waived:#?}");
    assert_eq!(project_files(fixture.root()), before);
}

/// A pin the manifest no longer reaches, which Swift's forced resolve leaves in place and cooldown
/// would still evaluate, leaves the pins unjudged: `lock_unknown`, which `--allow-stale-lock` does
/// not waive.
#[test]
fn check_leaves_a_pin_the_package_no_longer_reaches_unknown() {
    skip_if_missing!("swift");
    let fixture = fixture();
    fixture.write(
        "Package.swift",
        indoc! {r#"
            // swift-tools-version:5.9
            import PackageDescription
            let package = Package(name: "Demo", targets: [.target(name: "Demo")])
        "#},
    );

    let check = fixture.cooldown_json(&["check", "--freeze", FREEZE, "--allow-stale-lock"]);

    assert!(check.error_kinds().contains("lock_unknown"), "{check:#?}");
}
