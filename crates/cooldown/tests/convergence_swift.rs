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

/// A cutoff at which 1.3.1 has cooled down, and 1.4.0 is not out yet.
const MATURED: &str = "2024-05-01T00:00:00Z";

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
/// A local package can have the name of the pinned one.
#[test]
fn check_leaves_a_pin_the_package_no_longer_reaches_unknown() {
    skip_if_missing!("swift");
    let fixture = fixture();
    let local = "swift-argument-parser";
    let manifest = format!("{local}/Package.swift");
    fixture.write(&manifest, &package_without_pins(local, ""));
    fixture.write(&format!("{local}/Sources/{local}/Local.swift"), "\n");
    for dependency in [String::new(), format!(r#".package(path: "{local}")"#)] {
        fixture.write("Package.swift", &package_without_pins("Demo", &dependency));

        let check = fixture.cooldown_json(&["check", "--freeze", FREEZE, "--allow-stale-lock"]);

        assert!(check.error_kinds().contains("lock_unknown"), "{check:#?}");
        let reason = "which the package no longer reaches";
        assert!(format!("{check:?}").contains(reason), "{check:#?}");
    }
}

/// The manifest of the package `name`, which has at most a local `dependency`.
fn package_without_pins(name: &str, dependency: &str) -> String {
    formatdoc! {r#"
        // swift-tools-version:5.9
        import PackageDescription
        let package = Package(
          name: "{name}",
          products: [.library(name: "{name}", targets: ["{name}"])],
          dependencies: [{dependency}],
          targets: [.target(name: "{name}")]
        )
    "#}
}

/// Swift removes the lock when the last package goes.
#[test]
fn an_update_of_a_package_that_is_no_longer_needed_is_skipped() {
    skip_if_missing!("swift");
    let fixture = pinned_at("1.3.0");
    fixture.write("Package.swift", &package_without_pins("Demo", ""));
    let cache_home = release_cache();
    let cache_home = cache_home.path().to_str().expect("UTF-8 cache path");

    let args = ["upgrade", "--dry-run", "--freeze", MATURED];
    let preview = fixture.cooldown_json_env(&args, &[("XDG_CACHE_HOME", cache_home)]);

    assert_eq!(preview.summary_skipped(), 1, "{preview:#?}");
    assert_eq!(preview.summary_errors(), 0, "{preview:#?}");
}

/// A package whose requirement allows any 1.x release and whose `Package.resolved` pins
/// `swift-argument-parser` at `version`.
fn pinned_at(version: &str) -> Fixture {
    let fixture = package(r#"from: "1.3.0""#);
    let args = ["package", "resolve"];
    fixture.run_tool("swift", &args, &[]).expect_success();
    let args = [
        "package",
        "resolve",
        "swift-argument-parser",
        "--version",
        version,
    ];
    fixture.run_tool("swift", &args, &[]).expect_success();
    fixture
}

/// A cache directory that already holds the release dates of `swift-argument-parser`.
///
/// The runner's shared unauthenticated GitHub API quota can be exhausted even while Swift can fetch
/// the repository.
fn release_cache() -> tempfile::TempDir {
    let cache_home = tempfile::tempdir().expect("private release cache");
    write_entry(
        &cache_home.path().join("cooldown"),
        "https://api.github.com/repos/apple/swift-argument-parser/releases?per_page=100#joined-pages",
        &CacheEntry {
            fetched_at: jiff::Timestamp::now().to_string(),
            etag: None,
            status: 200,
            body: indoc! {r#"
                {"complete":true,"items":[
                  {"tag_name":"1.4.0","published_at":"2024-05-21T22:53:56Z"},
                  {"tag_name":"1.3.1","published_at":"2024-03-16T18:23:19Z"},
                  {"tag_name":"1.3.0","published_at":"2023-12-07T05:27:53Z"}
                ]}
            "#}
            .to_owned(),
            request_body: None,
            last_modified: None,
        },
    )
    .expect("seed the GitHub release dates");
    cache_home
}

/// Runs `command` under the cutoff `freeze`, asserts that it moves the pin `from` one version `to` another in a
/// lock Swift accepts, and that a second run changes nothing.
fn assert_moves(command: &str, freeze: &str, from: &str, to: &str) {
    let fixture = pinned_at(from);
    let manifest = fixture.read_bytes("Package.swift");
    let cache_home = release_cache();
    let cache_home = cache_home.path().to_str().expect("UTF-8 cache path");
    let env = [("XDG_CACHE_HOME", cache_home)];
    let args = [command, "--freeze", freeze];

    // A preview never has the checkouts of the project, and neither has a fresh clone (#547).
    let pins = fixture.read_bytes("Package.resolved");
    let preview = fixture.cooldown_json_env(&[&args[..], &["--dry-run"]].concat(), &env);
    let change = preview
        .applied_change_for("apple/swift-argument-parser")
        .expect("a dry run moves the pin");
    assert_eq!((change.from.as_str(), change.to.as_str()), (from, to));
    assert_eq!(fixture.read_bytes("Package.resolved"), pins);
    std::fs::remove_dir_all(fixture.root().join(".build")).expect("the checkouts of the setup");

    let moved = fixture.cooldown_json_env(&args, &env);

    assert!(moved.ok(), "{moved:#?}");
    assert_eq!(moved.lock_status(), Some("current"));
    let change = moved
        .applied_change_for("apple/swift-argument-parser")
        .expect("cooldown moves the pin");
    assert_eq!((change.from.as_str(), change.to.as_str()), (from, to));
    let landed = fixture.read_bytes("Package.resolved");
    let lock: serde_json::Value = serde_json::from_slice(&landed).expect("SwiftPM lockfile");
    let pinned = lock.pointer("/pins/0/state/version");
    assert_eq!(pinned.and_then(serde_json::Value::as_str), Some(to));

    let force = ["package", "resolve", "--force-resolved-versions"];
    fixture.run_tool("swift", &force, &[]).expect_success();
    assert_eq!(fixture.read_bytes("Package.resolved"), landed);

    let again = fixture.cooldown_json_env(&args, &env);
    assert!(again.ok(), "{again:#?}");
    assert_eq!(again.summary_applied(), 0, "{again:#?}");
    assert_eq!(fixture.read_bytes("Package.resolved"), landed);
    assert_eq!(fixture.read_bytes("Package.swift"), manifest);
}

/// `Package.swift` allows releases newer than the matured one, which Swift would pick on its own
/// (#401).
#[test]
fn upgrade_lands_the_matured_release_below_the_newest_one() {
    skip_if_missing!("swift");
    assert_moves("upgrade", MATURED, "1.3.0", "1.3.1");
}

/// A preview works in a build folder of its own (#550).
#[test]
fn a_preview_leaves_the_build_folder_that_a_variable_names_alone() {
    skip_if_missing!("swift");
    let fixture = pinned_at("1.3.0");
    let folder = tempfile::tempdir().expect("build folder");
    let cache_home = release_cache();
    let env = [
        ("SWIFTPM_BUILD_DIR", folder.path()),
        ("XDG_CACHE_HOME", cache_home.path()),
    ]
    .map(|(name, path)| (name, path.to_str().expect("UTF-8 path")));
    let resolve = ["package", "resolve"];
    fixture.run_tool("swift", &resolve, &env).expect_success();
    let before = project_files(folder.path());

    let args = ["upgrade", "--dry-run", "--freeze", MATURED];
    let preview = fixture.cooldown_json_env(&args, &env);

    assert_eq!(preview.summary_applied(), 1, "{preview:#?}");
    assert!(project_files(folder.path()) == before, "the folder changed");
}

/// Only the mirror can be reached, and Swift knows the package by the name of the mirror (#551).
#[test]
fn an_update_comes_from_the_mirror_of_the_package() {
    skip_if_missing!("swift");
    let original = "https://github.com/apple/swift-argument-parser";
    let mirror = "https://mirror.invalid/parser";
    let git = tempfile::tempdir().expect("git configuration");
    let config = git.path().join("config");
    let rules = formatdoc! {r#"
        [url "{original}"]
          insteadOf = {mirror}
        [url "https://blocked.invalid/"]
          insteadOf = {original}
    "#};
    std::fs::write(&config, rules).expect("write the git configuration");
    let cache_home = release_cache();
    let env = [
        ("GIT_CONFIG_GLOBAL", config.as_path()),
        ("XDG_CACHE_HOME", cache_home.path()),
    ]
    .map(|(name, path)| (name, path.to_str().expect("UTF-8 path")));
    let fixture = package(r#"from: "1.3.0""#);
    for args in [
        &[
            "config",
            "set-mirror",
            "--original",
            original,
            "--mirror",
            mirror,
        ][..],
        &["resolve"],
        &["resolve", "parser", "--version", "1.3.0"],
    ] {
        let args = [&["package"], args].concat();
        fixture.run_tool("swift", &args, &env).expect_success();
    }

    for run in [&["upgrade", "--dry-run"][..], &["upgrade"]] {
        let args = [run, &["--freeze", MATURED]].concat();
        let moved = fixture.cooldown_json_env(&args, &env);
        let change = moved.applied_change_for("apple/swift-argument-parser");
        let change = change.expect("the update from the mirror");
        assert_eq!((&*change.from, &*change.to), ("1.3.0", "1.3.1"));
        assert!(moved.ok(), "{moved:#?}");
    }
    let check = fixture.cooldown_json_env(&["check", "--freeze", MATURED], &env);
    assert!(check.ok(), "{check:#?}");
    assert_eq!(check.summary_checked(), 1, "{check:#?}");
}

/// 1.3.1 was released after this cutoff.
#[test]
fn fix_rolls_a_pin_that_is_too_young_back() {
    skip_if_missing!("swift");
    assert_moves("fix", "2024-03-01T00:00:00Z", "1.3.1", "1.3.0");
}
