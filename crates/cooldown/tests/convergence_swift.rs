//! Real-`swift` convergence tests for lock currency and upgrades on a `Package.resolved` written
//! by `SwiftPM`.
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

use cooldown_registry::{CacheEntry, cache::write_entry};
use indoc::{formatdoc, indoc};
use support::{Fixture, project_files};

/// The cutoff the tests evaluate under.
const FREEZE: &str = "2026-01-01T00:00:00Z";

/// A package depending on `swift-argument-parser` with the given `SwiftPM` requirement.
fn package_swift(requirement: &str) -> String {
    formatdoc! {r#"
        // swift-tools-version:5.9
        import PackageDescription
        let package = Package(
          name: "Demo",
          dependencies: [
            .package(url: "https://github.com/apple/swift-argument-parser", {requirement})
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

fn package(requirement: &str) -> Fixture {
    let fixture = Fixture::new();
    fixture.write("Package.swift", &package_swift(requirement));
    fixture.write("Sources/Demo/Demo.swift", "public func demo() {}\n");
    fixture
}

/// A package whose `Package.resolved` the real `swift package resolve` wrote, with the checkout
/// it leaves in `.build/` removed, as a fresh clone has it.
fn fixture() -> Fixture {
    let fixture = package(r#"from: "1.3.0""#);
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
    fixture.write("Package.swift", &package_swift(r#"from: "99.0.0""#));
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

#[test]
fn upgrade_lands_a_matured_pin_that_swift_accepts_and_keeps() {
    skip_if_missing!("swift");
    // Both 1.3 releases had matured by this cutoff. The upper bound keeps Swift's own update
    // within that release line even as later releases appear.
    let fixture = package(r#""1.3.0"..<"1.4.0""#);
    let manifest = fixture.read_bytes("Package.swift");
    fixture
        .run_tool("swift", &["package", "resolve"], &[])
        .expect_success();
    fixture
        .run_tool(
            "swift",
            &[
                "package",
                "resolve",
                "swift-argument-parser",
                "--version",
                "1.3.0",
            ],
            &[],
        )
        .expect_success();

    let args = ["upgrade", "--freeze", "2024-05-01T00:00:00Z"];
    let cache_home = tempfile::tempdir().expect("private release cache");
    // Replay the release dates around the cutoff through cooldown's cache. The runner's shared
    // unauthenticated GitHub API quota can be exhausted even while Swift can fetch the repository.
    write_entry(
        &cache_home.path().join("cooldown"),
        "https://api.github.com/repos/apple/swift-argument-parser/releases?per_page=100",
        &CacheEntry {
            fetched_at: jiff::Timestamp::now().to_string(),
            etag: None,
            status: 200,
            body: indoc! {r#"
                [
                  {"tag_name":"1.4.0","published_at":"2024-05-21T22:53:56Z"},
                  {"tag_name":"1.3.1","published_at":"2024-03-16T18:23:19Z"},
                  {"tag_name":"1.3.0","published_at":"2023-12-07T05:27:53Z"}
                ]
            "#}
            .to_owned(),
            request_body: None,
            last_modified: None,
        },
    )
    .expect("seed the GitHub release dates");
    let env = [(
        "XDG_CACHE_HOME",
        cache_home.path().to_str().expect("UTF-8 cache path"),
    )];
    let upgraded = fixture.cooldown_json_env(&args, &env);

    assert!(upgraded.ok(), "{upgraded:#?}");
    assert_eq!(upgraded.lock_status(), Some("current"));
    let change = upgraded
        .applied_change_for("apple/swift-argument-parser")
        .expect("cooldown applies the matured patch");
    assert_eq!(change.from, "1.3.0");
    assert_eq!(change.to, "1.3.1");
    let landed = fixture.read_bytes("Package.resolved");
    let lock: serde_json::Value = serde_json::from_slice(&landed).expect("SwiftPM lockfile");
    assert_eq!(lock["pins"][0]["state"]["version"], change.to);

    fixture
        .run_tool(
            "swift",
            &["package", "resolve", "--force-resolved-versions"],
            &[],
        )
        .expect_success();
    assert_eq!(fixture.read_bytes("Package.resolved"), landed);

    let again = fixture.cooldown_json_env(&args, &env);
    assert!(again.ok(), "{again:#?}");
    assert_eq!(again.summary_applied(), 0, "{again:#?}");
    assert_eq!(fixture.read_bytes("Package.resolved"), landed);
    assert_eq!(fixture.read_bytes("Package.swift"), manifest);
}
