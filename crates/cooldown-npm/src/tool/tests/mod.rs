mod berry_attribution;
mod npm_attribution;
mod pnpm_advance;
#[cfg(unix)]
mod pnpm_verify;
#[cfg(unix)]
mod whole_graph;
mod yarn_attribution;

use super::*;
use crate::lock::{Bun, Npm, Pnpm, Yarn};
use camino::Utf8PathBuf;
use color_eyre::eyre;
use indoc::{formatdoc, indoc};

#[test]
fn advisory_ecosystem_matches_osv() {
    let cache = tempfile::tempdir().expect("cache");
    let http =
        SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default()).expect("http");
    for ecosystem in [
        NpmTool::<Npm>::from_http(http.clone())
            .capabilities()
            .advisory_ecosystem,
        NpmTool::<Pnpm>::from_http(http.clone())
            .capabilities()
            .advisory_ecosystem,
        NpmTool::<Yarn>::from_http(http.clone())
            .capabilities()
            .advisory_ecosystem,
        NpmTool::<Bun>::from_http(http)
            .capabilities()
            .advisory_ecosystem,
    ] {
        assert_eq!(ecosystem, Some("npm"));
    }
}

fn raw(version: &str) -> RawRelease {
    RawRelease {
        version: cooldown_core::Version::new(version),
        published_at: None,
        yanked: false,
        artifacts: Vec::new(),
    }
}

/// Only releases ordered strictly above the `latest`-tagged version are marked beyond the tag
/// (the fumadocs-core shape: `17.0.0` above `latest = 16.13.0`).
#[test]
fn build_releases_marks_only_releases_above_the_latest_tag() {
    let releases = build_releases(
        "16.11.4",
        vec![raw("16.11.4"), raw("17.0.0"), raw("16.13.0")],
        Some("16.13.0"),
    );
    let beyond: Vec<&str> = releases
        .iter()
        .filter(|release| release.beyond_latest_tag)
        .map(|release| release.version.as_str())
        .collect();
    assert_eq!(beyond, vec!["17.0.0"]);
}

/// A tag naming a version absent from the release list (a registry inconsistency) fails open:
/// nothing is marked, so no ceiling applies.
/// The same applies when there is no tag.
#[test]
fn unknown_or_absent_latest_tag_marks_nothing() {
    for tag in [Some("99.0.0"), None] {
        let releases = build_releases("1.0.0", vec![raw("1.0.0"), raw("2.0.0")], tag);
        assert!(
            releases.iter().all(|release| !release.beyond_latest_tag),
            "tag {tag:?} must not mark any release"
        );
    }
}

/// A tag at the newest release marks nothing — every release is at or below it.
#[test]
fn tag_at_the_newest_release_marks_nothing() {
    let releases = build_releases(
        "1.0.0",
        vec![raw("1.0.0"), raw("1.1.0"), raw("2.0.0")],
        Some("2.0.0"),
    );
    assert!(releases.iter().all(|release| !release.beyond_latest_tag));
}

/// A prerelease ordered above the tag is marked too — harmless for the prerelease rule (quality
/// already excludes it) but it keeps the marker's meaning uniform: "ordered above the tag".
#[test]
fn prerelease_above_the_tag_is_marked() {
    let releases = build_releases(
        "1.0.0",
        vec![raw("1.0.0"), raw("2.0.0"), raw("3.0.0-rc.1")],
        Some("2.0.0"),
    );
    let beyond: Vec<&str> = releases
        .iter()
        .filter(|release| release.beyond_latest_tag)
        .map(|release| release.version.as_str())
        .collect();
    assert_eq!(beyond, vec!["3.0.0-rc.1"]);
}

#[test]
fn whole_graph_args_pins_each_per_package_target_only_for_pnpm() {
    // pnpm pins each planned candidate to its EXACT per-package target in one joint resolve, so a
    // stricter-windowed package lands at its own (possibly older) target rather than overshooting.
    // The window rides inline as `minimumReleaseAge`, the floor for any fresh transitive the pins
    // drag in.
    // Each exact pin becomes `name@target`.
    // Multi-version candidates stay out of this command before construction because bare
    // `pnpm update <name>` can write an out-of-range lock entry while `--no-save` leaves the
    // manifest unchanged.
    // Importer filters cover both root and member declarations without running the command in
    // unrelated workspace packages.
    let pins = vec![
        ("eslint".to_string(), "9.5.0".to_string()),
        (
            "@typescript-eslint/eslint-plugin".to_string(),
            "8.0.0".to_string(),
        ),
    ];
    let filters = UpdateScope::Members(vec![".".to_string(), "./packages/app".to_string()]);
    let pin_exclusions = [
        "@typescript-eslint/eslint-plugin@8.0.0".to_string(),
        "eslint@9.5.0".to_string(),
    ];
    assert_eq!(
        Pnpm::whole_graph_args(&pins, &filters, Some(20160), &pin_exclusions),
        Some(vec![
            "--filter".to_string(),
            ".".to_string(),
            "--filter".to_string(),
            "./packages/app".to_string(),
            "--fail-if-no-match".to_string(),
            "update".to_string(),
            "eslint@9.5.0".to_string(),
            "@typescript-eslint/eslint-plugin@8.0.0".to_string(),
            "--lockfile-only".to_string(),
            "--no-save".to_string(),
            "--config.minimumReleaseAgeStrict=false".to_string(),
            "--config.minimumReleaseAge=20160".to_string(),
            "--config.minimumReleaseAgeExclude=@typescript-eslint/eslint-plugin@8.0.0".to_string(),
            "--config.minimumReleaseAgeExclude=eslint@9.5.0".to_string(),
        ])
    );
    assert_eq!(
        Pnpm::whole_graph_args(&pins, &UpdateScope::Workspace, None, &[]),
        Some(vec![
            "update".to_string(),
            "--recursive".to_string(),
            "eslint@9.5.0".to_string(),
            "@typescript-eslint/eslint-plugin@8.0.0".to_string(),
            "--lockfile-only".to_string(),
            "--no-save".to_string(),
            "--config.minimumReleaseAgeStrict=false".to_string(),
        ])
    );
    // A project without a workspace updates only itself, since a recursive or filtered command
    // would record nested projects as importers.
    assert_eq!(
        Pnpm::whole_graph_args(&pins, &UpdateScope::Project, None, &[]),
        Some(vec![
            "update".to_string(),
            "eslint@9.5.0".to_string(),
            "@typescript-eslint/eslint-plugin@8.0.0".to_string(),
            "--lockfile-only".to_string(),
            "--no-save".to_string(),
            "--config.minimumReleaseAgeStrict=false".to_string(),
        ])
    );
    let exclusions = [
        "eslint@9.4.0".to_string(),
        "@typescript-eslint/*".to_string(),
    ];
    assert_eq!(
        Pnpm::policy_repair_args(Some(20160), &exclusions, true),
        Some(vec![
            "install".to_string(),
            "--lockfile-only".to_string(),
            "--resolution-only".to_string(),
            "--trust-lockfile".to_string(),
            "--no-save".to_string(),
            "--config.minimumReleaseAgeStrict=false".to_string(),
            "--config.minimumReleaseAge=20160".to_string(),
            "--config.minimumReleaseAgeExclude=eslint@9.4.0".to_string(),
            "--config.minimumReleaseAgeExclude=@typescript-eslint/*".to_string(),
        ])
    );
    assert_eq!(
        Pnpm::policy_repair_args(None, &[], false),
        Some(vec![
            "install".to_string(),
            "--lockfile-only".to_string(),
            "--trust-lockfile".to_string(),
            "--no-save".to_string(),
            "--config.minimumReleaseAgeStrict=false".to_string(),
        ])
    );
    assert_eq!(
        Npm::policy_repair_args(Some(20160), &exclusions, true),
        None
    );
    assert_eq!(Pnpm::whole_graph_args(&[], &filters, None, &[]), None);
    // npm/yarn/bun have no joint resolve, so they keep the per-package path.
    assert!(!Npm::supports_whole_graph_resolve());
    assert!(Pnpm::supports_whole_graph_resolve());
    assert_eq!(
        Npm::whole_graph_args(&pins, &filters, Some(20160), &[]),
        None
    );
    assert_eq!(
        crate::lock::Yarn::whole_graph_args(&pins, &filters, None, &[]),
        None
    );
    assert_eq!(
        crate::lock::Bun::whole_graph_args(&[], &filters, None, &[]),
        None
    );
}

/// pnpm reads a lone repeated-list `--config` flag as a string, one pattern per character, so a
/// single exclusion must still reach pnpm as a list on both the joint update and the policy
/// repair.
#[test]
fn a_single_minimum_age_exclusion_is_passed_as_a_list() {
    let single = ["lodash@4.17.21".to_string()];
    let doubled = [
        "--config.minimumReleaseAgeExclude=lodash@4.17.21".to_string(),
        "--config.minimumReleaseAgeExclude=lodash@4.17.21".to_string(),
    ];
    let update = Pnpm::whole_graph_args(
        &[("lodash".to_string(), "4.17.21".to_string())],
        &UpdateScope::Members(vec![".".to_string()]),
        Some(20160),
        &single,
    )
    .unwrap();
    assert!(update.ends_with(&doubled), "{update:?}");
    for resolution_only in [true, false] {
        let repair = Pnpm::policy_repair_args(Some(20160), &single, resolution_only).unwrap();
        assert!(repair.ends_with(&doubled), "{repair:?}");
    }
}

/// The repair keeps the configured rules in order, grants the repair's destinations in each
/// package's first matching rule, and withholds a targeted package's rejected starting pin.
#[test]
fn minimum_age_repair_exclusions_keep_the_configured_order() {
    let plan = Plan {
        changes: vec![change("eslint", "10.7.0", "10.6.0")],
        baseline_violations: vec![
            cooldown_core::BaselineViolation {
                package: PackageId::new(ToolId(NPM), "eslint", None),
                version: Version::new("10.7.0"),
            },
            cooldown_core::BaselineViolation {
                package: PackageId::new(ToolId(NPM), "flatted", None),
                version: Version::new("3.4.3"),
            },
            cooldown_core::BaselineViolation {
                package: PackageId::new(ToolId(NPM), "flatted", None),
                version: Version::new("3.4.2"),
            },
        ],
        ..Plan::default()
    };

    assert_eq!(
        minimum_age_repair_exclusions(
            &plan,
            vec![
                "@typescript-eslint/*".to_string(),
                "nanoid".to_string(),
                "eslint@10.5.0".to_string(),
                "eslint@10.7.0".to_string(),
                "flatted@3.4.1".to_string()
            ],
        ),
        vec![
            "@typescript-eslint/*".to_string(),
            "nanoid".to_string(),
            "eslint@10.5.0||10.6.0".to_string(),
            // Shadowed by the first `eslint` rule, so its rejected pin stays unexempt.
            "eslint@10.7.0".to_string(),
            "flatted@3.4.1||3.4.2||3.4.3".to_string(),
        ]
    );
    let exclusions = minimum_age_repair_exclusions(
        &plan,
        vec!["eslint@10.5.0".to_string(), "eslint@10.7.0".to_string()],
    );
    assert!(crate::exclusions::exempts(&exclusions, "eslint", "10.6.0"));
    assert!(!crate::exclusions::exempts(&exclusions, "eslint", "10.7.0"));
    // An untargeted baseline violation is granted so the starting lock passes pnpm's gate.
    assert!(crate::exclusions::exempts(&exclusions, "flatted", "3.4.2"));
}

/// A rejected starting pin listed in the target's own first rule is withheld in place, so the
/// wildcard behind that rule never takes over the package.
#[test]
fn minimum_age_repair_exclusions_withhold_without_exposing_a_later_rule() {
    let plan = Plan {
        changes: vec![change("foo", "1.0.0", "2.0.0")],
        baseline_violations: vec![cooldown_core::BaselineViolation {
            package: PackageId::new(ToolId(NPM), "foo", None),
            version: Version::new("1.0.0"),
        }],
        ..Plan::default()
    };
    let exclusions =
        minimum_age_repair_exclusions(&plan, vec!["foo@1.0.0".to_string(), "*".to_string()]);
    assert_eq!(exclusions, vec!["foo@2.0.0".to_string(), "*".to_string()]);
    assert!(!crate::exclusions::exempts(&exclusions, "foo", "1.0.0"));
    assert!(crate::exclusions::exempts(&exclusions, "bar", "9.0.0"));
}

#[test]
fn repeated_minimum_age_rejection_is_not_a_resolver_conflict() {
    let error = CoreError::Tool {
        tool: "pnpm".to_string(),
        termination: cooldown_core::ToolTermination::ExitCode(1),
        stderr: "[ERR_PNPM_MINIMUM_RELEASE_AGE_VIOLATION] lock rejected".to_string(),
    };

    let propagated = propagate_repeated_minimum_age_rejection(error);

    assert!(propagated.is_local_environment_failure());
    assert!(
        propagated
            .to_string()
            .contains("repair did not clear the starting-lock violation")
    );

    let conflict = CoreError::Tool {
        tool: "pnpm".to_string(),
        termination: cooldown_core::ToolTermination::ExitCode(1),
        stderr: "unresolvable peer dependency".to_string(),
    };
    assert!(
        !propagate_repeated_minimum_age_rejection(conflict).is_local_environment_failure(),
        "ordinary resolver failures must remain eligible for candidate isolation"
    );
}

#[test]
fn pnpm_importer_filters_use_portable_location_syntax() {
    assert_eq!(pnpm_location_filter("."), ".");
    assert_eq!(pnpm_location_filter("pkgs/app"), "./pkgs/app");
    assert_eq!(
        pnpm_location_filter("pkgs/space app/[test]/quo'te"),
        "./pkgs/space app/[test]/quo'te"
    );
}

/// An npm alias's installed copy is locked under its target's name, never the alias's.
#[test]
fn locked_versions_name_an_npm_alias_by_its_target() -> eyre::Result<()> {
    let lock = indoc! {r#"
        {
          "lockfileVersion": 3,
          "packages": {
            "": { "name": "root", "dependencies": { "foo": "npm:other@2.0.0", "other": "^1.0.0" } },
            "node_modules/foo": { "name": "other", "version": "2.0.0" },
            "node_modules/other": { "version": "1.0.0" }
          }
        }
    "#};
    let versions = locked_versions::<Npm>(lock)?;
    assert_eq!(versions.get("other").map(String::as_str), Some("2.0.0"));
    assert_eq!(versions.get("foo"), None);
    Ok(())
}

/// A version only an alias installs is the target's identity but no copy of the member's own
/// declaration of that name: it is transitive, owned by no member, and never pinned, so no
/// move of it can rewrite the ordinary range, while the ordinary copy stays direct and owned.
#[tokio::test]
async fn an_alias_only_version_gets_no_editable_members() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    for (other, pinned) in [("^1.0.0", false), ("1.0.0", true)] {
        std::fs::write(
            root.join("package.json"),
            formatdoc! {r#"
                {{ "name": "root", "dependencies": {{ "foo": "npm:other@2.0.0", "other": "{other}" }} }}
            "#},
        )?;
        std::fs::write(
            root.join("package-lock.json"),
            formatdoc! {r#"
                {{
                  "lockfileVersion": 3,
                  "packages": {{
                    "": {{ "name": "root", "dependencies": {{ "foo": "npm:other@2.0.0", "other": "{other}" }} }},
                    "node_modules/foo": {{ "name": "other", "version": "2.0.0" }},
                    "node_modules/other": {{ "version": "1.0.0" }}
                  }}
                }}
            "#},
        )?;
        let project = Project {
            root: root.clone(),
            kind: Npm::ID,
            manifest: root.join("package.json"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let deps = tool().dependencies(&project, DepScope::Graph).await?;

        let rows: Vec<(String, String, bool, Vec<String>, bool)> = deps
            .iter()
            .map(|dep| {
                (
                    dep.package.name.clone(),
                    dep.current.as_str().to_string(),
                    dep.direct,
                    dep.members
                        .iter()
                        .map(|member| member.path.clone())
                        .collect(),
                    dep.pinned,
                )
            })
            .collect();
        let mut rows = rows;
        rows.sort();
        assert_eq!(
            rows,
            [
                (
                    "other".to_string(),
                    "1.0.0".to_string(),
                    true,
                    vec![".".to_string()],
                    pinned
                ),
                (
                    "other".to_string(),
                    "2.0.0".to_string(),
                    false,
                    Vec::new(),
                    false
                ),
            ],
            "{other}"
        );
        let direct = tool().dependencies(&project, DepScope::Direct).await?;
        assert_eq!(
            direct
                .iter()
                .map(|dep| format!("{}@{}", dep.package.name, dep.current.as_str()))
                .collect::<Vec<_>>(),
            ["other@1.0.0"],
            "{other}"
        );
    }
    Ok(())
}

/// A local workspace package of the alias target's name and version is another package than
/// the registry release the alias names, so it gives the alias's version no claim on the
/// ordinary declaration: the version stays transitive and unowned, the manifest untouched.
#[tokio::test]
async fn a_local_source_gives_an_alias_only_version_no_editable_members() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let manifest = indoc! {r#"
        {
          "name": "root",
          "dependencies": {
            "other": "^1.0.0",
            "foo": "npm:other@2.0.0",
            "local": "file:./packages/other"
          }
        }
    "#};
    std::fs::write(root.join("package.json"), manifest)?;
    std::fs::write(
        root.join("package-lock.json"),
        indoc! {r#"
            {
              "lockfileVersion": 3,
              "packages": {
                "": {
                  "name": "root",
                  "dependencies": {
                    "other": "^1.0.0",
                    "foo": "npm:other@2.0.0",
                    "local": "file:./packages/other"
                  }
                },
                "node_modules/other": { "version": "1.0.0" },
                "node_modules/foo": { "name": "other", "version": "2.0.0" },
                "node_modules/local": { "resolved": "packages/other", "link": true },
                "packages/other": { "name": "other", "version": "2.0.0" }
              }
            }
        "#},
    )?;
    let project = Project {
        root: root.clone(),
        kind: Npm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };

    let deps = tool().dependencies(&project, DepScope::Graph).await?;

    let mut rows: Vec<(String, String, bool, usize)> = deps
        .iter()
        .map(|dep| {
            (
                dep.package.name.clone(),
                dep.current.as_str().to_string(),
                dep.direct,
                dep.members.len(),
            )
        })
        .collect();
    rows.sort();
    assert_eq!(
        rows,
        [
            ("other".to_string(), "1.0.0".to_string(), true, 1),
            ("other".to_string(), "2.0.0".to_string(), false, 0),
        ]
    );
    assert_eq!(
        std::fs::read_to_string(root.join("package.json"))?,
        manifest
    );
    Ok(())
}

#[test]
fn locked_versions_keeps_the_newest_copy_of_a_duplicated_name() {
    let lock = indoc! {"
        lockfileVersion: '9.0'

        packages:

          foo@1.0.0:
            resolution: {integrity: sha512-a}

          foo@2.0.0:
            resolution: {integrity: sha512-b}

          bar@3.1.0:
            resolution: {integrity: sha512-c}
    "};
    let versions = locked_versions::<Pnpm>(lock).expect("a well-formed lock parses");
    assert_eq!(versions.get("foo").map(String::as_str), Some("2.0.0"));
    assert_eq!(versions.get("bar").map(String::as_str), Some("3.1.0"));
}

#[test]
fn lock_inconsistency_pre_existing_before_the_resolve_is_not_charged_to_it() {
    // `vite` resolved at 7.3.5 against a `^6` specifier — inconsistent.
    let stale = indoc! {"
        lockfileVersion: '9.0'

        importers:

          apps/admin:
            dependencies:
              vite:
                specifier: ^6
                version: 7.3.5(@types/node@22.19.20)
    "};
    // Same importer, consistent.
    let clean = indoc! {"
        lockfileVersion: '9.0'

        importers:

          apps/admin:
            dependencies:
              vite:
                specifier: ^6
                version: 6.4.3(@types/node@22.19.20)
    "};

    // The resolve introduced the mismatch (clean or absent before) -> surfaces.
    assert!(new_lock_inconsistency::<Pnpm>(Some(clean), stale).is_some());
    assert!(new_lock_inconsistency::<Pnpm>(None, stale).is_some());
    // The mismatch predates the resolve (e.g. an overrides-pinned direct dep) -> suppressed.
    assert_eq!(new_lock_inconsistency::<Pnpm>(Some(stale), stale), None);
    // A consistent after-lock is never an error.
    assert_eq!(new_lock_inconsistency::<Pnpm>(Some(stale), clean), None);
}

/// An exact pin is judged as npm reads it, an equality, under the same before/after gate.
#[test]
fn a_floated_exact_pin_is_charged_only_to_the_resolve_that_floated_it() {
    let lock = |specifier: &str, version: &str| {
        formatdoc! {"
            lockfileVersion: '9.0'

            importers:

              apps/admin:
                dependencies:
                  vite:
                    specifier: {specifier}
                    version: {version}(@types/node@22.19.20)
        "}
    };
    for specifier in ["6.0.0", "v6.0.0", "= v6.0.0"] {
        let clean = lock(specifier, "6.0.0");
        let stale = lock(specifier, "6.1.0");

        // The resolve floated the pin within its major (clean or absent before), so it surfaces.
        assert!(
            new_lock_inconsistency::<Pnpm>(Some(&clean), &stale).is_some(),
            "{specifier}"
        );
        assert!(
            new_lock_inconsistency::<Pnpm>(None, &stale).is_some(),
            "{specifier}"
        );
        // A floated pin the lock already carried is not this resolve's doing.
        assert_eq!(
            new_lock_inconsistency::<Pnpm>(Some(&stale), &stale),
            None,
            "{specifier}"
        );
        // A resolve that brings the pin back to its version settles cleanly.
        assert_eq!(
            new_lock_inconsistency::<Pnpm>(Some(&stale), &clean),
            None,
            "{specifier}"
        );
    }
}

/// A resolve that moves a stable version to a prerelease the specifier opts in is consistent.
/// `1.x >=1.2.3-beta.1` admits `1.2.3-beta.2` in node-semver, since the explicit comparator
/// opts that tuple in and `1.x` expands to bounds around it.
#[test]
fn a_prerelease_its_comparator_set_opts_in_is_not_charged_to_the_resolve() {
    let lock = |version: &str| {
        formatdoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  dep:
                    specifier: '1.x >=1.2.3-beta.1'
                    version: {version}
        "}
    };
    let stable = lock("1.9.0");
    let prerelease = lock("1.2.3-beta.2");

    assert_eq!(Pnpm::lock_consistency_error(&prerelease), None);
    assert_eq!(
        new_lock_inconsistency::<Pnpm>(Some(&stable), &prerelease),
        None
    );
}

/// A resolve that moves a stable version to a `0.0.0` prerelease its own comparator opts in is
/// consistent.
/// node-semver drops the `>=0.0.0` floor of `^0.0`, so `^0.0 >=0.0.0-alpha` admits
/// `0.0.0-beta`.
#[test]
fn a_zero_prerelease_beside_a_dropped_zero_floor_is_not_charged_to_the_resolve() {
    let lock = |version: &str| {
        formatdoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  dep:
                    specifier: '^0.0 >=0.0.0-alpha'
                    version: {version}
        "}
    };
    let stable = lock("0.0.4");
    let prerelease = lock("0.0.0-beta");

    assert_eq!(Pnpm::lock_consistency_error(&stable), None);
    assert_eq!(Pnpm::lock_consistency_error(&prerelease), None);
    assert_eq!(
        new_lock_inconsistency::<Pnpm>(Some(&stable), &prerelease),
        None
    );
}

/// A persisted pnpm override legally resolves a direct exact pin off its pin.
/// The lock records the manifest's specifier beside the overridden version, so the check flags
/// it, and only the before/after gate keeps that legal lock from failing every apply.
#[test]
fn a_persisted_override_of_an_exact_pin_stays_grandfathered() {
    let overridden = |sibling: &str| {
        formatdoc! {"
            lockfileVersion: '9.0'

            overrides:
              vite: 6.1.0

            importers:

              .:
                dependencies:
                  chalk:
                    specifier: ^4.1.0
                    version: {sibling}
                  vite:
                    specifier: 6.0.0
                    version: 6.1.0
        "}
    };
    let before = overridden("4.1.0");
    let after = overridden("4.1.2");

    // The check cannot read the override, so the legal lock alone looks inconsistent.
    assert!(Pnpm::lock_consistency_error(&before).is_some());
    // A sibling update that keeps the override is not charged with its mismatch.
    assert_eq!(new_lock_inconsistency::<Pnpm>(Some(&before), &after), None);
}

#[test]
fn reached_respects_move_direction() {
    // The root's importer binds pkg-a 2.0.0.
    let members = Pnpm::member_sources(indoc! {"
        importers:

          .:
            dependencies:
              pkg-a:
                specifier: ^2.0.0
                version: 2.0.0

        packages:

          pkg-a@2.0.0:
            resolution: {integrity: sha512-a}
    "});
    let forward = change("pkg-a", "1.0.0", "2.0.0");
    assert!(reached(&members, &forward));
    let forward_short = change("pkg-a", "1.0.0", "2.1.0");
    assert!(!reached(&members, &forward_short));
    let mut down = change("pkg-a", "3.0.0", "2.0.0");
    down.downgrade = true;
    assert!(reached(&members, &down));
    let mut down_short = change("pkg-a", "3.0.0", "1.0.0");
    down_short.downgrade = true;
    assert!(!reached(&members, &down_short));
}

#[test]
fn reached_checks_the_declaring_member_not_the_names_newest_copy() {
    // A multi-version dependency has `pkgs/low` on the v22 line and `pkgs/high` on v25.
    // A candidate bumping `pkgs/low` to 25 must be judged at `pkgs/low`'s own copy (still 22),
    // not the name's newest copy (25, owned by `pkgs/high`), which would falsely report it
    // landed.
    let lock = indoc! {"
        importers:

          pkgs/low:
            dependencies:
              '@types/node':
                specifier: ^22.0.0
                version: 22.19.20

          pkgs/high:
            dependencies:
              '@types/node':
                specifier: ^25.0.0
                version: 25.9.2

        packages:

          '@types/node@22.19.20':
            resolution: {integrity: sha512-a}
          '@types/node@25.9.2':
            resolution: {integrity: sha512-b}
    "};
    let after_members = Pnpm::member_sources(lock);
    let after_newest = locked_versions::<Pnpm>(lock).expect("a well-formed lock parses");
    assert_eq!(
        after_newest.get("@types/node").map(String::as_str),
        Some("25.9.2")
    );

    let mut low = change("@types/node", "22.19.20", "25.9.2");
    low.members = vec![MemberRef {
        name: "low".to_string(),
        path: "pkgs/low".to_string(),
    }];
    assert!(
        !reached(&after_members, &low),
        "the v22 member did not reach 25 even though the name's newest copy is 25"
    );

    let mut high = change("@types/node", "25.0.0", "25.9.2");
    high.members = vec![MemberRef {
        name: "high".to_string(),
        path: "pkgs/high".to_string(),
    }];
    assert!(
        reached(&after_members, &high),
        "the v25 member's own copy is at the target"
    );
}

#[test]
fn collateral_change_marks_a_forced_regression_as_a_downgrade() {
    let down = collateral_change::<Pnpm>("shared", "2.0.1", "1.4.0");
    assert_eq!(down.package.name, "shared");
    assert!(down.downgrade);
    assert!(!down.direct);
    let up = collateral_change::<Pnpm>("shared", "1.4.0", "2.0.1");
    assert!(!up.downgrade);
}

#[test]
fn collateral_changes_surface_a_held_candidates_real_movement() {
    let before = HashMap::from([("shared".to_string(), "1.4.0".to_string())]);
    let after = HashMap::from([("shared".to_string(), "1.4.3".to_string())]);

    // A held planned candidate has no applied row, yet the resolve still floated it off its
    // baseline.
    // That net move must surface as a collateral row beside the held skip instead of being
    // silently dropped behind the planned name.
    let collateral = collateral_changes::<Pnpm>(&before, &after, &[]);
    assert_eq!(collateral.len(), 1);
    assert_eq!(collateral[0].package.name, "shared");
    assert_eq!(collateral[0].from.as_str(), "1.4.0");
    assert_eq!(collateral[0].to.as_str(), "1.4.3");

    // An applied row claiming a *different* landing (a directional overshoot the executor
    // re-verifies into a skip) does not mask the movement; a row landing exactly there does —
    // even when its planned `from` is a stale duplicate copy's baseline, not the newest copy's.
    let overshoot = [change("shared", "1.4.0", "1.4.1")];
    assert_eq!(
        collateral_changes::<Pnpm>(&before, &after, &overshoot).len(),
        1
    );
    let stale_duplicate_baseline = [change("shared", "1.3.9", "1.4.3")];
    assert_eq!(
        collateral_changes::<Pnpm>(&before, &after, &stale_duplicate_baseline),
        []
    );
}

/// Collateral is read per selector: `leaf@^1` moving while `leaf@^2` stays the newest copy is
/// a move, and so is `chalk@^4.1.0` moving to the applied row's destination, since only the
/// applied row's own `chalk@^4.0.0` is reported by it.
/// A selector that left or joined the lock moved nothing, whatever release it bound.
#[test]
fn binding_collateral_reports_each_selector_moved_in_place() {
    let binding = |selector: &str, version: &str| LockBinding {
        selector: selector.to_string(),
        name: selector
            .rsplit_once('@')
            .map_or(selector, |(name, _)| name)
            .to_string(),
        version: version.to_string(),
    };
    let before = [
        binding("leaf@^1.0.0", "1.0.0"),
        binding("leaf@^2.0.0", "2.0.0"),
        binding("other@^3.0.0", "3.0.0"),
        binding("chalk@^4.0.0", "4.0.0"),
        binding("chalk@^4.1.0", "4.1.0"),
    ];
    let after = [
        binding("leaf@^1.0.0", "1.1.0"),
        binding("leaf@^2.0.0", "2.0.0"),
        binding("other@^3.1.0", "3.1.0"),
        binding("chalk@^4.0.0", "4.1.2"),
        binding("chalk@^4.1.0", "4.1.2"),
    ];
    let owned = HashSet::from(["chalk@^4.0.0".to_string()]);

    let collateral = binding_collateral::<Yarn>(&before, &after, &owned);

    let moves: Vec<(&str, &str, &str)> = collateral
        .iter()
        .map(|change| {
            (
                change.package.name.as_str(),
                change.from.as_str(),
                change.to.as_str(),
            )
        })
        .collect();
    assert_eq!(
        moves,
        [("chalk", "4.1.0", "4.1.2"), ("leaf", "1.0.0", "1.1.0")]
    );
}

#[tokio::test]
async fn write_native_writes_minimum_release_age_exclude_for_latest_packages() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
    std::fs::write(
        root.join("pnpm-workspace.yaml"),
        indoc! {r#"
        packages:
          - "a"
    "#},
    )
    .expect("write");
    let project = Project {
        root: root.clone(),
        kind: crate::lock::Pnpm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    let policy = cooldown_core::ResolvedPolicy {
        default_window: Some(cooldown_core::WindowSpec::MinAge(
            jiff::SignedDuration::from_hours(24 * 14),
        )),
        exempt_packages: vec!["@typescript/native-preview".to_string()],
        withheld_exemptions: Vec::new(),
        package_windows: std::collections::BTreeMap::new(),
        admission_bound: None,
        admitted_versions: Some(Vec::new()),
    };

    let tool = NpmTool::<crate::lock::Pnpm>::from_http(
        SharedHttp::new(
            tempfile::tempdir().expect("cache").path(),
            cooldown_registry::HttpOptions::default(),
        )
        .expect("http"),
    );
    let report = ToolWrite::write_native(&tool, &project, &policy, false)
        .await
        .expect("sync");
    std::assert_matches!(report, cooldown_core::SyncReport::Written { .. });
    let written = std::fs::read_to_string(root.join("pnpm-workspace.yaml")).expect("read");
    assert!(
        written.contains("minimumReleaseAge: 20160"),
        "window synced"
    );
    assert!(
        written.contains(indoc! {r#"
            minimumReleaseAgeExclude:
              - "@typescript/native-preview""#}),
        "latest package exempted natively: {written}"
    );
}

/// Without complete evidence sync keeps every exact entry as written, the one for a version
/// the lock may no longer hold included.
#[tokio::test]
async fn write_native_preserves_exact_entries_verbatim_when_evaluation_fails() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    let before = indoc! {r#"
        packages: []
        minimumReleaseAge: 120
        minimumReleaseAgeExclude:
          - "old-glob"
          - "corp-pkg@2.0.1||1.2.2"
          - "gone@1.0.0"
    "#};
    std::fs::write(&path, before)?;
    let project = Project {
        root: root.clone(),
        kind: Pnpm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    let policy = ResolvedPolicy {
        default_window: Some(cooldown_core::WindowSpec::MinAge(
            jiff::SignedDuration::from_hours(24 * 14),
        )),
        exempt_packages: vec!["new-glob".to_string(), "@corp/*".to_string()],
        withheld_exemptions: Vec::new(),
        package_windows: std::collections::BTreeMap::new(),
        admission_bound: None,
        admitted_versions: None,
    };
    let (_cache, tool) = pnpm_sync_tool()?;
    std::assert_matches!(
        tool.write_native(&project, &policy, true).await?,
        SyncReport::Written { .. }
    );
    assert_eq!(std::fs::read_to_string(&path)?, before);
    tool.write_native(&project, &policy, false).await?;
    let written = NativeAge::read(&path)?;
    assert_eq!(written.minutes, Some(20160));
    assert_eq!(
        written.exclusions.unwrap_or_default().into_vec(),
        vec!["@corp/*", "new-glob", "corp-pkg@2.0.1||1.2.2", "gone@1.0.0",]
    );
    std::assert_matches!(
        tool.write_native(&project, &policy, false).await?,
        SyncReport::Unchanged { .. }
    );
    Ok(())
}

/// A pnpm project rooted at `root`, for the native sync tests.
fn pnpm_sync_project(root: &Utf8Path) -> Project {
    Project {
        root: root.to_owned(),
        kind: Pnpm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    }
}

/// A 14-day policy exempting `selectors`, with `admitted` as the evaluated admissions.
fn pnpm_sync_policy(selectors: &[&str], admitted: Option<&[(&str, &str)]>) -> ResolvedPolicy {
    ResolvedPolicy {
        default_window: Some(cooldown_core::WindowSpec::MinAge(
            jiff::SignedDuration::from_hours(24 * 14),
        )),
        exempt_packages: selectors.iter().map(ToString::to_string).collect(),
        withheld_exemptions: Vec::new(),
        package_windows: std::collections::BTreeMap::new(),
        admission_bound: None,
        admitted_versions: admitted.map(|admitted| {
            admitted
                .iter()
                .map(|(name, version)| cooldown_core::AdmittedVersion {
                    name: (*name).to_string(),
                    version: Version::new(*version),
                    // A day old, so young under the 14-day window the policy writes.
                    age: jiff::SignedDuration::from_hours(24),
                })
                .collect()
        }),
    }
}

/// The warnings a sync report carries, in report order.
fn sync_warnings(report: &SyncReport) -> &[Diagnostic] {
    match report {
        SyncReport::Written { warnings, .. } | SyncReport::Unchanged { warnings, .. } => {
            warnings.as_slice()
        }
        SyncReport::Deferred { .. } | SyncReport::Unsupported => &[],
    }
}

/// The selectors a sync report's `StricterNative` warnings name, in report order.
///
/// A `Config` warning about the default window is left out, and every other kind fails the
/// test.
fn omitted_selectors(report: &SyncReport) -> Vec<String> {
    sync_warnings(report)
        .iter()
        .filter(|warning| warning.kind != DiagnosticKind::Config)
        .inspect(|warning| assert_eq!(warning.kind, DiagnosticKind::StricterNative))
        .filter_map(|warning| {
            let (_, rest) = warning.message.split_once('`')?;
            let (selector, _) = rest.split_once('`')?;
            Some(selector.to_string())
        })
        .collect()
}

fn pnpm_sync_tool() -> eyre::Result<(tempfile::TempDir, NpmTool<Pnpm>)> {
    let cache = tempfile::tempdir()?;
    let tool = NpmTool::<Pnpm>::from_http(SharedHttp::new(
        cache.path(),
        cooldown_registry::HttpOptions::default(),
    )?);
    Ok((cache, tool))
}

/// A sync tool for `root` whose lock holds every `versions` entry from the configured
/// registry, and whose scripted pnpm routes everything to the public registry and sets no
/// window of its own, so each admitted version's origin is proven.
#[cfg(unix)]
fn pnpm_sync_tool_proving(
    root: &Utf8Path,
    versions: &[(&str, &str)],
) -> eyre::Result<(tempfile::TempDir, NpmTool<Pnpm>)> {
    pnpm_sync_tool_routed(
        root,
        versions,
        r#"echo '{"registry":"https://registry.npmjs.org/"}'; exit 0"#,
    )
}

/// A sync tool for `root` whose lock holds every `versions` entry from the configured
/// registry, and whose scripted pnpm 11 answers `config list` with the shell `routing` and
/// sets no window of its own.
#[cfg(unix)]
fn pnpm_sync_tool_routed(
    root: &Utf8Path,
    versions: &[(&str, &str)],
    routing: &str,
) -> eyre::Result<(tempfile::TempDir, NpmTool<Pnpm>)> {
    pnpm_sync_tool_scripted(root, versions, routing, "echo 'undefined'; exit 0")
}

/// Like [`pnpm_sync_tool_routed`], with the shell `config_get` answering every `config get`.
#[cfg(unix)]
fn pnpm_sync_tool_scripted(
    root: &Utf8Path,
    versions: &[(&str, &str)],
    routing: &str,
    config_get: &str,
) -> eyre::Result<(tempfile::TempDir, NpmTool<Pnpm>)> {
    use std::fmt::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    let mut lock = String::from(indoc! {"
        lockfileVersion: '9.0'

        packages:
    "});
    for (name, version) in versions {
        write!(
            lock,
            // The YAML indentation is part of the text, which indoc! would strip.
            // ast-grep-ignore: rust-multiline-string-needs-indoc
            "\n  '{name}@{version}':\n    resolution: {{integrity: sha512-x}}\n"
        )?;
    }
    std::fs::write(root.join("pnpm-lock.yaml"), lock)?;
    let script = root.join("fake-pnpm.sh");
    std::fs::write(
        &script,
        formatdoc! {r#"
            #!/bin/sh
            case "$*" in
              *"config list"*)
                {routing} ;;
              *"config get"*)
                {config_get} ;;
              *"--version"*)
                echo '11.8.0'; exit 0 ;;
            esac
            echo "unexpected args: $*" >&2; exit 1
        "#},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    let (cache, tool) = pnpm_sync_tool()?;
    Ok((
        cache,
        tool.with_driver(crate::nodecmd::NodeCmd::with_bin(script.as_str())),
    ))
}

/// A 14-day sync policy whose evaluation admitted `admitted`, each with its age in hours.
#[cfg(unix)]
fn aged_sync_policy(admitted: &[(&str, &str, i64)]) -> ResolvedPolicy {
    ResolvedPolicy {
        admitted_versions: Some(
            admitted
                .iter()
                .map(|(name, version, hours)| cooldown_core::AdmittedVersion {
                    name: (*name).to_string(),
                    version: Version::new(*version),
                    age: jiff::SignedDuration::from_hours(*hours),
                })
                .collect(),
        ),
        ..pnpm_sync_policy(&[], None)
    }
}

/// The admissions inside `scope`, the young ones and every one of a package it names, judged
/// under its bound, as the application hands a bounded evaluation to the writer.
#[cfg(unix)]
fn scoped_admissions(
    policy: &ResolvedPolicy,
    scope: &cooldown_core::SyncAdmissionScope,
) -> ResolvedPolicy {
    let cooldown_core::SyncAdmissionScope::Bounded { floor, packages } = scope else {
        return policy.clone();
    };
    ResolvedPolicy {
        admitted_versions: policy.admitted_versions.as_ref().map(|admitted| {
            admitted
                .iter()
                .filter(|version| version.age < *floor || packages.contains(&version.name))
                .cloned()
                .collect()
        }),
        admission_bound: Some(*floor),
        ..policy.clone()
    }
}

/// Syncs `policy` into a fresh project whose lock holds `locked` and whose file lists the
/// exact entries of `listed`, `stale` and `refused`, judging only the admissions inside the
/// adapter's scope when `bounded`, and returns that scope, the file and the warnings.
#[cfg(unix)]
async fn exclusion_fixture_sync(
    locked: &[(&str, &str)],
    policy: &ResolvedPolicy,
    bounded: bool,
) -> eyre::Result<(cooldown_core::SyncAdmissionScope, String, Vec<Diagnostic>)> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    std::fs::write(
        &path,
        indoc! {r#"
            packages: []
            minimumReleaseAge: 20160
            minimumReleaseAgeExclude:
              - "listed@1.0.0"
              - "stale@1.0.0"
              - "refused@1.0.0"
        "#},
    )?;
    let project = pnpm_sync_project(&root);
    let (_cache, tool) = pnpm_sync_tool_proving(&root, locked)?;
    let scope = tool.sync_admission_scope(&project, policy).await;
    let judged = if bounded {
        scoped_admissions(policy, &scope)
    } else {
        policy.clone()
    };
    let report = tool.write_native(&project, &judged, false).await?;
    Ok((
        scope,
        std::fs::read_to_string(&path)?,
        sync_warnings(&report).to_vec(),
    ))
}

/// Bounding the evaluation to the versions young under the written window and the packages
/// the file's exact entries name writes and warns exactly as the evaluation of every locked
/// version does: an unrelated mature entry is still pruned, a young admission granted, and
/// the override warning after the write names the same version.
#[cfg(unix)]
#[tokio::test]
async fn a_bounded_admission_scope_syncs_as_a_full_evaluation() -> eyre::Result<()> {
    // Many mature admitted packages besides the ones whose verdicts decide anything.
    let others: Vec<String> = (0..20).map(|index| format!("other-{index}")).collect();
    let mut locked = vec![
        ("next", "15.0.0"),
        ("listed", "1.0.0"),
        ("stale", "1.0.0"),
        ("refused", "1.0.0"),
    ];
    locked.extend(others.iter().map(|name| (name.as_str(), "1.0.0")));
    // `next` is two hours old, young under pnpm's built-in day too, so the override
    // warning names it; `stale` is admitted but mature, so its entry goes, and `refused`
    // is not admitted, so its still-locked entry stays.
    let mut admitted = vec![
        ("next", "15.0.0", 2),
        ("listed", "1.0.0", 48),
        ("stale", "1.0.0", 24 * 30),
    ];
    admitted.extend(others.iter().map(|name| (name.as_str(), "1.0.0", 24 * 30)));
    let policy = aged_sync_policy(&admitted);

    let (scope, bounded_yaml, bounded_warnings) =
        exclusion_fixture_sync(&locked, &policy, true).await?;
    let (_, full_yaml, full_warnings) = exclusion_fixture_sync(&locked, &policy, false).await?;

    // The scope is the written window and the packages the exact entries name.
    assert_eq!(
        scope,
        cooldown_core::SyncAdmissionScope::Bounded {
            floor: jiff::SignedDuration::from_hours(24 * 14),
            packages: ["listed", "refused", "stale"]
                .into_iter()
                .map(ToString::to_string)
                .collect(),
        }
    );
    assert_eq!(bounded_yaml, full_yaml);
    assert_eq!(bounded_warnings, full_warnings);
    assert_eq!(
        NativeAge::parse(&bounded_yaml, Utf8Path::new("pnpm-workspace.yaml"))?
            .exclusions
            .unwrap_or_default()
            .into_vec(),
        ["listed@1.0.0", "refused@1.0.0", "next@15.0.0"]
    );
    assert!(
        bounded_warnings
            .iter()
            .any(|warning| warning.message.contains("next@15.0.0")),
        "{bounded_warnings:?}"
    );
    Ok(())
}

/// A temporary project root for the native sync tests.
#[cfg(unix)]
fn sync_tempdir() -> eyre::Result<(tempfile::TempDir, Utf8PathBuf)> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    Ok((directory, root))
}

/// A sync tool for `root` whose lock holds `foo@1.0.0` (ten days old), `young@1.0.0` (one
/// day old) and `stale@1.0.0`, whose file lists the exact entry of `stale`, and whose
/// scripted pnpm answers every `config get` with the shell `config_get`.
#[cfg(unix)]
fn bound_fixture(
    root: &Utf8Path,
    config_get: &str,
) -> eyre::Result<(tempfile::TempDir, NpmTool<Pnpm>)> {
    bound_fixture_listing(
        root,
        r#"echo '{"registry":"https://registry.npmjs.org/"}'; exit 0"#,
        config_get,
    )
}

/// Like [`bound_fixture`], with the shell `routing` answering every `config list`.
#[cfg(unix)]
fn bound_fixture_listing(
    root: &Utf8Path,
    routing: &str,
    config_get: &str,
) -> eyre::Result<(tempfile::TempDir, NpmTool<Pnpm>)> {
    std::fs::write(
        root.join("pnpm-workspace.yaml"),
        indoc! {r#"
            packages: []
            minimumReleaseAge: 10080
            minimumReleaseAgeExclude:
              - "stale@1.0.0"
        "#},
    )?;
    pnpm_sync_tool_scripted(
        root,
        &[("foo", "1.0.0"), ("young", "1.0.0"), ("stale", "1.0.0")],
        routing,
        config_get,
    )
}

/// A seven-day sync policy over the [`bound_fixture`] lock, whose evaluation admitted the
/// ten-day-old `foo`, the day-old `young` and the mature `stale`, or under `bound` only
/// the versions a seven-day scope keeps.
#[cfg(unix)]
fn ten_day_pin_policy(bound: bool) -> ResolvedPolicy {
    let seven_days = jiff::SignedDuration::from_hours(24 * 7);
    // A bounded evaluation keeps the young admissions and every package an existing exact
    // entry names, as `stale` is, which the scope fetches whatever its age.
    let admitted = [("foo", 240), ("young", 24), ("stale", 24 * 60)]
        .into_iter()
        .filter(|(name, hours)| {
            !bound || *name == "stale" || jiff::SignedDuration::from_hours(*hours) < seven_days
        })
        .map(|(name, hours)| cooldown_core::AdmittedVersion {
            name: name.to_string(),
            version: Version::new("1.0.0"),
            age: jiff::SignedDuration::from_hours(hours),
        })
        .collect();
    ResolvedPolicy {
        default_window: Some(cooldown_core::WindowSpec::MinAge(seven_days)),
        admitted_versions: Some(admitted),
        admission_bound: bound.then_some(seven_days),
        ..pnpm_sync_policy(&[], None)
    }
}

/// The exact entries of `path` and the messages of `report`'s warnings.
#[cfg(unix)]
fn written_entries(
    path: &Utf8Path,
    report: &SyncReport,
) -> eyre::Result<(Vec<String>, Vec<String>)> {
    Ok((
        NativeAge::read(path)?
            .exclusions
            .unwrap_or_default()
            .into_vec(),
        sync_warnings(report)
            .iter()
            .map(|warning| warning.message.clone())
            .collect(),
    ))
}

/// A bounded evaluation lacks the verdict on a version older than its bound, so when pnpm's
/// window has grown past that bound by the time sync writes, the writer keeps the exact
/// entries as written and adds none rather than lose a grant: a full evaluation exempts the
/// ten-day-old `foo` under pnpm's fourteen-day window, which the bounded one never judged.
#[cfg(unix)]
#[tokio::test]
async fn a_bounded_sync_keeps_the_entries_when_pnpms_window_outgrows_the_bound() -> eyre::Result<()>
{
    let fourteen_days = "echo 20160; exit 0";

    // Full evaluation: pnpm's longer window makes the ten-day-old pin young, so it is granted.
    let (_full_dir, full_root) = sync_tempdir()?;
    let (_cache, tool) = bound_fixture(&full_root, fourteen_days)?;
    let path = full_root.join("pnpm-workspace.yaml");
    let report = tool
        .write_native(
            &pnpm_sync_project(&full_root),
            &ten_day_pin_policy(false),
            true,
        )
        .await?;
    assert!(sync_warnings(&report).is_empty(), "{report:?}");
    tool.write_native(
        &pnpm_sync_project(&full_root),
        &ten_day_pin_policy(false),
        false,
    )
    .await?;
    assert_eq!(
        NativeAge::read(&path)?
            .exclusions
            .unwrap_or_default()
            .into_vec(),
        ["foo@1.0.0", "young@1.0.0"]
    );

    // Bounded evaluation: the bound no longer holds, so nothing is pruned or granted.
    let (_bounded_dir, bounded_root) = sync_tempdir()?;
    let (_cache, tool) = bound_fixture(&bounded_root, fourteen_days)?;
    let path = bounded_root.join("pnpm-workspace.yaml");
    let report = tool
        .write_native(
            &pnpm_sync_project(&bounded_root),
            &ten_day_pin_policy(true),
            false,
        )
        .await?;
    let (entries, warnings) = written_entries(&path, &report)?;
    assert_eq!(entries, ["stale@1.0.0"]);
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("became longer than the window")),
        "{warnings:?}"
    );

    // Bounded evaluation whose bound holds: it syncs as the full evaluation does.
    let (_held_dir, held_root) = sync_tempdir()?;
    let (_cache, tool) = bound_fixture(&held_root, "echo 10080; exit 0")?;
    let report = tool
        .write_native(
            &pnpm_sync_project(&held_root),
            &ten_day_pin_policy(true),
            false,
        )
        .await?;
    let held = written_entries(&held_root.join("pnpm-workspace.yaml"), &report)?;
    let (_control_dir, control_root) = sync_tempdir()?;
    let (_cache, tool) = bound_fixture(&control_root, "echo 10080; exit 0")?;
    let report = tool
        .write_native(
            &pnpm_sync_project(&control_root),
            &ten_day_pin_policy(false),
            false,
        )
        .await?;
    let control = written_entries(&control_root.join("pnpm-workspace.yaml"), &report)?;
    assert_eq!(held, control);
    assert_eq!(held.0, ["young@1.0.0"]);
    Ok(())
}

/// A bounded evaluation whose admissions are all mature still asks pnpm for its window, so a
/// query that fails keeps the exact entries as written and says so, as the full evaluation
/// with the same failing query does, instead of pruning the mature entry.
#[cfg(unix)]
#[tokio::test]
async fn a_bounded_sync_with_only_mature_admissions_still_checks_pnpms_window() -> eyre::Result<()>
{
    let mature = |bound: bool| ResolvedPolicy {
        admitted_versions: Some(if bound {
            Vec::new()
        } else {
            vec![cooldown_core::AdmittedVersion {
                name: "stale".to_string(),
                version: Version::new("1.0.0"),
                age: jiff::SignedDuration::from_hours(24 * 60),
            }]
        }),
        admission_bound: bound.then_some(jiff::SignedDuration::from_hours(24 * 7)),
        ..ten_day_pin_policy(false)
    };
    let mut outcomes = Vec::new();
    for bound in [false, true] {
        let (_dir, root) = sync_tempdir()?;
        let (_cache, tool) = bound_fixture(&root, "echo 'boom' >&2; exit 1")?;
        let report = tool
            .write_native(&pnpm_sync_project(&root), &mature(bound), false)
            .await?;
        outcomes.push(written_entries(&root.join("pnpm-workspace.yaml"), &report)?);
    }

    assert_eq!(outcomes[0], outcomes[1]);
    assert_eq!(outcomes[1].0, ["stale@1.0.0"]);
    assert!(
        outcomes[1]
            .1
            .iter()
            .any(|warning| warning.contains("could not be read")),
        "{:?}",
        outcomes[1].1
    );
    Ok(())
}

/// When pnpm's window grows past the bound between the write and the override check after
/// it, the bounded list cannot name every version the longer window refuses, so only the
/// longer window is reported, naming no version.
#[cfg(unix)]
#[tokio::test]
async fn a_bounded_override_warning_names_no_version_past_the_bound() -> eyre::Result<()> {
    let (_dir, root) = sync_tempdir()?;
    // pnpm's window is the written seven days at the write and fourteen days in the listing
    // after it.
    let (_cache, tool) = bound_fixture_listing(
        &root,
        r#"echo '{"registry":"https://registry.npmjs.org/","minimumReleaseAge":20160,"minimumReleaseAgeExclude":["young@1.0.0"]}'; exit 0"#,
        "echo 10080; exit 0",
    )?;

    let report = tool
        .write_native(&pnpm_sync_project(&root), &ten_day_pin_policy(true), false)
        .await?;

    let (entries, warnings) = written_entries(&root.join("pnpm-workspace.yaml"), &report)?;
    assert_eq!(entries, ["young@1.0.0"]);
    assert_eq!(
        warnings,
        [
            "pnpm applies a minimumReleaseAge of 20160 minutes here, above the 10080 sync \
                 writes to pnpm-workspace.yaml, as a setting above the file such as \
                 pnpm_config_minimum_release_age overrides it, so a bare pnpm install may refuse \
                 versions cooldown admits"
        ]
    );
    Ok(())
}

/// The scope's probe leaves a failed `config list` out of the cache: it falls back to every
/// version, and the writer, whose own query then succeeds, proves the young version's origin
/// and grants it instead of keeping the entries as written for unknown routing.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_scope_probe_does_not_decide_the_writers_routing() -> eyre::Result<()> {
    let (_dir, root) = sync_tempdir()?;
    std::fs::write(
        root.join("pnpm-workspace.yaml"),
        indoc! {r#"
            packages: []
            minimumReleaseAge: 10080
            minimumReleaseAgeExclude:
              - "stale@1.0.0"
        "#},
    )?;
    // The first `config list` fails and every later one succeeds.
    let (_cache, tool) = pnpm_sync_tool_scripted(
        &root,
        &[("foo", "1.0.0"), ("young", "1.0.0"), ("stale", "1.0.0")],
        indoc! {r#"
            if [ -f "$0.listed" ]; then echo '{"registry":"https://registry.npmjs.org/"}'; exit 0; fi
            touch "$0.listed"; exit 1"#},
        "echo 10080; exit 0",
    )?;
    let project = pnpm_sync_project(&root);
    let policy = ten_day_pin_policy(false);

    let scope = tool.sync_admission_scope(&project, &policy).await;
    let report = tool.write_native(&project, &policy, false).await?;

    assert_eq!(scope, cooldown_core::SyncAdmissionScope::Every);
    let (entries, warnings) = written_entries(&root.join("pnpm-workspace.yaml"), &report)?;
    assert_eq!(entries, ["young@1.0.0"]);
    assert!(warnings.is_empty(), "{warnings:?}");
    Ok(())
}

/// The scope evaluates every locked version wherever the written window cannot bound the
/// gate: no positive minute count to write, an unreadable or stricter effective window, or
/// a pnpmfile that may set a window the configuration queries do not report.
/// A window as long as the written one still bounds it.
#[cfg(unix)]
#[tokio::test]
async fn the_admission_scope_falls_back_to_every_version() -> eyre::Result<()> {
    let fourteen_days = Some(cooldown_core::WindowSpec::MinAge(
        jiff::SignedDuration::from_hours(24 * 14),
    ));
    let undefined = "echo 'undefined'; exit 0";
    let cases = [
        (
            "freeze",
            Some(cooldown_core::WindowSpec::Freeze(
                "2026-01-01T00:00:00Z".parse()?,
            )),
            undefined,
            false,
            false,
        ),
        (
            "latest",
            Some(cooldown_core::WindowSpec::Latest),
            undefined,
            false,
            false,
        ),
        (
            "zero",
            Some(cooldown_core::WindowSpec::MinAge(
                jiff::SignedDuration::ZERO,
            )),
            undefined,
            false,
            false,
        ),
        ("no window", None, undefined, false, false),
        (
            "failed floor query",
            fourteen_days.clone(),
            "echo 'boom' >&2; exit 1",
            false,
            false,
        ),
        (
            "stricter floor",
            fourteen_days.clone(),
            "echo 20161; exit 0",
            false,
            false,
        ),
        ("pnpmfile", fourteen_days.clone(), undefined, true, false),
        (
            "equal floor",
            fourteen_days,
            "echo 20160; exit 0",
            false,
            true,
        ),
    ];
    for (case, window, config_get, pnpmfile, bounded) in cases {
        let directory = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            indoc! {"
                packages: []
                minimumReleaseAge: 20160
            "},
        )?;
        if pnpmfile {
            std::fs::write(root.join(".pnpmfile.cjs"), "module.exports = {}\n")?;
        }
        let (_cache, tool) = pnpm_sync_tool_scripted(
            &root,
            &[("foo", "1.0.0")],
            r#"echo '{"registry":"https://registry.npmjs.org/"}'; exit 0"#,
            config_get,
        )?;
        let policy = ResolvedPolicy {
            default_window: window,
            ..pnpm_sync_policy(&[], Some(&[]))
        };

        let scope = tool
            .sync_admission_scope(&pnpm_sync_project(&root), &policy)
            .await;

        assert_eq!(
            matches!(scope, cooldown_core::SyncAdmissionScope::Bounded { .. }),
            bounded,
            "{case}: {scope:?}"
        );
    }
    Ok(())
}

/// A routing query that fails is incomplete evidence, not a disproof: sync keeps every
/// existing exact entry verbatim, the one for a version the lock no longer holds included,
/// adds none, and says why.
#[cfg(unix)]
#[tokio::test]
async fn write_native_keeps_exact_entries_when_the_routing_query_fails() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    std::fs::write(
        &path,
        indoc! {r#"
            packages: []
            minimumReleaseAge: 20160
            minimumReleaseAgeExclude:
              - "kept@1.0.0"
              - "gone@1.0.0"
        "#},
    )?;
    let project = pnpm_sync_project(&root);
    let policy = pnpm_sync_policy(&[], Some(&[("kept", "1.0.0"), ("young", "1.0.0")]));
    let (_cache, tool) = pnpm_sync_tool_routed(
        &root,
        &[("kept", "1.0.0"), ("young", "1.0.0")],
        "echo 'registry unreachable' >&2; exit 1",
    )?;

    let report = tool.write_native(&project, &policy, false).await?;

    assert_eq!(
        NativeAge::read(&path)?
            .exclusions
            .unwrap_or_default()
            .into_vec(),
        ["kept@1.0.0", "gone@1.0.0"]
    );
    assert!(
        sync_warnings(&report)
            .iter()
            .any(|warning| warning.message.contains("could not be read")),
        "{report:?}"
    );
    Ok(())
}

/// An integrity-only lock entry proves no origin where a pnpmfile may route packages, so sync
/// cannot show an existing exact exemption unneeded: one for a locked version stays until the
/// lock no longer holds that version, even while cooldown admits that version as mature.
/// Without a pnpmfile the origin is proven, so the exemption of the mature admitted version
/// goes, while that of a locked version cooldown does not admit stays, since its age is unknown
/// and bare pnpm may need it.
#[cfg(unix)]
#[tokio::test]
async fn sync_keeps_an_unproven_exemption_while_its_version_is_locked() -> eyre::Result<()> {
    for (pnpmfile, kept) in [
        (false, &["held@1.0.0"][..]),
        (true, &["pin@1.0.0", "held@1.0.0"][..]),
    ] {
        let directory = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        let path = root.join("pnpm-workspace.yaml");
        std::fs::write(
            &path,
            indoc! {r#"
                packages: []
                minimumReleaseAge: 20160
                minimumReleaseAgeExclude:
                  - "pin@1.0.0"
                  - "held@1.0.0"
                  - "gone@1.0.0"
            "#},
        )?;
        if pnpmfile {
            std::fs::write(root.join(".pnpmfile.cjs"), "module.exports = {}\n")?;
        }
        let project = pnpm_sync_project(&root);
        let (_cache, tool) = pnpm_sync_tool_proving(&root, &[("pin", "1.0.0"), ("held", "1.0.0")])?;

        // A month old, so mature under the 14-day window.
        let policy = ResolvedPolicy {
            admitted_versions: Some(vec![cooldown_core::AdmittedVersion {
                name: "pin".to_string(),
                version: Version::new("1.0.0"),
                age: jiff::SignedDuration::from_hours(24 * 30),
            }]),
            ..pnpm_sync_policy(&[], None)
        };
        tool.write_native(&project, &policy, false).await?;
        assert_eq!(
            NativeAge::read(&path)?
                .exclusions
                .unwrap_or_default()
                .into_vec(),
            kept,
            "pnpmfile {pnpmfile}"
        );

        std::fs::write(
            root.join("pnpm-lock.yaml"),
            indoc! {"
                lockfileVersion: '9.0'

                packages:

                  'pin@2.0.0':
                    resolution: {integrity: sha512-x}
            "},
        )?;
        let moved = pnpm_sync_policy(&[], Some(&[("pin", "2.0.0")]));
        tool.write_native(&project, &moved, false).await?;
        let expected: &[&str] = if pnpmfile { &[] } else { &["pin@2.0.0"] };
        assert_eq!(
            NativeAge::read(&path)?
                .exclusions
                .unwrap_or_default()
                .into_vec(),
            expected,
            "pnpmfile {pnpmfile}"
        );
    }
    Ok(())
}

/// An upgrade's assessment likewise keeps the exemption of a locked admitted young version
/// whose origin a pnpmfile leaves unproven, and prunes it once the lock no longer holds it.
#[cfg(unix)]
#[tokio::test]
async fn assessment_keeps_an_unproven_exemption_while_its_version_is_locked() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    std::fs::write(
        root.join("pnpm-workspace.yaml"),
        indoc! {r#"
            packages: []
            minimumReleaseAge: 20160
            minimumReleaseAgeExclude:
              - "young@1.0.0"
              - "other@1.0.0"
        "#},
    )?;
    std::fs::write(root.join(".pnpmfile.cjs"), "module.exports = {}\n")?;
    let (_cache, tool) = pnpm_sync_tool_proving(&root, &[("young", "1.0.0"), ("other", "1.0.0")])?;
    let project = pnpm_sync_project(&root);
    let now: jiff::Timestamp = "2026-11-20T00:00:00Z".parse()?;
    let a_day_ago = Some(now.checked_sub(jiff::SignedDuration::from_hours(24))?);
    let assess = |version: &'static str| {
        let tool = &tool;
        let project = &project;
        let root = &root;
        async move {
            let pins = [cooldown_core::JudgedPin {
                name: "young".to_string(),
                version: Version::new(version),
                published_at: a_day_ago,
                admitted: true,
            }];
            let snapshot =
                ProjectMutationJournal::capture(root, ["pnpm-lock.yaml", "pnpm-workspace.yaml"])?
                    .capture_state()?;
            eyre::Ok(
                tool.assess_native_admissions(NativeAdmissionQuery {
                    project,
                    pins: &pins,
                    refused_at_start: &HashSet::new(),
                    evaluated_at: now,
                    snapshot: &snapshot,
                })
                .await?,
            )
        }
    };

    assert_eq!(assess("1.0.0").await?, NativeAssessment::default());

    std::fs::write(
        root.join("pnpm-lock.yaml"),
        indoc! {"
            lockfileVersion: '9.0'

            packages:

              'young@2.0.0':
                resolution: {integrity: sha512-x}

              'other@1.0.0':
                resolution: {integrity: sha512-x}
        "},
    )?;
    let moved = assess("2.0.0").await?;
    assert!(moved.grants.is_empty(), "{moved:?}");
    let edit = moved
        .edit
        .ok_or_else(|| eyre::eyre!("the unlocked exemption is pruned"))?;
    assert_eq!(
        String::from_utf8(edit.contents)?,
        indoc! {r#"
            packages: []
            minimumReleaseAge: 20160
            minimumReleaseAgeExclude:
              - "other@1.0.0"
        "#}
    );
    Ok(())
}

/// Runs sync and an upgrade's assessment over `exclusions` in a project whose integrity-only
/// lock holds `locked` and whose `.pnpmfile.cjs` leaves every origin unproven, with `admitted`
/// young, and returns the list each would write.
#[cfg(unix)]
async fn unproven_native_lists(
    exclusions: &[&str],
    locked: &[(&str, &str)],
    admitted: &[(&str, &str)],
) -> eyre::Result<(Vec<String>, Vec<String>)> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    let mut lines = vec![
        "packages: []".to_string(),
        "minimumReleaseAge: 20160".to_string(),
        "minimumReleaseAgeExclude:".to_string(),
    ];
    for entry in exclusions {
        lines.push(format!("  - {}", serde_json::to_string(entry)?));
    }
    std::fs::write(&path, lines.join("\n") + "\n")?;
    std::fs::write(root.join(".pnpmfile.cjs"), "module.exports = {}\n")?;
    let (_cache, tool) = pnpm_sync_tool_proving(&root, locked)?;
    let project = pnpm_sync_project(&root);

    let now: jiff::Timestamp = "2026-11-20T00:00:00Z".parse()?;
    let a_day_ago = Some(now.checked_sub(jiff::SignedDuration::from_hours(24))?);
    let pins: Vec<cooldown_core::JudgedPin> = locked
        .iter()
        .map(|(name, version)| cooldown_core::JudgedPin {
            name: (*name).to_string(),
            version: Version::new(*version),
            published_at: a_day_ago,
            admitted: admitted.contains(&(*name, *version)),
        })
        .collect();
    let snapshot =
        ProjectMutationJournal::capture(&root, ["pnpm-lock.yaml", "pnpm-workspace.yaml"])?
            .capture_state()?;
    let assessment = tool
        .assess_native_admissions(NativeAdmissionQuery {
            project: &project,
            pins: &pins,
            refused_at_start: &HashSet::new(),
            evaluated_at: now,
            snapshot: &snapshot,
        })
        .await?;
    let assessed = match assessment.edit {
        Some(edit) => NativeAge::parse(&String::from_utf8(edit.contents)?, &path)?
            .exclusions
            .unwrap_or_default()
            .into_vec(),
        None => NativeAge::read(&path)?
            .exclusions
            .unwrap_or_default()
            .into_vec(),
    };

    tool.write_native(&project, &pnpm_sync_policy(&[], Some(admitted)), false)
        .await?;
    let synced = NativeAge::read(&path)?
        .exclusions
        .unwrap_or_default()
        .into_vec();
    Ok((synced, assessed))
}

/// pnpm reads `foo@v1.2.3` as an exact rule, as node-semver does, so sync and an upgrade's
/// assessment judge it like any other: its version is locked and its origin unproven, so both
/// keep it as written.
#[cfg(unix)]
#[tokio::test]
async fn a_v_prefixed_exemption_is_judged_like_any_other() -> eyre::Result<()> {
    let (synced, assessed) =
        unproven_native_lists(&["foo@v1.2.3"], &[("foo", "1.2.3")], &[("foo", "1.2.3")]).await?;
    assert_eq!(synced, ["foo@v1.2.3"]);
    assert_eq!(assessed, ["foo@v1.2.3"]);
    Ok(())
}

/// pnpm reads only the first rule for a package, so `foo@2.0.0` behind `foo@1.0.0` exempts
/// nothing; pruning the stale first rule must not let it exempt the locked `foo@2.0.0`
/// cooldown never admitted, so sync and an upgrade's assessment both end with neither rule.
#[cfg(unix)]
#[tokio::test]
async fn pruning_never_activates_a_shadowed_rule() -> eyre::Result<()> {
    let before = ["foo@1.0.0", "foo@2.0.0"];
    let (synced, assessed) = unproven_native_lists(&before, &[("foo", "2.0.0")], &[]).await?;
    assert_eq!(synced, [] as [String; 0]);
    assert_eq!(assessed, [] as [String; 0]);
    let before: Vec<String> = before.iter().map(ToString::to_string).collect();
    assert!(!crate::exclusions::exempts(&before, "foo", "2.0.0"));
    Ok(())
}

/// An unscoped sync grants an admitted version against the window it writes: a 10-day-old
/// pin is mature under a 7-day window and earns no entry, while under a 14-day window it does.
#[cfg(unix)]
#[tokio::test]
async fn write_native_grants_against_the_written_window() -> eyre::Result<()> {
    for (window_days, granted) in [(7, false), (14, true)] {
        let directory = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        let path = root.join("pnpm-workspace.yaml");
        std::fs::write(&path, "packages: []\n")?;
        let mut policy = pnpm_sync_policy(&[], Some(&[("next", "16.4.6")]));
        policy.default_window = Some(cooldown_core::WindowSpec::MinAge(
            jiff::SignedDuration::from_hours(24 * window_days),
        ));
        if let Some(admitted) = policy.admitted_versions.as_mut() {
            for version in admitted {
                version.age = jiff::SignedDuration::from_hours(24 * 10);
            }
        }
        let (_cache, tool) = pnpm_sync_tool_proving(&root, &[("next", "16.4.6")])?;

        tool.write_native(&pnpm_sync_project(&root), &policy, false)
            .await?;

        let written = NativeAge::read(&path)?;
        assert_eq!(written.minutes, Some(window_days * 24 * 60));
        let expected: &[&str] = if granted { &["next@16.4.6"] } else { &[] };
        assert_eq!(
            written.exclusions.unwrap_or_default().into_vec(),
            expected,
            "{window_days}-day window"
        );
    }
    Ok(())
}

/// After a real write, an admitted version the file admits but bare pnpm here still refuses,
/// because a setting above the file replaces its window, earns one warning naming it, while
/// a dry run reports none.
#[cfg(unix)]
#[tokio::test]
async fn write_native_warns_about_an_admission_a_higher_setting_overrides() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    std::fs::write(root.join("pnpm-workspace.yaml"), "packages: []\n")?;
    let mut policy = pnpm_sync_policy(&[], Some(&[("aged", "1.0.0")]));
    if let Some(admitted) = policy.admitted_versions.as_mut() {
        for version in admitted {
            version.age = jiff::SignedDuration::from_hours(24 * 20);
        }
    }
    // The scripted pnpm also reports a 30-day effective window, as an environment variable
    // would set it over the file's 14 days.
    let (_cache, tool) = pnpm_sync_tool_routed(
        &root,
        &[("aged", "1.0.0")],
        indoc! {r#"
            echo '{"registry":"https://registry.npmjs.org/","minimumReleaseAge":43200}'; exit 0 ;;
            *"config get minimumReleaseAge "*|*"config get minimumReleaseAge") echo 43200; exit 0"#},
    )?;
    let project = pnpm_sync_project(&root);

    let dry = tool.write_native(&project, &policy, true).await?;
    assert!(
        !sync_warnings(&dry)
            .iter()
            .any(|warning| warning.message.contains("higher-precedence")),
        "{dry:?}"
    );

    let report = tool.write_native(&project, &policy, false).await?;
    let overridden: Vec<&str> = sync_warnings(&report)
        .iter()
        .map(|warning| warning.message.as_str())
        .filter(|message| message.contains("higher-precedence"))
        .collect();
    assert_eq!(overridden.len(), 1, "{report:?}");
    assert!(overridden[0].contains("aged@1.0.0"), "{overridden:?}");
    Ok(())
}

/// A longer effective window than the one sync writes keeps a grant bare pnpm here still
/// needs: a 10-day-old admitted pin keeps its exact entry under a 7-day written window while
/// an environment sets 14 days, and earns no override warning, since the entry exempts it.
#[cfg(unix)]
#[tokio::test]
async fn write_native_keeps_a_grant_a_longer_effective_window_needs() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    std::fs::write(
        &path,
        indoc! {r#"
            packages: []
            minimumReleaseAge: 10080
            minimumReleaseAgeExclude:
              - "next@16.4.6"
        "#},
    )?;
    let mut policy = pnpm_sync_policy(&[], Some(&[("next", "16.4.6")]));
    policy.default_window = Some(cooldown_core::WindowSpec::MinAge(
        jiff::SignedDuration::from_hours(24 * 7),
    ));
    if let Some(admitted) = policy.admitted_versions.as_mut() {
        for version in admitted {
            version.age = jiff::SignedDuration::from_hours(24 * 10);
        }
    }
    // The scripted pnpm reports a 14-day effective window, as an environment variable would
    // set it over the file's 7 days, and the file's exclusions as its effective ones.
    let (_cache, tool) = pnpm_sync_tool_routed(
        &root,
        &[("next", "16.4.6")],
        indoc! {r#"
            echo '{"registry":"https://registry.npmjs.org/"}'; exit 0 ;;
            *"config get minimumReleaseAge "*) echo 20160; exit 0 ;;
            *"config get minimumReleaseAgeExclude"*) echo '["next@16.4.6"]'; exit 0"#},
    )?;

    let report = tool
        .write_native(&pnpm_sync_project(&root), &policy, false)
        .await?;

    let written = NativeAge::read(&path)?;
    assert_eq!(written.minutes, Some(10080));
    assert_eq!(
        written.exclusions.unwrap_or_default().into_vec(),
        ["next@16.4.6"]
    );
    assert!(
        !sync_warnings(&report)
            .iter()
            .any(|warning| warning.message.contains("next@16.4.6")),
        "{report:?}"
    );
    Ok(())
}

/// pnpm 11 lets variables such as `pnpm_config_minimum_release_age` replace the window and
/// the list sync writes, so a real write whose pnpm then lists a zero window, another list
/// and a non-strict gate earns one warning for each.
#[cfg(unix)]
#[tokio::test]
async fn write_native_warns_about_settings_that_override_the_written_gate() -> eyre::Result<()> {
    let (_dir, root) = sync_tempdir()?;
    std::fs::write(
        root.join("pnpm-workspace.yaml"),
        indoc! {"
            packages: []
            minimumReleaseAgeExclude: []
        "},
    )?;
    let (_cache, tool) = pnpm_sync_tool_scripted(
        &root,
        &[],
        r#"echo '{"minimumReleaseAge":0,"minimumReleaseAgeExclude":["other"],"minimumReleaseAgeStrict":false}'; exit 0"#,
        "echo 'undefined'; exit 0",
    )?;

    let report = tool
        .write_native(
            &pnpm_sync_project(&root),
            &pnpm_sync_policy(&[], Some(&[])),
            false,
        )
        .await?;

    let warnings = sync_warnings(&report);
    assert!(
        warnings
            .iter()
            .all(|warning| warning.kind == DiagnosticKind::Config),
        "{warnings:?}"
    );
    let messages: Vec<&str> = warnings
        .iter()
        .map(|warning| warning.message.as_str())
        .collect();
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert!(messages[0].starts_with("pnpm applies a minimumReleaseAge of 0 minutes here, below"));
    assert!(messages[1].starts_with(
        r#"pnpm applies a minimumReleaseAgeExclude of ["other"] here, which differs from the []"#
    ));
    assert!(messages[2].starts_with("pnpm applies minimumReleaseAgeStrict = false here"));
    Ok(())
}

/// A window the listing reports unreadably, such as the fractional minutes pnpm 11 accepts,
/// leaves the other settings judged: an overridden list still earns its warning.
#[cfg(unix)]
#[tokio::test]
async fn write_native_judges_the_list_beside_an_unreadable_window() -> eyre::Result<()> {
    let (_dir, root) = sync_tempdir()?;
    std::fs::write(
        root.join("pnpm-workspace.yaml"),
        indoc! {"
            packages: []
            minimumReleaseAgeExclude: []
        "},
    )?;
    let (_cache, tool) = pnpm_sync_tool_scripted(
        &root,
        &[],
        r#"echo '{"minimumReleaseAge":0.5,"minimumReleaseAgeExclude":["other"]}'; exit 0"#,
        "echo 'undefined'; exit 0",
    )?;

    let report = tool
        .write_native(
            &pnpm_sync_project(&root),
            &pnpm_sync_policy(&[], Some(&[])),
            false,
        )
        .await?;

    let warnings = sync_warnings(&report);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0]
            .message
            .starts_with(r#"pnpm applies a minimumReleaseAgeExclude of ["other"] here"#),
        "{warnings:?}"
    );
    Ok(())
}

/// A workspace whose file sets no exclusion list still has pnpm apply the one a variable
/// such as `PNPM_CONFIG_MINIMUM_RELEASE_AGE_EXCLUDE` sets, which sync reports as inherited.
#[cfg(unix)]
#[tokio::test]
async fn write_native_warns_about_an_inherited_exclusion_list() -> eyre::Result<()> {
    let (_dir, root) = sync_tempdir()?;
    std::fs::write(root.join("pnpm-workspace.yaml"), "packages: []\n")?;
    let (_cache, tool) = pnpm_sync_tool_scripted(
        &root,
        &[],
        r#"echo '{"minimumReleaseAge":20160,"minimumReleaseAgeExclude":["foo"]}'; exit 0"#,
        "echo 'undefined'; exit 0",
    )?;

    let report = tool
        .write_native(
            &pnpm_sync_project(&root),
            &pnpm_sync_policy(&[], Some(&[])),
            false,
        )
        .await?;

    assert!(
        NativeAge::read(&root.join("pnpm-workspace.yaml"))?
            .exclusions
            .is_none()
    );
    let warnings = sync_warnings(&report);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0]
            .message
            .contains(r#"of ["foo"] here, which differs from the []"#)
            && warnings[0].message.contains("inherited"),
        "{warnings:?}"
    );
    Ok(())
}

/// A dry run that would change the file leaves pnpm reading the current one, so only a
/// window that differs from the current file's proves a setting above it: pnpm listing the
/// current seven days earns no warning, while a zero it lists earns one describing it as
/// what pnpm currently applies.
#[cfg(unix)]
#[tokio::test]
async fn a_dry_run_warns_only_about_an_override_the_old_file_proves() -> eyre::Result<()> {
    for (listed, warned) in [(10080, false), (0, true)] {
        let (_dir, root) = sync_tempdir()?;
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            indoc! {"
                packages: []
                minimumReleaseAge: 10080
            "},
        )?;
        let (_cache, tool) = pnpm_sync_tool_scripted(
            &root,
            &[],
            &format!(r#"echo '{{"minimumReleaseAge":{listed}}}'; exit 0"#),
            "echo 'undefined'; exit 0",
        )?;

        let report = tool
            .write_native(
                &pnpm_sync_project(&root),
                &pnpm_sync_policy(&[], Some(&[])),
                true,
            )
            .await?;

        std::assert_matches!(report, SyncReport::Written { .. });
        let warnings = sync_warnings(&report);
        assert_eq!(!warnings.is_empty(), warned, "{warnings:?}");
        assert!(
            warnings
                .iter()
                .all(|warning| warning.message.starts_with("pnpm currently applies")),
            "{warnings:?}"
        );
    }
    Ok(())
}

/// Sync renders the window and the list before writing either, so a list it cannot rewrite
/// safely, a quoted key here, fails the sync with the file byte for byte as it was, the
/// raised window included.
#[cfg(unix)]
#[tokio::test]
async fn write_native_writes_nothing_when_one_edit_is_refused() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    let before = indoc! {r#"
            packages: []
            minimumReleaseAge: 10080
            "minimumReleaseAgeExclude": ["legacy"]
        "#};
    std::fs::write(&path, before)?;
    let policy = pnpm_sync_policy(&[], Some(&[("next", "16.4.6")]));
    let (_cache, tool) = pnpm_sync_tool_proving(&root, &[("next", "16.4.6")])?;

    let refused = tool
        .write_native(&pnpm_sync_project(&root), &policy, false)
        .await;

    std::assert_matches!(refused, Err(CoreError::Config(_)));
    assert_eq!(std::fs::read_to_string(&path)?, before);
    Ok(())
}

/// pnpm reports a quoted window through `config get` as text, which sync reads as the minutes
/// it holds: a young admitted version of proven origin still earns its exact entry.
#[cfg(unix)]
#[tokio::test]
async fn write_native_grants_under_a_window_pnpm_reports_as_text() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    std::fs::write(
        &path,
        indoc! {r#"
            packages: []
            minimumReleaseAge: "10080"
        "#},
    )?;
    // The admitted version is a day old, so young under both the file's 7 days and the 14 days
    // sync writes.
    let policy = pnpm_sync_policy(&[], Some(&[("young", "1.0.0")]));
    let (_cache, tool) = pnpm_sync_tool_routed(
        &root,
        &[("young", "1.0.0")],
        indoc! {r#"
            echo '{"registry":"https://registry.npmjs.org/"}'; exit 0 ;;
            *"config get minimumReleaseAge "*) echo '"10080"'; exit 0"#},
    )?;

    let report = tool
        .write_native(&pnpm_sync_project(&root), &policy, false)
        .await?;

    let written = NativeAge::read(&path)?;
    assert_eq!(written.minutes, Some(20160));
    assert_eq!(
        written.exclusions.unwrap_or_default().into_vec(),
        ["young@1.0.0"],
        "{report:?}"
    );
    Ok(())
}

/// A failed query for pnpm's effective window is incomplete evidence too: sync keeps every
/// existing exact entry verbatim, adds none, and says why.
#[cfg(unix)]
#[tokio::test]
async fn write_native_keeps_exact_entries_when_the_window_query_fails() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    std::fs::write(
        &path,
        indoc! {r#"
            packages: []
            minimumReleaseAge: 20160
            minimumReleaseAgeExclude:
              - "kept@1.0.0"
              - "gone@1.0.0"
        "#},
    )?;
    let policy = pnpm_sync_policy(&[], Some(&[("kept", "1.0.0"), ("young", "1.0.0")]));
    let (_cache, tool) = pnpm_sync_tool_routed(
        &root,
        &[("kept", "1.0.0"), ("young", "1.0.0")],
        indoc! {r#"
            echo '{"registry":"https://registry.npmjs.org/"}'; exit 0 ;;
            *"config get minimumReleaseAge "*) echo 'config unreadable' >&2; exit 1"#},
    )?;

    let report = tool
        .write_native(&pnpm_sync_project(&root), &policy, false)
        .await?;

    assert_eq!(
        NativeAge::read(&path)?
            .exclusions
            .unwrap_or_default()
            .into_vec(),
        ["kept@1.0.0", "gone@1.0.0"]
    );
    assert!(
        sync_warnings(&report).iter().any(|warning| warning
            .message
            .contains("minimumReleaseAge could not be read")),
        "{report:?}"
    );
    Ok(())
}

/// A linked pnpm-workspace.yaml stays a link: sync writes through to the file it names, as a
/// plain write does, rather than replacing the link with a regular file.
#[cfg(unix)]
#[tokio::test]
async fn write_native_writes_through_a_linked_settings_file() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    std::fs::create_dir(root.join("settings"))?;
    let target = root.join("settings").join("workspace.yaml");
    std::fs::write(&target, "packages: []\n")?;
    let link = root.join("pnpm-workspace.yaml");
    std::os::unix::fs::symlink("settings/workspace.yaml", &link)?;
    let policy = pnpm_sync_policy(&["@types/*"], Some(&[]));
    let (_cache, tool) = pnpm_sync_tool()?;

    tool.write_native(&pnpm_sync_project(&root), &policy, false)
        .await?;

    assert!(std::fs::symlink_metadata(&link)?.file_type().is_symlink());
    let written = NativeAge::read(&target)?;
    assert_eq!(written.minutes, Some(20160));
    assert_eq!(
        written.exclusions.unwrap_or_default().into_vec(),
        ["@types/*"]
    );
    Ok(())
}

/// The same failure proves no origin, so an upgrade's assessment grants no admitted version,
/// while a version pnpm refused in the starting lock is granted on pnpm's verdict alone and
/// the exact entry for a version the lock no longer holds is pruned, neither of which needs
/// an origin.
#[cfg(unix)]
#[tokio::test]
async fn the_routing_failure_grants_only_what_pnpm_refused_at_the_start() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    std::fs::write(
        root.join("pnpm-workspace.yaml"),
        indoc! {r#"
            packages: []
            minimumReleaseAge: 20160
            minimumReleaseAgeExclude:
              - "gone@1.0.0"
        "#},
    )?;
    let (_cache, tool) = pnpm_sync_tool_routed(
        &root,
        &[("young", "1.0.0"), ("held", "1.0.0"), ("migrated", "1.0.0")],
        "echo 'registry unreachable' >&2; exit 1",
    )?;
    let now: jiff::Timestamp = "2026-11-20T00:00:00Z".parse()?;
    let a_day_ago = Some(now.checked_sub(jiff::SignedDuration::from_hours(24))?);
    let pins = [
        cooldown_core::JudgedPin {
            name: "young".to_string(),
            version: Version::new("1.0.0"),
            published_at: a_day_ago,
            admitted: true,
        },
        cooldown_core::JudgedPin {
            name: "held".to_string(),
            version: Version::new("1.0.0"),
            published_at: a_day_ago,
            admitted: false,
        },
    ];
    let snapshot =
        ProjectMutationJournal::capture(&root, ["pnpm-lock.yaml", "pnpm-workspace.yaml"])?
            .capture_state()?;

    let assessment = tool
        .assess_native_admissions(NativeAdmissionQuery {
            project: &pnpm_sync_project(&root),
            pins: &pins,
            refused_at_start: &HashSet::from([cooldown_core::LockedVersion {
                name: "migrated".to_string(),
                version: Version::new("1.0.0"),
            }]),
            evaluated_at: now,
            snapshot: &snapshot,
        })
        .await?;

    assert_eq!(
        assessment.grants,
        [cooldown_core::LockedVersion {
            name: "migrated".to_string(),
            version: Version::new("1.0.0"),
        }]
    );
    let edit = assessment
        .edit
        .ok_or_else(|| eyre::eyre!("the refused version is granted"))?;
    assert_eq!(
        String::from_utf8(edit.contents)?,
        indoc! {r#"
            packages: []
            minimumReleaseAge: 20160
            minimumReleaseAgeExclude:
              - "migrated@1.0.0"
        "#}
    );
    Ok(())
}

/// With complete admission evidence, sync writes the selectors pnpm reads as cooldown does,
/// keeps an admitted exact union that only an omitted selector covers, and reports each
/// omitted selector, in a dry run as in a real one.
#[cfg(unix)]
#[tokio::test]
async fn write_native_writes_only_selectors_pnpm_reads_identically() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    std::fs::write(&path, "packages: []\n")?;
    let project = pnpm_sync_project(&root);
    let policy = pnpm_sync_policy(
        &[
            "@types/{node,react}",
            "*-plugin",
            "react-?om",
            "@types/*-utils",
        ],
        Some(&[
            ("@types/node", "22.0.0"),
            ("@types/react-utils", "1.0.0"),
            ("react-dom", "19.0.0"),
        ]),
    );
    let (_cache, tool) = pnpm_sync_tool_proving(
        &root,
        &[
            ("@types/node", "22.0.0"),
            ("@types/react-utils", "1.0.0"),
            ("react-dom", "19.0.0"),
        ],
    )?;
    let omitted = ["@types/{node,react}", "react-?om"];

    // A dry run reports the write and the omissions without touching the file.
    let dry = tool.write_native(&project, &policy, true).await?;
    std::assert_matches!(dry, SyncReport::Written { .. });
    assert_eq!(omitted_selectors(&dry), omitted);
    assert_eq!(std::fs::read_to_string(&path)?, "packages: []\n");

    // The safe selectors come first; `@types/react-utils` is covered by the written
    // `@types/*-utils`, while `@types/node` and `react-dom` are covered only by omitted
    // selectors and keep their exact unions.
    let written = tool.write_native(&project, &policy, false).await?;
    std::assert_matches!(written, SyncReport::Written { .. });
    assert_eq!(omitted_selectors(&written), omitted);
    assert_eq!(
        NativeAge::read(&path)?
            .exclusions
            .unwrap_or_default()
            .into_vec(),
        [
            "*-plugin",
            "@types/*-utils",
            "@types/node@22.0.0",
            "react-dom@19.0.0"
        ]
    );

    // An unchanged second sync still reports the omissions.
    let again = tool.write_native(&project, &policy, false).await?;
    std::assert_matches!(again, SyncReport::Unchanged { .. });
    assert_eq!(omitted_selectors(&again), omitted);
    Ok(())
}

/// Without admission evidence, sync writes the safe selectors, keeps every existing exact
/// entry verbatim, and still reports the omitted selectors.
#[tokio::test]
async fn write_native_omits_unsafe_selectors_when_evaluation_fails() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    std::fs::write(
        &path,
        indoc! {r#"
            packages: []
            minimumReleaseAgeExclude:
              - "@types/{node,react}"
              - "@types/node@22.0.0"
        "#},
    )?;
    let project = pnpm_sync_project(&root);
    let policy = pnpm_sync_policy(&["@types/{node,react}", "**", "*-plugin"], None);
    let (_cache, tool) = pnpm_sync_tool()?;

    let report = tool.write_native(&project, &policy, false).await?;
    std::assert_matches!(report, SyncReport::Written { .. });
    assert_eq!(omitted_selectors(&report), ["**", "@types/{node,react}"]);
    assert_eq!(
        NativeAge::read(&path)?
            .exclusions
            .unwrap_or_default()
            .into_vec(),
        ["*-plugin", "@types/node@22.0.0"]
    );
    Ok(())
}

/// A policy whose selectors are all omitted keeps an explicit empty list, so the exclusions
/// pnpm inherits from user or global configuration stay masked; the list empties only once
/// nothing is left in it, and it stays an explicit empty list when the policy drops its
/// selectors, since removing it would expose the inherited exclusions again.
#[tokio::test]
async fn write_native_keeps_an_explicit_empty_list_for_omitted_selectors() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    // The lock holds nothing, so no exact entry is still needed.
    std::fs::write(root.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n")?;
    let project = pnpm_sync_project(&root);
    let (_cache, tool) = pnpm_sync_tool()?;
    let explicit_empty = indoc! {"
        packages: []
        minimumReleaseAge: 20160
        minimumReleaseAgeExclude: []
    "};

    // Creating the key
    std::fs::write(
        &path,
        indoc! {"
        packages: []
        minimumReleaseAge: 20160
    "},
    )?;
    let omitted_only = pnpm_sync_policy(&["react-?om"], Some(&[]));
    let created = tool.write_native(&project, &omitted_only, false).await?;
    std::assert_matches!(created, SyncReport::Written { .. });
    assert_eq!(omitted_selectors(&created), ["react-?om"]);
    assert_eq!(std::fs::read_to_string(&path)?, explicit_empty);

    // An unchanged second sync
    let again = tool.write_native(&project, &omitted_only, false).await?;
    std::assert_matches!(again, SyncReport::Unchanged { .. });
    assert_eq!(omitted_selectors(&again), ["react-?om"]);

    // Replacing an old list
    std::fs::write(
        &path,
        indoc! {r#"
            packages: []
            minimumReleaseAge: 20160
            minimumReleaseAgeExclude:
              - "react-?om"
              - "react-dom@19.0.0"
        "#},
    )?;
    tool.write_native(&project, &omitted_only, false).await?;
    assert_eq!(std::fs::read_to_string(&path)?, explicit_empty);

    // Preserved exact unions keep the list non-empty when evaluation fails.
    std::fs::write(
        &path,
        indoc! {r#"
            packages: []
            minimumReleaseAge: 20160
            minimumReleaseAgeExclude:
              - "react-dom@19.0.0"
        "#},
    )?;
    let unevaluated = pnpm_sync_policy(&["react-?om"], None);
    std::assert_matches!(
        tool.write_native(&project, &unevaluated, false).await?,
        SyncReport::Unchanged { .. }
    );
    assert_eq!(
        NativeAge::read(&path)?
            .exclusions
            .unwrap_or_default()
            .into_vec(),
        ["react-dom@19.0.0"]
    );

    // Without selectors the explicit empty list is kept as it is.
    std::fs::write(&path, explicit_empty)?;
    let no_selectors = pnpm_sync_policy(&[], Some(&[]));
    let kept = tool.write_native(&project, &no_selectors, false).await?;
    std::assert_matches!(kept, SyncReport::Unchanged { .. });
    assert_eq!(omitted_selectors(&kept), [] as [String; 0]);
    assert_eq!(std::fs::read_to_string(&path)?, explicit_empty);
    Ok(())
}

/// With a writable window, a policy that names no selector empties an existing list to an
/// explicit `[]` rather than removing it, which would let an inherited `["*"]` exempt every
/// package; an absent key with nothing withheld or omitted stays absent.
#[tokio::test]
async fn write_native_never_removes_an_existing_list() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    let project = pnpm_sync_project(&root);
    let (_cache, tool) = pnpm_sync_tool()?;
    let no_selectors = pnpm_sync_policy(&[], Some(&[]));

    // An existing list
    std::fs::write(
        &path,
        indoc! {r#"
            packages: []
            minimumReleaseAge: 20160
            minimumReleaseAgeExclude:
              - "foo"
        "#},
    )?;
    let emptied = tool.write_native(&project, &no_selectors, false).await?;
    std::assert_matches!(emptied, SyncReport::Written { .. });
    let explicit_empty = indoc! {"
        packages: []
        minimumReleaseAge: 20160
        minimumReleaseAgeExclude: []
    "};
    assert_eq!(std::fs::read_to_string(&path)?, explicit_empty);
    let again = tool.write_native(&project, &no_selectors, false).await?;
    std::assert_matches!(again, SyncReport::Unchanged { .. });

    // An absent key
    std::fs::write(&path, "packages: []\n")?;
    tool.write_native(&project, &no_selectors, false).await?;
    let written = std::fs::read_to_string(&path)?;
    assert_eq!(NativeAge::read(&path)?.minutes, Some(20160), "{written}");
    assert!(
        !written.contains("minimumReleaseAgeExclude"),
        "an absent key stays absent: {written}"
    );
    Ok(())
}

/// A window pnpm reads from quoted text is synchronized like an integer one: sync rewrites it as
/// the policy's minute count and still empties the exclusions the policy no longer grants.
#[tokio::test]
async fn write_native_syncs_a_quoted_window() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    let project = pnpm_sync_project(&root);
    let (_cache, tool) = pnpm_sync_tool()?;
    std::fs::write(
        &path,
        indoc! {r#"
            packages: []
            minimumReleaseAge: "10080"
            minimumReleaseAgeExclude:
              - "foo"
        "#},
    )?;

    let report = tool
        .write_native(&project, &pnpm_sync_policy(&[], Some(&[])), false)
        .await?;

    std::assert_matches!(report, SyncReport::Written { .. });
    let synced = indoc! {"
        packages: []
        minimumReleaseAge: 20160
        minimumReleaseAgeExclude: []
    "};
    assert_eq!(std::fs::read_to_string(&path)?, synced);
    Ok(())
}

/// pnpm's minute count rounds a partial minute up, so the native gate never undercuts the
/// window: 90 seconds is written as 2 minutes and 30 seconds as 1, without a warning.
#[tokio::test]
async fn write_native_rounds_a_partial_minute_up() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    let project = pnpm_sync_project(&root);
    let (_cache, tool) = pnpm_sync_tool()?;
    for (seconds, minutes) in [(90, 2), (30, 1)] {
        std::fs::write(&path, "packages: []\n")?;
        let mut policy = pnpm_sync_policy(&[], Some(&[]));
        policy.default_window = Some(cooldown_core::WindowSpec::MinAge(
            jiff::SignedDuration::from_secs(seconds),
        ));

        let report = tool.write_native(&project, &policy, false).await?;

        std::assert_matches!(&report, SyncReport::Written { .. }, "{seconds}s");
        assert_eq!(sync_warnings(&report), [], "{seconds}s");
        assert_eq!(NativeAge::read(&path)?.minutes, Some(minutes), "{seconds}s");
    }
    Ok(())
}

/// A freeze still gates, so leaving `minimumReleaseAge` as it is comes with a `config`
/// warning, while an opt-out, which gates nothing, leaves it silently.
#[tokio::test]
async fn write_native_warns_when_a_freeze_leaves_the_window() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    let original = indoc! {"
        packages: []
        minimumReleaseAge: 10080
    "};
    std::fs::write(&path, original)?;
    let project = pnpm_sync_project(&root);
    let (_cache, tool) = pnpm_sync_tool()?;
    let mut policy = pnpm_sync_policy(&[], Some(&[]));

    policy.default_window = Some(cooldown_core::WindowSpec::Freeze(
        "2026-10-31T00:00:00Z".parse()?,
    ));
    let frozen = tool.write_native(&project, &policy, false).await?;
    std::assert_matches!(frozen, SyncReport::Unchanged { .. });
    assert_eq!(
        sync_warnings(&frozen),
        [Diagnostic::new(
            DiagnosticKind::Config,
            "the default window is a freeze at 2026-10-31T00:00:00Z, which pnpm's rolling \
                 minimumReleaseAge cannot express, so sync leaves minimumReleaseAge as it is",
        )]
    );

    policy.default_window = Some(cooldown_core::WindowSpec::Latest);
    let opted_out = tool.write_native(&project, &policy, false).await?;
    assert_eq!(sync_warnings(&opted_out), []);
    assert_eq!(std::fs::read_to_string(&path)?, original);
    Ok(())
}

/// Under a freeze-only policy, cleanup keeps an existing explicit empty list and empties a
/// pruned `["foo"]` to `[]`, so an inherited `["*"]` never becomes active; an absent key with
/// nothing withheld or omitted stays absent.
#[tokio::test]
async fn write_native_cleanup_never_removes_an_existing_list() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    let project = pnpm_sync_project(&root);
    let (_cache, tool) = pnpm_sync_tool()?;
    let mut freeze_only = pnpm_sync_policy(&[], Some(&[]));
    freeze_only.default_window = Some(cooldown_core::WindowSpec::Freeze(
        "2026-10-31T00:00:00Z".parse()?,
    ));
    let explicit_empty = indoc! {"
        packages: []
        minimumReleaseAge: 10080
        minimumReleaseAgeExclude: []
    "};

    // An existing explicit empty list
    std::fs::write(&path, explicit_empty)?;
    let kept = tool.write_native(&project, &freeze_only, false).await?;
    std::assert_matches!(kept, SyncReport::Unchanged { .. });
    assert_eq!(std::fs::read_to_string(&path)?, explicit_empty);

    // A list the cleanup empties
    std::fs::write(
        &path,
        indoc! {r#"
            packages: []
            minimumReleaseAge: 10080
            minimumReleaseAgeExclude:
              - "foo"
        "#},
    )?;
    let emptied = tool.write_native(&project, &freeze_only, false).await?;
    std::assert_matches!(emptied, SyncReport::Written { .. });
    assert_eq!(std::fs::read_to_string(&path)?, explicit_empty);
    let again = tool.write_native(&project, &freeze_only, false).await?;
    std::assert_matches!(again, SyncReport::Unchanged { .. });

    // An absent key
    let absent = indoc! {"
        packages: []
        minimumReleaseAge: 10080
    "};
    std::fs::write(&path, absent)?;
    let untouched = tool.write_native(&project, &freeze_only, false).await?;
    std::assert_matches!(untouched, SyncReport::Unchanged { .. });
    assert_eq!(std::fs::read_to_string(&path)?, absent);
    Ok(())
}

/// A window pnpm cannot express leaves `minimumReleaseAge` alone and still reports omitted
/// selectors; an omitted selector adds an explicit empty list, masking inherited exclusions,
/// while a policy whose selectors are all written leaves the file untouched.
#[tokio::test]
async fn write_native_reports_omitted_selectors_when_the_window_is_not_written() -> eyre::Result<()>
{
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    std::fs::write(&path, "packages: []\n")?;
    let project = pnpm_sync_project(&root);
    let (_cache, tool) = pnpm_sync_tool()?;

    let mut written_only = pnpm_sync_policy(&["*-plugin"], Some(&[]));
    written_only.default_window = Some(cooldown_core::WindowSpec::Latest);
    let untouched = tool.write_native(&project, &written_only, false).await?;
    std::assert_matches!(untouched, SyncReport::Unchanged { .. });
    assert_eq!(std::fs::read_to_string(&path)?, "packages: []\n");

    let mut policy = pnpm_sync_policy(&["[!a-c]*", "*-plugin"], Some(&[]));
    policy.default_window = Some(cooldown_core::WindowSpec::Latest);
    let report = tool.write_native(&project, &policy, false).await?;
    std::assert_matches!(report, SyncReport::Written { .. });
    assert_eq!(omitted_selectors(&report), ["[!a-c]*"]);
    assert_eq!(
        std::fs::read_to_string(&path)?,
        indoc! {"
            packages: []
            minimumReleaseAgeExclude: []
        "}
    );
    Ok(())
}

/// A 14-day policy that withholds `withheld` and exempts nothing package-wide.
fn pnpm_withholding_policy(withheld: &[&str], admitted: Option<&[(&str, &str)]>) -> ResolvedPolicy {
    let mut policy = pnpm_sync_policy(&[], admitted);
    policy.withheld_exemptions = withheld.iter().map(ToString::to_string).collect();
    policy
}

/// A withheld selector replaces an existing package-wide entry with an explicit empty list,
/// so inherited exclusions stay masked, and each sync names it in a warning that says why.
#[tokio::test]
async fn write_native_withholds_a_selector_behind_an_explicit_empty_list() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    std::fs::write(
        &path,
        indoc! {r#"
            packages: []
            minimumReleaseAge: 20160
            minimumReleaseAgeExclude:
              - "@corp/*"
        "#},
    )?;
    let project = pnpm_sync_project(&root);
    let policy = pnpm_withholding_policy(&["@corp/*"], Some(&[]));
    let (_cache, tool) = pnpm_sync_tool()?;

    let written = tool.write_native(&project, &policy, false).await?;
    std::assert_matches!(written, SyncReport::Written { .. });
    assert_eq!(omitted_selectors(&written), ["@corp/*"]);
    let SyncReport::Written { warnings, .. } = &written else {
        eyre::bail!("expected a written report: {written:?}");
    };
    assert!(
        warnings.iter().all(|warning| warning
            .message
            .contains("cannot prove that every release `@corp/*` matches is exempt")),
        "{warnings:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&path)?,
        indoc! {"
            packages: []
            minimumReleaseAge: 20160
            minimumReleaseAgeExclude: []
        "}
    );

    // A second sync is unchanged and still names the withheld selector.
    let again = tool.write_native(&project, &policy, false).await?;
    std::assert_matches!(again, SyncReport::Unchanged { .. });
    assert_eq!(omitted_selectors(&again), ["@corp/*"]);
    Ok(())
}

/// The young locked versions cooldown admits under a withheld selector are written as exact
/// unions instead of the package-wide entry, and a re-sync leaves them unchanged.
#[cfg(unix)]
#[tokio::test]
async fn write_native_admits_exact_versions_under_a_withheld_selector() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    std::fs::write(&path, "packages: []\n")?;
    let project = pnpm_sync_project(&root);
    let policy = pnpm_withholding_policy(
        &["@corp/*"],
        Some(&[("@corp/ui", "2.0.0"), ("@corp/ui", "1.0.0")]),
    );
    let (_cache, tool) =
        pnpm_sync_tool_proving(&root, &[("@corp/ui", "2.0.0"), ("@corp/ui", "1.0.0")])?;

    let written = tool.write_native(&project, &policy, false).await?;
    std::assert_matches!(written, SyncReport::Written { .. });
    assert_eq!(omitted_selectors(&written), ["@corp/*"]);
    assert_eq!(
        NativeAge::read(&path)?
            .exclusions
            .unwrap_or_default()
            .into_vec(),
        ["@corp/ui@1.0.0||2.0.0"]
    );
    let again = tool.write_native(&project, &policy, false).await?;
    std::assert_matches!(again, SyncReport::Unchanged { .. });
    Ok(())
}

/// `sync` exempts an admitted version only by the rule an upgrade grants by: one the lock
/// does not prove came from the public registry, and one already mature under the window
/// sync writes, earn no exact entry.
#[cfg(unix)]
#[tokio::test]
async fn write_native_exempts_only_young_versions_of_proven_origin() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    std::fs::write(&path, "packages: []\n")?;
    let project = pnpm_sync_project(&root);
    let mut policy = pnpm_sync_policy(
        &[],
        Some(&[
            ("young", "1.0.0"),
            ("unlocked", "1.0.0"),
            ("mature", "1.0.0"),
        ]),
    );
    if let Some(admitted) = policy.admitted_versions.as_mut()
        && let Some(mature) = admitted
            .iter_mut()
            .find(|admitted| admitted.name == "mature")
    {
        mature.age = jiff::SignedDuration::from_hours(24 * 30);
    }
    let (_cache, tool) = pnpm_sync_tool_proving(&root, &[("young", "1.0.0"), ("mature", "1.0.0")])?;

    let report = tool.write_native(&project, &policy, false).await?;

    assert_eq!(
        NativeAge::read(&path)?
            .exclusions
            .unwrap_or_default()
            .into_vec(),
        ["young@1.0.0"]
    );
    // Only the young version left out is worth a warning, since pnpm keeps refusing it.
    let warned: Vec<&str> = sync_warnings(&report)
        .iter()
        .map(|warning| warning.message.as_str())
        .collect();
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(warned[0].contains("`unlocked@1.0.0`"), "{warned:?}");
    Ok(())
}

/// Without admission evidence, a withheld selector's old package-wide entry is still dropped
/// while the existing exact entries survive verbatim.
#[tokio::test]
async fn write_native_drops_a_withheld_selector_when_evaluation_fails() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    std::fs::write(
        &path,
        indoc! {r#"
            packages: []
            minimumReleaseAge: 20160
            minimumReleaseAgeExclude:
              - "@corp/*"
              - "@corp/ui@1.0.0"
        "#},
    )?;
    let project = pnpm_sync_project(&root);
    let policy = pnpm_withholding_policy(&["@corp/*"], None);
    let (_cache, tool) = pnpm_sync_tool()?;

    let written = tool.write_native(&project, &policy, false).await?;
    std::assert_matches!(written, SyncReport::Written { .. });
    assert_eq!(omitted_selectors(&written), ["@corp/*"]);
    assert_eq!(
        NativeAge::read(&path)?
            .exclusions
            .unwrap_or_default()
            .into_vec(),
        ["@corp/ui@1.0.0"]
    );
    Ok(())
}

/// A window pnpm cannot express leaves `minimumReleaseAge` as it is, yet the broad entry of a
/// withheld selector is still dropped, since that stale window keeps gating: otherwise `["*"]`
/// would keep admitting brand-new majors cooldown holds back.
/// Exact entries survive verbatim, and the list empties to an explicit `[]`.
#[tokio::test]
async fn write_native_prunes_a_withheld_entry_when_the_window_is_not_written() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    let project = pnpm_sync_project(&root);
    let (_cache, tool) = pnpm_sync_tool()?;
    let freeze = cooldown_core::WindowSpec::Freeze("2026-01-01T00:00:00Z".parse()?);
    for window in [cooldown_core::WindowSpec::Latest, freeze] {
        std::fs::write(
            &path,
            indoc! {r#"
                packages: []
                minimumReleaseAge: 10080
                minimumReleaseAgeExclude:
                  - "*"
                  - "@corp/ui@1.0.0"
            "#},
        )?;
        let mut policy = pnpm_withholding_policy(&["*"], Some(&[]));
        policy.default_window = Some(window.clone());

        // A dry run reports the cleanup without touching the file.
        let dry = tool.write_native(&project, &policy, true).await?;
        std::assert_matches!(dry, SyncReport::Written { .. }, "{window:?}");

        let written = tool.write_native(&project, &policy, false).await?;
        std::assert_matches!(written, SyncReport::Written { .. }, "{window:?}");
        assert_eq!(omitted_selectors(&written), ["*"]);
        assert_eq!(
            std::fs::read_to_string(&path)?,
            indoc! {r#"
                packages: []
                minimumReleaseAge: 10080
                minimumReleaseAgeExclude:
                  - "@corp/ui@1.0.0"
            "#},
            "{window:?}"
        );
        let again = tool.write_native(&project, &policy, false).await?;
        std::assert_matches!(again, SyncReport::Unchanged { .. }, "{window:?}");
    }

    // A list holding only the withheld entry becomes an explicit empty list.
    std::fs::write(
        &path,
        indoc! {r#"
            packages: []
            minimumReleaseAge: 10080
            minimumReleaseAgeExclude:
              - "*"
        "#},
    )?;
    let mut policy = pnpm_withholding_policy(&["*"], Some(&[]));
    policy.default_window = Some(cooldown_core::WindowSpec::Latest);
    tool.write_native(&project, &policy, false).await?;
    assert_eq!(
        std::fs::read_to_string(&path)?,
        indoc! {"
            packages: []
            minimumReleaseAge: 10080
            minimumReleaseAgeExclude: []
        "}
    );
    Ok(())
}

/// Without a writable window, the cleanup keeps written selectors and drops omitted and
/// withheld ones.
#[tokio::test]
async fn write_native_prunes_unwritten_selectors_when_the_window_is_not_written() -> eyre::Result<()>
{
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    let project = pnpm_sync_project(&root);
    let (_cache, tool) = pnpm_sync_tool()?;
    let mut policy = pnpm_sync_policy(&["react-?om", "*-plugin"], Some(&[]));
    policy.default_window = Some(cooldown_core::WindowSpec::Latest);
    policy.withheld_exemptions = vec!["@corp/*".to_string()];
    std::fs::write(
        &path,
        indoc! {r#"
            packages: []
            minimumReleaseAgeExclude:
              - "*-plugin"
              - "react-?om"
              - "@corp/*"
        "#},
    )?;

    let pruned = tool.write_native(&project, &policy, false).await?;

    std::assert_matches!(pruned, SyncReport::Written { .. });
    assert_eq!(omitted_selectors(&pruned), ["@corp/*", "react-?om"]);
    assert_eq!(
        NativeAge::read(&path)?
            .exclusions
            .unwrap_or_default()
            .into_vec(),
        ["*-plugin"]
    );
    Ok(())
}

/// Under a freeze, a withheld selector masks inherited exclusions with an explicit empty list
/// even where the key, or the whole file, was absent, as a sync with a writable window would,
/// and a re-sync leaves it unchanged.
#[tokio::test]
async fn write_native_masks_inherited_exclusions_when_the_window_is_not_written() -> eyre::Result<()>
{
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    let project = pnpm_sync_project(&root);
    let (_cache, tool) = pnpm_sync_tool()?;
    let mut policy = pnpm_withholding_policy(&["@corp/*"], Some(&[]));
    policy.default_window = Some(cooldown_core::WindowSpec::Freeze(
        "2026-10-31T00:00:00Z".parse()?,
    ));

    // An absent key
    std::fs::write(
        &path,
        indoc! {"
            packages: []
            minimumReleaseAge: 10080
        "},
    )?;
    let written = tool.write_native(&project, &policy, false).await?;
    std::assert_matches!(written, SyncReport::Written { .. });
    assert_eq!(omitted_selectors(&written), ["@corp/*"]);
    assert_eq!(
        std::fs::read_to_string(&path)?,
        indoc! {"
            packages: []
            minimumReleaseAge: 10080
            minimumReleaseAgeExclude: []
        "}
    );
    let again = tool.write_native(&project, &policy, false).await?;
    std::assert_matches!(again, SyncReport::Unchanged { .. });

    // An absent file
    std::fs::remove_file(&path)?;
    tool.write_native(&project, &policy, false).await?;
    assert_eq!(
        std::fs::read_to_string(&path)?,
        "minimumReleaseAgeExclude: []\n"
    );
    Ok(())
}

/// A scalar setting is read one rule per character, as pnpm reads it, unless pnpm may expand
/// an environment variable in it first, which leaves it alone.
#[tokio::test]
async fn write_native_prunes_a_scalar_setting_only_when_it_can_read_it() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    let project = pnpm_sync_project(&root);
    let (_cache, tool) = pnpm_sync_tool()?;
    let mut policy = pnpm_withholding_policy(&["*"], Some(&[]));
    policy.default_window = Some(cooldown_core::WindowSpec::Latest);

    let expanded = indoc! {r#"
        packages: []
        minimumReleaseAgeExclude: "${EXEMPT}"
    "#};
    std::fs::write(&path, expanded)?;
    let untouched = tool.write_native(&project, &policy, false).await?;
    std::assert_matches!(untouched, SyncReport::Unchanged { .. });
    assert_eq!(std::fs::read_to_string(&path)?, expanded);

    std::fs::write(
        &path,
        indoc! {r#"
            packages: []
            minimumReleaseAgeExclude: "*"
        "#},
    )?;
    tool.write_native(&project, &policy, false).await?;
    assert_eq!(
        std::fs::read_to_string(&path)?,
        indoc! {"
            packages: []
            minimumReleaseAgeExclude: []
        "}
    );
    Ok(())
}

/// Pruning keeps every version-qualified rule in any spelling pnpm accepts, so no version moves
/// between rules: `foo@v1.0.0` keeps shadowing `foo@2.0.0`, and an exact rule keeps shadowing
/// the name-wide rule after it, which goes.
#[tokio::test]
async fn write_native_pruning_keeps_every_version_qualified_rule() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    let project = pnpm_sync_project(&root);
    let (_cache, tool) = pnpm_sync_tool()?;
    let mut policy = pnpm_withholding_policy(&["@corp/*"], Some(&[]));
    policy.default_window = Some(cooldown_core::WindowSpec::Freeze(
        "2026-10-31T00:00:00Z".parse()?,
    ));
    std::fs::write(
        &path,
        indoc! {r#"
            packages: []
            minimumReleaseAge: 10080
            minimumReleaseAgeExclude:
              - "foo@v1.0.0"
              - "foo@2.0.0"
              - "bar@1.0.0 || 2.0.0"
              - "baz@1.0.0"
              - "baz"
              - "@corp/*"
        "#},
    )?;
    let before = NativeAge::read(&path)?
        .exclusions
        .unwrap_or_default()
        .into_vec();

    tool.write_native(&project, &policy, false).await?;

    let after = NativeAge::read(&path)?
        .exclusions
        .unwrap_or_default()
        .into_vec();
    assert_eq!(
        after,
        ["foo@v1.0.0", "foo@2.0.0", "bar@1.0.0 || 2.0.0", "baz@1.0.0"]
    );
    for name in ["foo", "bar", "baz", "@corp/ui"] {
        for version in ["1.0.0", "2.0.0", "3.0.0"] {
            assert!(
                !crate::exclusions::exempts(&after, name, version)
                    || crate::exclusions::exempts(&before, name, version),
                "pruning widened {name}@{version}"
            );
        }
    }
    Ok(())
}

/// Withheld selectors are reported before omitted ones, and both keep the list explicit.
#[tokio::test]
async fn write_native_reports_withheld_and_omitted_selectors() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("pnpm-workspace.yaml");
    std::fs::write(&path, "packages: []\n")?;
    let project = pnpm_sync_project(&root);
    let mut policy = pnpm_sync_policy(&["react-?om", "*-plugin"], Some(&[]));
    policy.withheld_exemptions = vec!["@corp/*".to_string()];
    let (_cache, tool) = pnpm_sync_tool()?;

    let written = tool.write_native(&project, &policy, false).await?;
    assert_eq!(omitted_selectors(&written), ["@corp/*", "react-?om"]);
    assert_eq!(
        NativeAge::read(&path)?
            .exclusions
            .unwrap_or_default()
            .into_vec(),
        ["*-plugin"]
    );
    Ok(())
}

fn tool() -> NpmTool<Npm> {
    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    NpmTool::from_http(
        SharedHttp::new(cache_dir.path(), cooldown_registry::HttpOptions::default()).expect("http"),
    )
}

#[tokio::test]
async fn dependencies_split_direct_from_transitive() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
    std::fs::write(
        root.join("package.json"),
        r#"{ "dependencies": { "lodash": "4.17.15" } }"#,
    )
    .expect("write manifest");
    let lock_json = indoc! {r#"
        {
            "lockfileVersion": 3,
            "packages": {
                "": { "version": "0.1.0", "dependencies": { "lodash": "4.17.15" } },
                "node_modules/lodash": { "version": "4.17.15", "integrity": "sha512-lodash" },
                "node_modules/ms": { "version": "2.1.3" }
            }
        }"#};
    std::fs::write(root.join("package-lock.json"), lock_json).expect("write lock");
    let project = Project {
        root: root.clone(),
        kind: Npm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };

    let direct = tool()
        .dependencies(&project, DepScope::Direct)
        .await
        .expect("direct deps");
    assert_eq!(direct.len(), 1);
    assert_eq!(direct[0].package.name, "lodash");
    assert!(direct[0].direct);
    assert_eq!(direct[0].package.registry.as_deref(), Some(NPM));

    let graph = tool()
        .dependencies(&project, DepScope::Graph)
        .await
        .expect("graph deps");
    assert_eq!(graph.len(), 2); // lodash (direct) + ms (transitive)
    // `ms` has no record of where it comes from.
    assert!(
        graph
            .iter()
            .any(|d| d.package.name == "ms" && !d.direct && d.package.registry.is_none())
    );
}

/// Advisory identity needs the lock entry's own `resolved` URL to name the public registry:
/// a private-registry URL or a missing record grants nothing. Only the decline direction is
/// asserted here — it holds whatever npm configuration the host machine carries, since
/// ambient config can only veto further, never grant. The grant chain is pinned by the
/// hermetic `npmrc::advisory_identity` tests.
#[tokio::test]
async fn advisory_identity_requires_a_public_resolved_url() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
    std::fs::write(
        root.join("package.json"),
        r#"{ "dependencies": { "lodash": "4.17.15" } }"#,
    )
    .expect("write manifest");
    let lock_json = indoc! {r#"
        {
            "lockfileVersion": 3,
            "packages": {
                "": { "version": "0.1.0", "dependencies": { "lodash": "4.17.15" } },
                "node_modules/lodash": { "version": "4.17.15", "resolved": "https://npm.corp.example/lodash/-/lodash-4.17.15.tgz" },
                "node_modules/ms": { "version": "2.1.3" }
            }
        }"#};
    std::fs::write(root.join("package-lock.json"), lock_json).expect("write lock");
    let project = Project {
        root: root.clone(),
        kind: Npm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };

    let graph = tool()
        .dependencies(&project, DepScope::Graph)
        .await
        .expect("graph deps");
    let identity_of = |name: &str| {
        graph
            .iter()
            .find(|dep| dep.package.name == name)
            .expect("dep")
            .advisory_identity
            .clone()
    };
    assert_eq!(
        identity_of("lodash"),
        None,
        "a private-registry resolved URL proves the wrong origin"
    );
    assert_eq!(
        identity_of("ms"),
        None,
        "an entry without a resolved record carries no origin evidence"
    );
}

/// One row stands for every copy of a release, and its age is known only when each copy is the
/// public one: a second copy never passes on what the first one proves.
#[tokio::test]
async fn a_row_is_public_only_when_every_copy_is() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    std::fs::write(root.join("package.json"), "{}")?;
    std::fs::write(
        root.join("package-lock.json"),
        indoc! {r#"
            {
                "lockfileVersion": 3,
                "packages": {
                    "node_modules/mixed": { "version": "1.0.0", "integrity": "sha512-public" },
                    "node_modules/a/node_modules/mixed": { "version": "1.0.0", "integrity": "sha512-private" },
                    "node_modules/foreign": { "version": "1.0.0", "resolved": "https://registry.npmjs.org/foreign/-/foreign-1.0.0.tgz" },
                    "node_modules/a/node_modules/foreign": { "version": "1.0.0", "resolved": "https://npm.corp.example/foreign/-/foreign-1.0.0.tgz" },
                    "node_modules/public": { "version": "1.0.0", "resolved": "https://registry.npmjs.org/public/-/public-1.0.0.tgz" }
                }
            }"#},
    )?;
    let project = Project::detected(root.clone(), Npm::ID, root.join("package.json"));

    let deps = tool().dependencies(&project, DepScope::Graph).await?;
    let row = |name: &str| {
        deps.iter()
            .find(|dep| dep.package.name == name)
            .ok_or_else(|| eyre::eyre!("no row for {name}"))
    };

    // Both files are recorded, for the registry to compare with its own
    let files: Vec<&str> = row("mixed")?
        .artifacts
        .iter()
        .map(|cooldown_core::ArtifactId(integrity)| integrity.as_str())
        .collect();
    assert_eq!(files.len(), 2, "{files:?}");
    // Without an integrity, the URL of each copy decides
    assert_eq!(row("foreign")?.package.registry, None);
    assert_eq!(row("public")?.package.registry.as_deref(), Some(NPM));
    Ok(())
}

/// A dependency as `dependencies()` would grant it: identity present, everything else
/// minimal — the confirmation hook's input. Unix-only because every consumer fakes the
/// manager binary with a script, which needs unix permission bits.
#[cfg(unix)]
fn granted_dep(name: &str) -> Dependency {
    Dependency {
        package: PackageId::new(Npm::ID, name.to_string(), Some(NPM.to_string())),
        advisory_identity: Some(name.to_string()),
        current: cooldown_core::Version::new("1.0.0".to_string()),
        current_quality: cooldown_core::ReleaseQuality::Stable,
        direct: true,
        artifacts: Vec::new(),
        graph_floor: None,
        graph_ceiling: None,
        declared_bound: None,
        members: Vec::new(),
        pinned: false,
        hold_edges: Vec::new(),
    }
}

#[cfg(unix)]
fn effective_config_script(root: &Utf8Path, body: &str) -> Utf8PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let script = root.join("fake-npm.sh");
    std::fs::write(
        &script,
        formatdoc! {"
        #!/bin/sh
        {body}
    "},
    )
    .expect("write script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod script");
    script
}

/// Confirmation asks the manager binary for its *effective* configuration — the merge of
/// layers (global, builtin) no file walk can locate — and withholds exactly the identities
/// it reroutes; a query that fails withholds them all, since unknown routing must not pass
/// as none.
#[cfg(unix)]
#[tokio::test]
async fn confirmation_withholds_identities_the_effective_registry_reroutes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
    let script = effective_config_script(
        &root,
        r#"echo '{"registry":"https://registry.npmjs.org/","@corp:registry":"https://npm.corp.example/"}'"#,
    );
    let mut npm = tool();
    npm.cmd = crate::nodecmd::NodeCmd::with_bin(script.as_str());
    let project = Project {
        root: root.clone(),
        kind: Npm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    let mut deps = vec![granted_dep("lodash"), granted_dep("@corp/api")];

    npm.confirm_advisory_identities(&project, &mut deps).await;
    assert_eq!(deps[0].advisory_identity.as_deref(), Some("lodash"));
    assert_eq!(
        deps[1].advisory_identity, None,
        "the effective scope routing vetoes what the lock granted"
    );

    // A failing query is asked once (memoized) and withholds everything.
    let script = effective_config_script(&root, "exit 1");
    let mut failing = tool();
    failing.cmd = crate::nodecmd::NodeCmd::with_bin(script.as_str());
    let mut deps = vec![granted_dep("lodash")];
    failing
        .confirm_advisory_identities(&project, &mut deps)
        .await;
    assert_eq!(
        deps[0].advisory_identity, None,
        "unknown routing must not pass as none"
    );
}

/// yarn classic offers no reliable effective-config query and merges `.yarnrc` files up the
/// directory tree, so its identities never survive confirmation — without spawning anything.
#[cfg(unix)]
#[tokio::test]
async fn yarn_identities_never_survive_confirmation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
    let cache = tempfile::tempdir().expect("cache");
    let mut tool: NpmTool<crate::lock::Yarn> = NpmTool::from_http(
        SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default()).expect("http"),
    );
    // A binary that must never run: confirmation for yarn decides without asking.
    tool.cmd = crate::nodecmd::NodeCmd::with_bin(root.join("absent-yarn").as_str());
    let project = Project {
        root: root.clone(),
        kind: crate::lock::Yarn::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    let mut deps = vec![granted_dep("lodash")];

    tool.confirm_advisory_identities(&project, &mut deps).await;
    assert_eq!(deps[0].advisory_identity, None);
}

fn pnpm_tool() -> NpmTool<crate::lock::Pnpm> {
    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    NpmTool::from_http(
        SharedHttp::new(cache_dir.path(), cooldown_registry::HttpOptions::default()).expect("http"),
    )
}

/// A lock whose `ms` has two bindings, which [`PNPM_BINDINGS_AFTER`] converges.
const PNPM_BINDINGS_BEFORE: &str = indoc! {"
        lockfileVersion: '9.0'

        importers:

          .:
            dependencies:
              a:
                specifier: ^1.0.0
                version: 1.0.0
              b:
                specifier: ^1.0.0
                version: 1.0.0

        packages:

          a@1.0.0:
            resolution: {integrity: sha512-a}

          b@1.0.0:
            resolution: {integrity: sha512-b}

          ms@2.1.2:
            resolution: {integrity: sha512-m}

          ms@2.1.3:
            resolution: {integrity: sha512-n}

        snapshots:

          a@1.0.0:
            dependencies:
              ms: 2.1.2

          b@1.0.0:
            dependencies:
              ms: 2.1.3

          ms@2.1.2: {}

          ms@2.1.3: {}
"};

/// [`PNPM_BINDINGS_BEFORE`] with `a` moved, both `ms` bindings on 2.1.4, and `debug` added.
const PNPM_BINDINGS_AFTER: &str = indoc! {"
        lockfileVersion: '9.0'

        importers:

          .:
            dependencies:
              a:
                specifier: ^1.0.0
                version: 1.1.0
              b:
                specifier: ^1.0.0
                version: 1.0.0

        packages:

          a@1.1.0:
            resolution: {integrity: sha512-c}

          b@1.0.0:
            resolution: {integrity: sha512-b}

          debug@4.0.0:
            resolution: {integrity: sha512-d}

          ms@2.1.4:
            resolution: {integrity: sha512-o}

        snapshots:

          a@1.1.0:
            dependencies:
              debug: 4.0.0
              ms: 2.1.4

          b@1.0.0:
            dependencies:
              ms: 2.1.4

          debug@4.0.0: {}

          ms@2.1.4: {}
"};

/// The comparison of two images of a pnpm lock pairs each requirement that went on: the
/// importer's `a`, the surviving `b@1.0.0`'s `ms`, and the `ms` binding of `a@1.0.0`, which
/// became `a@1.1.0`, all move, while `debug` joined the lock and is no move of anything.
/// Every record that left or arrived is a release, each move's ends among them.
#[test]
fn pnpm_compare_lock_pairs_each_continuing_requirement() -> color_eyre::eyre::Result<()> {
    let project = Project {
        root: Utf8PathBuf::from("/workspace"),
        kind: crate::lock::Pnpm::ID,
        manifest: Utf8PathBuf::from("/workspace/package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    let image = |lock: &str, manifest: Option<&str>| {
        FileImages::from([
            (
                Utf8PathBuf::from("pnpm-lock.yaml"),
                Some(lock.as_bytes().to_vec()),
            ),
            (
                Utf8PathBuf::from("package.json"),
                manifest.map(|manifest| manifest.as_bytes().to_vec()),
            ),
        ])
    };
    let npm = |name: &str| PackageId::new(crate::lock::Pnpm::ID, name, Some(NPM.to_string()));

    let comparison = pnpm_tool().compare_lock(
        &project,
        &image(PNPM_BINDINGS_BEFORE, None),
        &image(PNPM_BINDINGS_AFTER, Some(r#"{ "name": "root" }"#)),
    )?;

    // The importer's move names its member from the later image's root manifest, and the new
    // `debug` is a release no move ends at.
    let release = |name: &str, version: &str, moves: Vec<usize>| cooldown_core::LockRelease {
        package: npm(name),
        version: Version::new(version),
        moves,
    };
    assert_eq!(
        comparison,
        LockComparison {
            moves: vec![
                cooldown_core::LockMove {
                    package: npm("a"),
                    from: Version::new("1.0.0"),
                    to: Version::new("1.1.0"),
                    kind: UpdateKind::Minor,
                    downgrade: false,
                    label_shared: false,
                    members: vec![MemberRef {
                        name: "root".to_owned(),
                        path: ".".to_owned(),
                    }],
                },
                cooldown_core::LockMove {
                    package: npm("ms"),
                    from: Version::new("2.1.2"),
                    to: Version::new("2.1.4"),
                    kind: UpdateKind::Patch,
                    downgrade: false,
                    label_shared: false,
                    members: vec![],
                },
                cooldown_core::LockMove {
                    package: npm("ms"),
                    from: Version::new("2.1.3"),
                    to: Version::new("2.1.4"),
                    kind: UpdateKind::Patch,
                    downgrade: false,
                    label_shared: false,
                    members: vec![],
                },
            ],
            departed: vec![
                release("a", "1.0.0", vec![0]),
                release("ms", "2.1.2", vec![1]),
                release("ms", "2.1.3", vec![2]),
            ],
            arrived: vec![
                release("a", "1.1.0", vec![0]),
                release("debug", "4.0.0", vec![]),
                release("ms", "2.1.4", vec![1, 2]),
            ],
        }
    );

    // A lock captured absent records no release, so every record of the other image arrived;
    // an image that did not capture the lock compares to nothing.
    let absent = FileImages::from([(Utf8PathBuf::from("pnpm-lock.yaml"), None)]);
    let after = image(PNPM_BINDINGS_AFTER, None);
    assert_eq!(
        pnpm_tool().compare_lock(&project, &absent, &after)?,
        LockComparison {
            arrived: vec![
                release("a", "1.1.0", vec![]),
                release("b", "1.0.0", vec![]),
                release("debug", "4.0.0", vec![]),
                release("ms", "2.1.4", vec![]),
            ],
            ..LockComparison::default()
        }
    );
    assert_eq!(
        pnpm_tool().compare_lock(&project, &FileImages::new(), &after)?,
        LockComparison::default()
    );
    Ok(())
}

#[tokio::test]
async fn pnpm_directness_is_version_exact() {
    // An importer declares `foo@2.0.0`; `foo@1.0.0` is only a transitive copy in the graph.
    // Direct-ness must be version-exact: only the declared 2.0.0 is direct (and attributed),
    // and the transitive 1.0.0 is never reported as a direct dependency with a blank source.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
    std::fs::create_dir_all(root.join("apps/a")).expect("mkdir");
    std::fs::write(root.join("package.json"), r#"{ "name": "root" }"#).expect("root manifest");
    std::fs::write(
        root.join("apps/a/package.json"),
        r#"{ "name": "@x/a", "dependencies": { "foo": "2.0.0" } }"#,
    )
    .expect("member manifest");
    std::fs::write(
        root.join("pnpm-lock.yaml"),
        indoc! {"
            lockfileVersion: '9.0'

            importers:

              apps/a:
                dependencies:
                  foo:
                    specifier: 2.0.0
                    version: 2.0.0

            packages:

              foo@1.0.0:
                resolution: {integrity: sha512-x}

              foo@2.0.0:
                resolution: {integrity: sha512-y}
        "},
    )
    .expect("write lock");
    let project = Project {
        root: root.clone(),
        kind: crate::lock::Pnpm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };

    let direct = pnpm_tool()
        .dependencies(&project, DepScope::Direct)
        .await
        .expect("direct deps");
    assert_eq!(
        direct.len(),
        1,
        "only the importer-declared version is direct"
    );
    assert_eq!(direct[0].current.as_str(), "2.0.0");
    assert_eq!(
        direct[0]
            .members
            .iter()
            .map(|m| m.name.as_str())
            .collect::<Vec<_>>(),
        vec!["@x/a"],
        "the declared version is attributed to its importer by package name"
    );

    // In graph scope both copies appear, but only 2.0.0 is marked direct.
    let graph = pnpm_tool()
        .dependencies(&project, DepScope::Graph)
        .await
        .expect("graph deps");
    assert_eq!(graph.len(), 2);
    let transitive = graph
        .iter()
        .find(|d| d.current.as_str() == "1.0.0")
        .expect("1.0.0 present in graph");
    assert!(!transitive.direct, "the transitive copy is not direct");
    assert!(
        transitive.members.is_empty(),
        "and has no source attribution"
    );
}

#[tokio::test]
async fn mutation_journal_restores_manifest_and_lock() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    std::fs::write(root.join("package.json"), r#"{"name":"demo"}"#)?;
    std::fs::write(root.join("package-lock.json"), r#"{"original":true}"#)?;
    let project = Project {
        root: root.clone(),
        kind: Npm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };

    let captured = tool()
        .mutation_journal(
            &project,
            &Plan {
                changes: vec![change("nanoid", "3.1.0", "3.3.0")],
                rewrite: RewriteMode::Auto,
                ..Plan::default()
            },
        )
        .await?;
    std::fs::write(root.join("package.json"), r#"{"mutated":true}"#)?;
    std::fs::write(root.join("package-lock.json"), r#"{"mutated":true}"#)?;
    captured.restore()?;

    let restored_manifest = std::fs::read_to_string(root.join("package.json"))?;
    assert_eq!(restored_manifest, r#"{"name":"demo"}"#);
    let restored = std::fs::read_to_string(root.join("package-lock.json"))?;
    assert_eq!(restored, r#"{"original":true}"#);
    Ok(())
}

#[tokio::test]
async fn mutation_journal_restores_member_manifests() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    std::fs::create_dir_all(root.join("apps/a"))?;
    std::fs::write(root.join("package.json"), r#"{"name":"root"}"#)?;
    std::fs::write(
        root.join("apps/a/package.json"),
        r#"{ "dependencies": { "nanoid": "^3.0.0" } }"#,
    )?;
    std::fs::write(root.join("package-lock.json"), r#"{"original":true}"#)?;
    let project = Project {
        root: root.clone(),
        kind: Npm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    let mut planned = change("nanoid", "3.1.0", "3.3.0");
    planned.members = vec![MemberRef {
        name: "a".into(),
        path: "apps/a".into(),
    }];

    let captured = tool()
        .mutation_journal(
            &project,
            &Plan {
                changes: vec![planned],
                rewrite: RewriteMode::Always,
                ..Plan::default()
            },
        )
        .await?;
    std::fs::write(root.join("apps/a/package.json"), r#"{"mutated":true}"#)?;
    captured.restore()?;

    let restored = std::fs::read_to_string(root.join("apps/a/package.json"))?;
    assert_eq!(restored, r#"{ "dependencies": { "nanoid": "^3.0.0" } }"#);
    Ok(())
}

/// A transitive npm change, which no member owns.
fn transitive(name: &str, from: &str, to: &str) -> Change {
    Change {
        direct: false,
        members: Vec::new(),
        ..change(name, from, to)
    }
}

/// A direct npm change the root declares, as a v2/v3 lock attributes it.
fn change(name: &str, from: &str, to: &str) -> Change {
    Change {
        package: PackageId::new(Npm::ID, name, Some(NPM.to_string())),
        from: Version::new(from),
        to: Version::new(to),
        kind: cooldown_core::UpdateKind::Minor,
        downgrade: false,
        direct: true,
        members: vec![MemberRef {
            name: "root".to_string(),
            path: ".".to_string(),
        }],
    }
}

/// A direct catalog-managed candidate is held up front with a truthful not-eligible row
/// (never a resolver conflict), while a transitive same-name candidate stays in the plan for
/// the advance verdicts and unrelated candidates keep the resolve path.
#[test]
fn catalog_managed_candidates_are_held_not_eligible_with_catalog_detail() {
    let transitive_copy = transitive("react", "17.0.2", "17.0.3");
    let plan = Plan {
        changes: vec![
            change("react", "18.3.1", "19.0.0"),
            change("lodash", "4.17.20", "4.17.21"),
            transitive_copy,
        ],
        ..Plan::default()
    };
    let catalog_managed = HashSet::from(["react".to_string()]);

    let (retained, skips) = partition_catalog_managed(&plan, &catalog_managed, None);

    let retained_names: Vec<(&str, bool)> = retained
        .changes
        .iter()
        .map(|change| (change.package.name.as_str(), change.direct))
        .collect();
    assert_eq!(
        retained_names,
        vec![("lodash", true), ("react", false)],
        "only the direct catalog copy is held"
    );
    assert_eq!(skips.len(), 1);
    let skip = &skips[0];
    assert_eq!(skip.reason, SkipReason::NotEligible);
    assert_eq!(skip.change.package.name, "react");
    assert_eq!(skip.change.to.as_str(), "19.0.0");
    let detail = skip.detail.as_deref().expect("a non-empty detail");
    assert_ne!(detail, "");
    assert!(detail.contains("catalog-managed"), "{detail}");
    assert!(detail.contains("pnpm-workspace.yaml"), "{detail}");
}

/// A shortfall names no requirement as its cause, since the lock records none: it is a resolver
/// conflict that blames no package and says what the copy's own edges show, or only that the
/// target did not land when they show nothing.
#[test]
fn a_shortfall_reports_what_its_edges_show_and_blames_no_package() {
    let advance = transitive("debug", "3.4.8", "3.5.0");
    let settled = Shortfall {
        advanced: true,
        settled: Some("3.4.9".to_string()),
        holder: Some("consumer".to_string()),
    };

    let hold = shortfall_hold(&advance, &settled);
    assert_eq!(hold.reason, SkipReason::ResolverConflict);
    assert_eq!(hold.offending, None);
    assert_eq!(
        hold.detail.as_deref(),
        Some(
            "the transitive advance did not land: the trial settled at 3.4.9, where consumer \
             still binds it"
        )
    );

    let unseen = shortfall_hold(
        &advance,
        &Shortfall {
            advanced: true,
            ..Shortfall::default()
        },
    );
    assert_eq!(
        unseen.detail.as_deref(),
        Some("the transitive advance did not land: the trial did not land 3.5.0")
    );
}

#[test]
fn transitive_advance_pins_the_major_line_and_holds_every_ineligible_candidate() {
    let deep = transitive("dompurify", "3.4.8", "3.4.12");
    let zero_major = transitive("proto-lite", "0.11.14", "0.11.16");
    // Declared by an importer (a direct `react@19` beside this transitive copy): the
    // targeted-update path owns the name, and a graph-wide override would drag the declared
    // copy — held, with a row saying so.
    let declared_elsewhere = transitive("react", "18.2.0", "18.3.1");
    // Two resolved copies of one undeclared name, and no edge into this one to address it
    // by: held on its own line rather than moved through a key that reaches the other copy.
    let duplicated = transitive("entities", "4.5.0", "4.5.3");
    // No parsable major line: nothing safe to scope an override to.
    let unscopable = transitive("weird", "not-semver", "1.0.0");
    let direct = change("chalk", "5.0.0", "5.3.0");
    let plan = Plan {
        changes: vec![
            deep,
            zero_major,
            declared_elsewhere.clone(),
            duplicated.clone(),
            unscopable.clone(),
            direct,
        ],
        ..Plan::default()
    };
    let evidence = AdvanceEvidence {
        managed_declared: HashSet::from(["react".to_string()]),
        declared: HashSet::from(["react".to_string()]),
        version_lines: HashMap::from([(
            "entities".to_string(),
            BTreeSet::from(["4.5.0".to_string(), "5.0.2".to_string()]),
        )]),
        edges: CopyEdges::default(),
    };

    let advance = classify_transitive_advance(&plan, &evidence);
    let pins = transitive_override_pins(&plan, &advance);

    assert_eq!(
        pins,
        vec![
            ("dompurify@^3.0.0".to_string(), "3.4.12".to_string()),
            ("proto-lite@^0.11.0".to_string(), "0.11.16".to_string()),
        ],
        "only eligible non-direct candidates are pinned, each on its own major line"
    );
    // Every ineligible candidate carries a truthful hold row — never a generic resolver
    // conflict for a move the resolver was not asked to make.
    let hold = |change: &Change| {
        advance
            .get(&advance_key(change))
            .and_then(|verdict| verdict.hold_skip(change))
            .expect("ineligible candidate holds")
    };
    let declared_hold = hold(&declared_elsewhere);
    assert_eq!(declared_hold.reason, SkipReason::MultiVersionHeld);
    assert!(
        declared_hold
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("importers declare react")),
    );
    let duplicated_hold = hold(&duplicated);
    assert_eq!(duplicated_hold.reason, SkipReason::MultiVersionHeld);
    assert!(
        duplicated_hold
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("4.5.0, 5.0.2")
                && detail.contains("no dependent in the lock binds the 4.5.0 copy")),
    );
    let unscopable_hold = hold(&unscopable);
    assert_eq!(unscopable_hold.reason, SkipReason::NotEligible);
    // A pinned candidate has no hold row: it was genuinely handed to the resolver.
    let pinned_key = ("dompurify".to_string(), "3.4.8".to_string());
    assert!(matches!(
        advance.get(&pinned_key),
        Some(TransitiveAdvance::Pin(_))
    ));
}

/// pnpm's unused-patch refusal names the change that moves away from the patched release,
/// and no change of the same package from another version.
#[test]
fn an_unused_patch_names_the_change_leaving_the_patched_release() -> eyre::Result<()> {
    let cache = tempfile::tempdir()?;
    let tool = NpmTool::<Pnpm>::from_http(cooldown_registry::SharedHttp::new(
        cache.path(),
        cooldown_registry::HttpOptions::default(),
    )?);
    let changes = [
        change("@kobalte/core", "2.0.0", "2.1.0"),
        change("@kobalte/core", "1.9.0", "1.9.4"),
        change("nanoid", "3.3.7", "3.3.8"),
    ];
    let error = CoreError::Tool {
        tool: "pnpm".into(),
        termination: cooldown_core::ToolTermination::ExitCode(1),
        stderr: "[ERR_PNPM_UNUSED_PATCH] The following patches were not used: @kobalte/core@2.0.0"
            .into(),
    };
    assert_eq!(tool.named_culprit(&error, &changes), Some(0));
    assert_eq!(
        tool.named_culprit(&error, &[changes[0].clone(), changes[0].clone()]),
        None
    );
    assert_eq!(
        tool.named_culprit(&CoreError::System("x".into()), &changes),
        None
    );
    Ok(())
}

#[test]
fn prepare_whole_graph_inputs_routes_transitives_off_the_targeted_update() -> eyre::Result<()> {
    // A transitive candidate must neither become a `pnpm update` selector (named selectors
    // match direct deps only — a no-op pin reported held) nor, via its empty member set,
    // force the whole batch onto the recursive fallback that runs in unrelated importers.
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    std::fs::write(
        root.join("package.json"),
        r#"{ "dependencies": { "chalk": "^5.0.0" } }"#,
    )?;
    std::fs::write(root.join("pnpm-workspace.yaml"), "packages: []\n")?;
    let project = Project {
        root: root.clone(),
        kind: Pnpm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    let mut direct = change("chalk", "5.0.0", "5.3.0");
    direct.members = vec![cooldown_core::MemberRef {
        name: "root".to_string(),
        path: ".".to_string(),
    }];
    let transitive = transitive("dompurify", "3.4.8", "3.4.12");
    let plan = Plan {
        changes: vec![direct, transitive],
        ..Plan::default()
    };

    let journal = journal::<Pnpm>(&project, &plan)?;
    let inputs = NpmTool::<Pnpm>::prepare_whole_graph_inputs(
        &project,
        &plan,
        &HashSet::new(),
        &mut journal.state_for(&journal)?,
    )?;

    assert_eq!(
        inputs.exact_pins,
        vec![("chalk".to_string(), "5.3.0".to_string())],
        "only the direct candidate is a targeted-update pin"
    );
    assert!(
        matches!(inputs.scope, UpdateScope::Members(_)),
        "the transitive's empty member set must not force the recursive fallback"
    );

    // Without a workspace a root pin updates the project alone, while a pin another recorded
    // importer owns still names its importers.
    std::fs::remove_file(root.join("pnpm-workspace.yaml"))?;
    let inputs = NpmTool::<Pnpm>::prepare_whole_graph_inputs(
        &project,
        &plan,
        &HashSet::new(),
        &mut journal.state_for(&journal)?,
    )?;
    assert_eq!(inputs.scope, UpdateScope::Project);
    let mut shared = plan.clone();
    shared.changes[0].members.push(cooldown_core::MemberRef {
        name: "demo".to_string(),
        path: "examples/demo".to_string(),
    });
    let inputs = NpmTool::<Pnpm>::prepare_whole_graph_inputs(
        &project,
        &shared,
        &HashSet::new(),
        &mut journal.state_for(&journal)?,
    )?;
    assert_eq!(
        inputs.scope,
        UpdateScope::Members(vec![".".to_string(), "./examples/demo".to_string()])
    );
    Ok(())
}

/// An importer copy that genuinely moved beneath a newer transitive duplicate shows no net
/// newest-copy change; the member's own binding keeps its applied row visible, while a
/// converged re-run (nothing moved anywhere) still reports no movement.
#[test]
fn a_move_under_a_newer_duplicate_copy_is_still_a_move() {
    let before_lock = indoc! {"
        importers:

          .:
            dependencies:
              chalk:
                specifier: ^4.0.0
                version: 4.1.1

        packages:

          chalk@4.1.1:
            resolution: {integrity: sha512-a}
          chalk@5.6.0:
            resolution: {integrity: sha512-b}
    "};
    let after_lock = before_lock.replace("4.1.1", "4.1.2");
    let before = locked_versions::<Pnpm>(before_lock).expect("a well-formed lock parses");
    assert_eq!(
        before.get("chalk").map(String::as_str),
        Some("5.6.0"),
        "the newest-copy projection is blind to the importer copy"
    );

    let planned = Change {
        members: vec![MemberRef {
            name: "app".to_string(),
            path: ".".to_string(),
        }],
        ..change("chalk", "4.1.1", "4.1.2")
    };
    let before_members = Pnpm::member_sources(before_lock);
    let after_members = Pnpm::member_sources(&after_lock);
    assert!(
        members_moved(&planned, &before_members, &after_members),
        "the importer copy moved 4.1.1 -> 4.1.2 beneath the 5.6.0 duplicate"
    );
    assert!(
        !members_moved(&planned, &before_members, &before_members),
        "a converged re-run reports no movement"
    );
}

/// npm's declaration attribution is name-only, so a landed root copy must be judged by the
/// member's physical install-tree instance: a newer duplicate nested under another dependent
/// otherwise masks the landing, and the per-package apply would roll it back as a resolver
/// conflict on every run.
#[test]
fn npm_landing_is_judged_by_the_members_install_instance_not_the_newest_copy() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    std::fs::write(
        root.join("package-lock.json"),
        indoc! {r#"{
            "name": "root",
            "lockfileVersion": 3,
            "packages": {
                "": { "name": "root" },
                "node_modules/chalk": { "version": "4.1.2" },
                "node_modules/x": { "version": "1.0.0" },
                "node_modules/x/node_modules/chalk": { "version": "5.6.0" }
            }
        }"#},
    )?;
    let project = Project {
        root: root.clone(),
        kind: Npm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    let mut landed = change("chalk", "4.1.1", "4.1.2");
    landed.members = vec![cooldown_core::MemberRef {
        name: "root".to_string(),
        path: ".".to_string(),
    }];

    assert!(
        exact_target_reached::<Npm>(&project, &landed, None)?,
        "the root instance sits at the target; the nested 5.6.0 duplicate must not mask it"
    );
    let mut short = change("chalk", "4.1.1", "4.1.3");
    short.members.clone_from(&landed.members);
    assert!(
        !exact_target_reached::<Npm>(&project, &short, None)?,
        "an instance short of its target is still short"
    );
    Ok(())
}

/// An npm alias at a member's slot installs another package, so its version proves no landing
/// of the name even when it equals the target and a genuine copy at the target sits elsewhere
/// in the tree; with several members, every one must resolve a genuine copy at the target.
#[test]
fn an_npm_alias_never_proves_a_landing() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let project = Project {
        root: root.clone(),
        kind: Npm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    let lock = |member_slot: &str| {
        formatdoc! {r#"
            {{
              "name": "root",
              "lockfileVersion": 3,
              "packages": {{
                "": {{ "name": "root", "workspaces": ["apps/a", "apps/b"] }},
                "apps/a": {{ "name": "a", "version": "0.1.0" }},
                "apps/b": {{ "name": "b", "version": "0.1.0" }},
                {member_slot}
                "node_modules/x": {{ "version": "1.0.0" }},
                "node_modules/x/node_modules/chalk": {{ "version": "4.1.2" }}
              }}
            }}
        "#}
    };
    let member = |path: &str| cooldown_core::MemberRef {
        name: path.to_string(),
        path: path.to_string(),
    };
    let mut landed = change("chalk", "4.1.1", "4.1.2");
    landed.members = vec![member("apps/a")];

    // The alias's version equals the target, and a genuine 4.1.2 is nested under `x`.
    std::fs::write(
        root.join("package-lock.json"),
        lock(r#""node_modules/chalk": { "name": "other", "version": "4.1.2" },"#),
    )?;
    assert!(!exact_target_reached::<Npm>(&project, &landed, None)?);

    // A member bound to nothing proves nothing either, though the newest copy is at the target.
    std::fs::write(root.join("package-lock.json"), lock(""))?;
    assert!(!exact_target_reached::<Npm>(&project, &landed, None)?);

    // One member reaches a genuine copy, the other only an alias.
    std::fs::write(
        root.join("package-lock.json"),
        lock(indoc! {r#"
            "node_modules/chalk": { "version": "4.1.2" },
            "apps/b/node_modules/chalk": { "name": "other", "version": "4.1.2" },
        "#}),
    )?;
    let mut both = landed.clone();
    both.members.push(member("apps/b"));
    assert!(exact_target_reached::<Npm>(&project, &landed, None)?);
    assert!(!exact_target_reached::<Npm>(&project, &both, None)?);
    Ok(())
}

/// A lock with a genuine `other` and an alias `foo` installing another release of `other`.
fn genuine_and_alias_lock(genuine: &str, aliased: &str) -> String {
    formatdoc! {r#"
        {{
          "name": "root",
          "lockfileVersion": 3,
          "packages": {{
            "": {{ "name": "root" }},
            "node_modules/foo": {{ "name": "other", "version": "{aliased}" }},
            "node_modules/other": {{ "version": "{genuine}" }}
          }}
        }}
    "#}
}

/// A landing is judged on the root's own copy of the name, never on a release only an alias
/// installs: an alias at the target proves no move the genuine copy never made, and a newer
/// alias hides no genuine copy that did land.
#[test]
fn an_alias_target_neither_proves_nor_masks_a_landing() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let project = Project {
        root: root.clone(),
        kind: Npm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    let planned = change("other", "1.0.0", "1.1.0");
    let reached = |genuine: &str, aliased: &str| -> eyre::Result<bool> {
        std::fs::write(
            root.join("package-lock.json"),
            genuine_and_alias_lock(genuine, aliased),
        )?;
        Ok(exact_target_reached::<Npm>(&project, &planned, None)?)
    };

    // The genuine copy stayed behind while the alias sits at the target.
    assert!(!reached("1.0.0", "1.1.0")?);
    // The genuine copy landed beneath a newer alias.
    assert!(reached("1.1.0", "1.2.0")?);
    // A genuine copy of the alias's release makes that release ordinary evidence again.
    assert!(reached("1.1.0", "1.1.0")?);
    Ok(())
}

/// A release only an alias installs has no declaration to land through: the root's exact pin
/// of the target's name belongs to the genuine copy, so a transitive move of the alias's
/// release is skipped as not eligible before any manifest edit or install, rather than
/// rewriting that unrelated pin.
#[cfg(unix)]
#[tokio::test]
async fn an_alias_only_release_never_lands_through_the_root_declaration() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let manifest = indoc! {r#"
        { "name": "root", "dependencies": { "foo": "npm:other@^1.0.0", "other": "1.0.0" } }
    "#};
    let lock = genuine_and_alias_lock("1.0.0", "1.2.0");
    std::fs::write(root.join("package.json"), manifest)?;
    std::fs::write(root.join("package-lock.json"), &lock)?;
    // Every invocation is logged, and an install fails, so a landing attempt is visible.
    let script = root.join("fake-npm.sh");
    std::fs::write(
        &script,
        indoc! {r#"
            #!/bin/sh
            echo "$*" >> legs.log
            echo "unexpected args: $*" >&2; exit 1
        "#},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    let mut tool = tool();
    tool.cmd = crate::nodecmd::NodeCmd::with_bin(script.as_str());
    let mut planned = transitive("other", "1.2.0", "1.1.0");
    planned.downgrade = true;
    let plan = Plan {
        changes: vec![planned],
        rewrite: RewriteMode::Auto,
        ..Plan::default()
    };

    let mutation = PreparedMutation::prepare(&tool, &npm_project(&root), &plan).await?;
    let report = tool.apply(&mutation).await?;

    // The alias's release is skipped with the reason naming the alias.
    assert!(report.applied.is_empty(), "{report:?}");
    let [skip] = report.skipped.as_slice() else {
        eyre::bail!("one skip: {:?}", report.skipped)
    };
    assert_eq!(skip.reason, SkipReason::NotEligible);
    assert_eq!(
        skip.detail.as_deref(),
        Some(
            "other@1.2.0 is installed only through an npm alias, so no declaration of \
                 other owns it"
        )
    );
    // Neither the root's exact pin nor the lock was touched, and npm never ran an install.
    assert_eq!(
        std::fs::read_to_string(root.join("package.json"))?,
        manifest
    );
    assert_eq!(
        std::fs::read_to_string(root.join("package-lock.json"))?,
        lock
    );
    let legs = std::fs::read_to_string(root.join("legs.log")).unwrap_or_default();
    assert!(!legs.contains("install"), "{legs}");
    Ok(())
}

/// A present but unparsable post-install lock fails the landing read-back instead of
/// answering "unreached" — `Ok(false)` would roll a possibly-landed candidate back as a
/// resolver conflict on every run.
#[test]
fn exact_target_reached_fails_closed_on_an_unparsable_lock() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    // Truncated JSON: present content the strict parse must reject.
    std::fs::write(root.join("package-lock.json"), r#"{ "lockfileVersion": 3,"#)?;
    let project = Project {
        root: root.clone(),
        kind: Npm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    let landed = change("chalk", "4.1.1", "4.1.2");

    let error = exact_target_reached::<Npm>(&project, &landed, None)
        .expect_err("an unparsable lock is an error, not an unreached target");
    assert!(
        matches!(error, CoreError::Parse(_)),
        "npm's strict lock parse error propagates, got: {error:?}"
    );
    Ok(())
}

/// How the fake pnpm's targeted `update` leaves the lock in [`write_floated_lock_fixture`].
#[cfg(unix)]
#[derive(Clone, Copy)]
enum Float {
    /// `dep` floats out of its declared `^1.0.0` to `2.0.0`.
    OutOfRange,
    /// `dep` lands at its `1.1.0` target, but the unrelated exact pin `pinned: 1.0.0` floats
    /// to `1.2.0`, within its major, which only an npm-grammar check sees.
    UnrelatedExactPin,
}

/// Writes the floated-lock fixture: a manifest declaring `dep: ^1.0.0` beside the exact pin
/// `pinned: 1.0.0`, a consistent seed lock, the floated and repaired lock shapes, and a
/// scripted fake pnpm whose `update` leg floats an importer entry out of its declared range
/// (the shape pnpm was observed to produce under `--no-save`) while the override-engine legs
/// repair it. Returns the script path to inject via [`crate::nodecmd::NodeCmd::with_bin`].
#[cfg(unix)]
fn write_floated_lock_fixture(root: &Utf8Path, float: Float) -> eyre::Result<Utf8PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(
        root.join("package.json"),
        r#"{ "name": "app", "dependencies": { "dep": "^1.0.0", "pinned": "1.0.0" } }"#,
    )?;
    let lock = |dep: &str, pinned: &str| {
        formatdoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  dep:
                    specifier: ^1.0.0
                    version: {dep}
                  pinned:
                    specifier: 1.0.0
                    version: {pinned}

            packages:

              dep@{dep}:
                resolution: {{integrity: sha512-a}}

              pinned@{pinned}:
                resolution: {{integrity: sha512-b}}
        "}
    };
    let floated = match float {
        Float::OutOfRange => lock("2.0.0", "1.0.0"),
        Float::UnrelatedExactPin => lock("1.1.0", "1.2.0"),
    };
    std::fs::write(root.join("pnpm-lock.yaml"), lock("1.0.0", "1.0.0"))?;
    std::fs::write(root.join("floated.yaml"), floated)?;
    std::fs::write(root.join("repaired.yaml"), lock("1.1.0", "1.0.0"))?;
    let script = root.join("fake-pnpm.sh");
    std::fs::write(
        &script,
        indoc! {r#"
            #!/bin/sh
            fixture_root=$(dirname "$0")
            case "$*" in
              *"config list"*)
                echo '{}'; exit 0 ;;
              *"config get"*)
                echo 'null'; exit 0 ;;
              *"update "*)
                echo update >> "$fixture_root/legs.log"
                cp "$fixture_root/floated.yaml" pnpm-lock.yaml; exit 0 ;;
              *"--resolution-only"*)
                echo repair >> legs.log
                cp pnpm-workspace.yaml overrides-at-repair.yaml
                cp repaired.yaml pnpm-lock.yaml; exit 0 ;;
              *"install"*)
                if [ -f pnpm-workspace.yaml ]; then echo settle-with-overrides >> legs.log; else echo settle >> legs.log; fi
                cp repaired.yaml pnpm-lock.yaml; exit 0 ;;
            esac
            echo "unexpected args: $*" >&2; exit 1
        "#},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    Ok(script)
}

/// The pnpm tool running `script`, the root project under `root`, and the plan that moves its
/// `dep` to `1.1.0`, as the floated-lock fixture ([`write_floated_lock_fixture`]) lands it.
#[cfg(unix)]
struct FloatedApply {
    /// Owns the adapter's HTTP cache; dropping it deletes the cache.
    _cache: tempfile::TempDir,
    tool: NpmTool<Pnpm>,
    project: Project,
    plan: Plan,
}

#[cfg(unix)]
fn floated_apply(root: &Utf8Path, script: &Utf8Path) -> eyre::Result<FloatedApply> {
    let cache = tempfile::tempdir()?;
    let mut tool = NpmTool::<Pnpm>::from_http(cooldown_registry::SharedHttp::new(
        cache.path(),
        cooldown_registry::HttpOptions::default(),
    )?);
    tool.cmd = crate::nodecmd::NodeCmd::with_bin(script.as_str());
    let project = Project {
        root: root.to_owned(),
        kind: Pnpm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    let mut planned = change("dep", "1.0.0", "1.1.0");
    planned.members = vec![cooldown_core::MemberRef {
        name: "app".to_string(),
        path: ".".to_string(),
    }];
    let plan = Plan {
        changes: vec![planned],
        rewrite: RewriteMode::Auto,
        ..Plan::default()
    };
    Ok(FloatedApply {
        _cache: cache,
        tool,
        project,
        plan,
    })
}

/// The floated-lock retry end to end: pnpm's targeted `update` floats an importer entry out
/// of its declared range, the inconsistency check restores the journal, the same pins are
/// retried through the override engine (major-line-qualified, written to a temporary
/// `pnpm-workspace.yaml` that must not persist), and the repaired lock reports the candidate
/// applied instead of declaring the lock stale.
#[cfg(unix)]
#[tokio::test]
async fn floated_lock_is_repaired_through_the_override_engine() -> eyre::Result<()> {
    repairs_floated_lock(Float::OutOfRange).await
}

/// An unrelated exact pin that the targeted `update` floats within its major (`1.0.0` to
/// `1.2.0`) is a fresh inconsistency too.
/// The repair runs and the committed lock holds the pin at its version again.
#[cfg(unix)]
#[tokio::test]
async fn a_floated_unrelated_exact_pin_is_repaired_through_the_override_engine() -> eyre::Result<()>
{
    repairs_floated_lock(Float::UnrelatedExactPin).await
}

/// Runs the floated-lock fixture for `float` and asserts the override repair lands `dep` and
/// commits the repaired lock.
#[cfg(unix)]
async fn repairs_floated_lock(float: Float) -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let script = write_floated_lock_fixture(&root, float)?;
    let FloatedApply {
        _cache,
        tool,
        project,
        plan,
    } = floated_apply(&root, &script)?;
    let journal = tool.mutation_journal(&project, &plan).await?;

    let evidence =
        PeerEvidence::gather::<Pnpm>(Some(&root), journaled_lock::<Pnpm>(&journal), &plan);
    let report = tool
        .apply_whole_graph(
            &project,
            &plan,
            &journal,
            &evidence,
            &ProtectedPins::default(),
            Unresolved::default(),
            &mut journal.state_for(&journal)?,
        )
        .await?;

    assert_eq!(
        report
            .applied
            .iter()
            .map(|change| change.package.name.as_str())
            .collect::<Vec<_>>(),
        vec!["dep"],
        "the retried pins land through the override engine"
    );
    assert!(
        report.skipped.is_empty(),
        "nothing is held: {:?}",
        report.skipped
    );
    let legs = std::fs::read_to_string(root.join("legs.log"))?;
    assert_eq!(
        legs.lines().collect::<Vec<_>>(),
        vec!["update", "repair", "settle"],
        "float, override repair, then an override-free settlement"
    );
    let overrides = std::fs::read_to_string(root.join("overrides-at-repair.yaml"))?;
    assert!(
        overrides.contains("dep@^1.0.0") && overrides.contains("1.1.0"),
        "the repair rides the major-line-qualified pin: {overrides}"
    );
    assert!(
        !root.join("pnpm-workspace.yaml").exists(),
        "the temporary overrides file must not persist"
    );
    let committed = std::fs::read_to_string(root.join("pnpm-lock.yaml"))?;
    assert!(
        committed.contains("dep@1.1.0") && committed.contains("pinned@1.0.0"),
        "the repaired lock, with the exact pin back at its version, is the committed result: \
             {committed}"
    );
    Ok(())
}

/// An interruption while pnpm resolves under the temporary overrides stops the resolver and
/// restores the user's `pnpm-workspace.yaml` byte for byte, comments included, instead of
/// leaving the merged pins behind.
///
/// The interruption flag is process-global; nextest runs every test in its own process, so it
/// cannot leak into another test.
#[cfg(unix)]
#[tokio::test]
async fn an_interrupted_override_resolve_restores_the_workspace_config() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let script = write_floated_lock_fixture(&root, Float::OutOfRange)?;
    let workspace = indoc! {"
        # Exact pins the codegen toolchain needs.
        overrides:
          # Keep the generated code and its runtime in lockstep.
          pinned: 1.0.0
    "};
    std::fs::write(root.join("pnpm-workspace.yaml"), workspace)?;
    // The resolution-only install announces itself and then blocks, as a hung resolver does,
    // until the interruption terminates it.
    std::fs::write(
        &script,
        indoc! {r#"
            #!/bin/sh
            fixture_root=$(dirname "$0")
            case "$*" in
              *"config list"*)
                echo '{}'; exit 0 ;;
              *"config get"*)
                echo 'null'; exit 0 ;;
              *"update "*)
                cp "$fixture_root/floated.yaml" pnpm-lock.yaml; exit 0 ;;
              *"--resolution-only"*)
                touch resolving
                exec sleep 60 ;;
              '--version')
                echo '11.8.0'; exit 0 ;;
            esac
            echo "unexpected args: $*" >&2; exit 1
        "#},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    let FloatedApply {
        _cache,
        tool,
        project,
        plan,
    } = floated_apply(&root, &script)?;
    let journal = tool.mutation_journal(&project, &plan).await?;
    let evidence =
        PeerEvidence::gather::<Pnpm>(Some(&root), journaled_lock::<Pnpm>(&journal), &plan);
    let protected_pins = ProtectedPins::default();
    let mut state = journal.state_for(&journal)?;
    let apply = tool.apply_whole_graph(
        &project,
        &plan,
        &journal,
        &evidence,
        &protected_pins,
        Unresolved::default(),
        &mut state,
    );
    tokio::pin!(apply);

    // Interrupt only once the temporary overrides are on disk and the resolver is running.
    let interrupted = async {
        while !root.join("resolving").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let merged = std::fs::read_to_string(root.join("pnpm-workspace.yaml"))?;
        assert!(
            merged.contains("dep@^1.0.0"),
            "the resolver runs under the temporary pins: {merged}"
        );
        cooldown_core::interrupt::request();
        eyre::Ok(())
    };
    let (result, signalled) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(&mut apply, interrupted)
    })
    .await?;
    signalled?;

    // The run fails as interrupted rather than as a resolver conflict on the candidate.
    let Err(error) = result else {
        eyre::bail!("an interrupted resolve must fail the apply");
    };
    assert!(
        error.to_string().contains("interrupted"),
        "the failure names the interruption: {error}"
    );
    assert!(
        error.is_local_environment_failure(),
        "resilient apply must propagate it, not isolate a candidate"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("pnpm-workspace.yaml"))?,
        workspace,
        "the user's overrides block is restored with its comments"
    );
    Ok(())
}

/// The temporary overrides' cleanup puts back only bytes it can attribute: a workspace config
/// someone edits while the repair install runs is theirs, so the apply stops with a conflict
/// and leaves the edit in place rather than restoring the original config over it.
#[cfg(unix)]
#[tokio::test]
async fn an_edit_to_the_temporary_workspace_config_is_kept() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let script = write_floated_lock_fixture(&root, Float::OutOfRange)?;
    std::fs::write(
        root.join("pnpm-workspace.yaml"),
        indoc! {"
            overrides:
              pinned: 1.0.0
        "},
    )?;
    // The resolution-only install runs while someone else appends to the config, and records
    // what the config then holds.
    std::fs::write(
        &script,
        indoc! {r#"
            #!/bin/sh
            fixture_root=$(dirname "$0")
            case "$*" in
              *"config list"*)
                echo '{}'; exit 0 ;;
              *"config get"*)
                echo 'null'; exit 0 ;;
              *"update "*)
                cp "$fixture_root/floated.yaml" pnpm-lock.yaml; exit 0 ;;
              *"--resolution-only"*)
                echo '# edited elsewhere' >> pnpm-workspace.yaml
                cp pnpm-workspace.yaml edited.yaml
                cp repaired.yaml pnpm-lock.yaml; exit 0 ;;
              '--version')
                echo '11.8.0'; exit 0 ;;
            esac
            echo "unexpected args: $*" >&2; exit 1
        "#},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    let FloatedApply {
        _cache,
        tool,
        project,
        plan,
    } = floated_apply(&root, &script)?;
    let journal = tool.mutation_journal(&project, &plan).await?;
    let evidence =
        PeerEvidence::gather::<Pnpm>(Some(&root), journaled_lock::<Pnpm>(&journal), &plan);

    let applied = tool
        .apply_whole_graph(
            &project,
            &plan,
            &journal,
            &evidence,
            &ProtectedPins::default(),
            Unresolved::default(),
            &mut journal.state_for(&journal)?,
        )
        .await;

    let Err(error) = applied else {
        eyre::bail!("an edited temporary config must stop the apply");
    };
    std::assert_matches!(error, CoreError::LockConflict(_));
    let edited = std::fs::read_to_string(root.join("edited.yaml"))?;
    assert!(edited.contains("# edited elsewhere"), "{edited}");
    assert_eq!(
        std::fs::read_to_string(root.join("pnpm-workspace.yaml"))?,
        edited,
        "the config stays as it was edited"
    );
    Ok(())
}

/// A native age refusal can leave a new lock in the resolver copy. The repair starts from the
/// original lock byte for byte and publishes the repaired lock.
#[cfg(unix)]
#[tokio::test]
async fn a_refused_update_that_wrote_the_lock_is_repaired_from_the_starting_lock()
-> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let script = write_floated_lock_fixture(&root, Float::OutOfRange)?;
    let starting = std::fs::read_to_string(root.join("pnpm-lock.yaml"))?;
    std::fs::write(
        &script,
        indoc! {r#"
            #!/bin/sh
            fixture_root=$(dirname "$0")
            case "$*" in
              *"config list"*)
                echo '{}'; exit 0 ;;
              *"config get"*)
                echo 'null'; exit 0 ;;
              *"update "*)
                cp "$fixture_root/floated.yaml" pnpm-lock.yaml
                echo '[ERR_PNPM_MINIMUM_RELEASE_AGE_VIOLATION] lock rejected' >&2; exit 1 ;;
              *"--resolution-only"*)
                cp pnpm-lock.yaml lock-at-repair.yaml
                cp repaired.yaml pnpm-lock.yaml; exit 0 ;;
              *"install"*)
                cp repaired.yaml pnpm-lock.yaml; exit 0 ;;
            esac
            echo "unexpected args: $*" >&2; exit 1
        "#},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    let FloatedApply {
        _cache,
        tool,
        mut project,
        plan,
    } = floated_apply(&root, &script)?;
    // A cutoff gives the update a native age window, the precondition of the age repair.
    project.exclude_newer = Some("2024-01-01T00:00:00Z".to_string());
    let journal = tool.mutation_journal(&project, &plan).await?;
    let evidence =
        PeerEvidence::gather::<Pnpm>(Some(&root), journaled_lock::<Pnpm>(&journal), &plan);

    let report = tool
        .apply_whole_graph(
            &project,
            &plan,
            &journal,
            &evidence,
            &ProtectedPins::default(),
            Unresolved::default(),
            &mut journal.state_for(&journal)?,
        )
        .await?;

    let applied: Vec<&str> = report
        .applied
        .iter()
        .map(|change| change.package.name.as_str())
        .collect();
    assert_eq!(applied, ["dep"]);
    assert_eq!(
        std::fs::read_to_string(root.join("lock-at-repair.yaml"))?,
        starting
    );
    assert_eq!(
        std::fs::read_to_string(root.join("pnpm-lock.yaml"))?,
        std::fs::read_to_string(root.join("repaired.yaml"))?
    );
    Ok(())
}

/// The whole-graph report diff fails the batch when the resolve exits 0 but leaves a present,
/// unparsable lock: the strict parse error propagates instead of diffing every candidate as
/// held against an empty version map — the healthy-looking failure the fail-closed parse
/// closes.
#[cfg(unix)]
#[tokio::test]
async fn whole_graph_apply_fails_closed_when_the_resolve_writes_an_unparsable_lock()
-> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    std::fs::write(
        root.join("package.json"),
        r#"{ "name": "app", "dependencies": { "dep": "^1.0.0" } }"#,
    )?;
    // The pre-apply lock is valid, so only the post-resolve re-read can fail the parse.
    std::fs::write(
        root.join("pnpm-lock.yaml"),
        indoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  dep:
                    specifier: ^1.0.0
                    version: 1.0.0

            packages:

              dep@1.0.0:
                resolution: {integrity: sha512-a}
        "},
    )?;
    std::fs::write(
        root.join("malformed.yaml"),
        indoc! {"
            lockfileVersion: '9.0'
            packages:
              dep@1.1.0: [unclosed
        "},
    )?;
    // A scripted pnpm whose every resolve leg "succeeds" while leaving the unparsable lock.
    let script = root.join("fake-pnpm.sh");
    std::fs::write(
        &script,
        indoc! {r#"
            #!/bin/sh
            fixture_root=$(dirname "$0")
            case "$*" in
              *"config list"*)
                echo '{}'; exit 0 ;;
              *"config get"*)
                echo 'null'; exit 0 ;;
              *)
                cp "$fixture_root/malformed.yaml" pnpm-lock.yaml; exit 0 ;;
            esac
        "#},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    let FloatedApply {
        _cache,
        tool,
        project,
        plan,
    } = floated_apply(&root, &script)?;
    let journal = tool.mutation_journal(&project, &plan).await?;

    let evidence =
        PeerEvidence::gather::<Pnpm>(Some(&root), journaled_lock::<Pnpm>(&journal), &plan);
    let error = tool
        .apply_whole_graph(
            &project,
            &plan,
            &journal,
            &evidence,
            &ProtectedPins::default(),
            Unresolved::default(),
            &mut journal.state_for(&journal)?,
        )
        .await
        .expect_err("an unparsable post-resolve lock must fail the batch, not read as held");
    assert!(
        matches!(error, CoreError::LockUnreadable(_)),
        "typed lock error, got: {error:?}"
    );
    Ok(())
}

/// The repair's override keys must scope each direct pin to its target's major line so a
/// same-name copy on another major is never captured; only an unparsable major falls back to
/// the graph-wide key.
#[test]
fn repair_override_pins_are_qualified_to_the_target_major_line() {
    let pins = vec![
        ("semver".to_string(), "7.7.3".to_string()),
        ("tiny".to_string(), "0.11.14".to_string()),
        ("weird".to_string(), "not-a-version".to_string()),
    ];
    assert_eq!(
        qualified_direct_override_pins(pins),
        vec![
            ("semver@^7.0.0".to_string(), "7.7.3".to_string()),
            ("tiny@^0.11.0".to_string(), "0.11.14".to_string()),
            ("weird".to_string(), "not-a-version".to_string()),
        ]
    );
}

#[tokio::test]
async fn apply_skips_when_no_declaring_manifest_entry_exists() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    std::fs::write(root.join("package.json"), r#"{ "name": "root" }"#)?;
    let project = Project {
        root: root.clone(),
        kind: Npm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    let plan = Plan {
        changes: vec![change("nanoid", "3.1.0", "3.3.0")],
        rewrite: RewriteMode::Always,
        ..Plan::default()
    };

    let tool = tool();
    let mutation = PreparedMutation::prepare(&tool, &project, &plan).await?;
    let report = tool.apply(&mutation).await?;

    assert_eq!(report.applied, []);
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(report.skipped[0].reason, SkipReason::NotEligible);
    let manifest = std::fs::read_to_string(root.join("package.json"))?;
    assert_eq!(manifest, r#"{ "name": "root" }"#);
    Ok(())
}

/// Writes a `dom`/`safe` npm project pinned at `1.0.0` and a scripted `npm` for it,
/// returning the script path.
///
/// The pin leg rewrites the pinned entry's lock version; the major is refused as a peer
/// conflict, the way npm's resolver rejects it, and the resync leg keeps the pins.
#[cfg(unix)]
fn current_line_fallback_fixture(root: &Utf8Path) -> eyre::Result<Utf8PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let manifest = indoc! {r#"
        { "name": "app", "dependencies": { "dom": "^1.0.0", "safe": "^1.0.0" } }
    "#};
    std::fs::write(root.join("package.json"), manifest)?;
    let lock = indoc! {r#"
        {
            "name": "app",
            "lockfileVersion": 3,
            "packages": {
                "": { "name": "app", "dependencies": { "dom": "^1.0.0", "safe": "^1.0.0" } },
                "node_modules/dom": { "version": "1.0.0" },
                "node_modules/safe": { "version": "1.0.0" }
            }
        }
    "#};
    std::fs::write(root.join("package-lock.json"), lock)?;
    let script = root.join("fake-npm.sh");
    std::fs::write(
        &script,
        indoc! {r#"
            #!/bin/sh
            echo "$*" >> legs.log
            case "$*" in
              "install dom@2.0.0 "*)
                echo "npm error code ERESOLVE" >&2; exit 1 ;;
              "install --package-lock-only"*)
                exit 0 ;;
              "install "*@*" --package-lock-only"*)
                name="${2%@*}"; version="${2##*@}"
                sed "s|\"node_modules/$name\": { \"version\": \"[^\"]*\"|\"node_modules/$name\": { \"version\": \"$version\"|" \
                  package-lock.json > package-lock.next && mv package-lock.next package-lock.json
                exit 0 ;;
            esac
            echo "unexpected args: $*" >&2; exit 1
        "#},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    Ok(script)
}

/// The per-package npm path supports the executor's current-line fallback: a refused major
/// target leaves no manifest edit behind beside a landed companion, and the in-line target
/// retried on top of that companion from the restored baseline lands exactly with it.
#[cfg(unix)]
#[tokio::test]
async fn a_refused_major_restores_its_manifest_and_its_current_line_target_lands()
-> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let script = current_line_fallback_fixture(&root)?;
    let mut tool = tool();
    tool.cmd = crate::nodecmd::NodeCmd::with_bin(script.as_str());
    assert_eq!(tool.target_fallback(), TargetFallback::CurrentLine);
    let project = Project {
        root: root.clone(),
        kind: Npm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    let trial = |changes| Plan {
        changes,
        ..Plan::default()
    };
    let locked = |name: &str| -> eyre::Result<Option<String>> {
        let content = std::fs::read_to_string(root.join("package-lock.json"))?;
        Ok(locked_versions::<Npm>(&content)?.get(name).cloned())
    };

    // Initial trial: the major is refused, the companion lands.
    let initial = trial(vec![
        change("dom", "1.0.0", "2.0.0"),
        change("safe", "1.0.0", "1.1.0"),
    ]);
    let baseline = tool.mutation_journal(&project, &initial).await?;
    let mutation = PreparedMutation::prepare(&tool, &project, &initial).await?;
    let report = tool.apply(&mutation).await?;
    assert_eq!(
        report
            .applied
            .iter()
            .map(|change| format!("{}@{}", change.package.name, change.to))
            .collect::<Vec<_>>(),
        ["safe@1.1.0"]
    );
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(report.skipped[0].change.to.as_str(), "2.0.0");
    let declared = std::fs::read_to_string(root.join("package.json"))?;
    assert!(declared.contains(r#""dom": "^1.0.0""#), "{declared}");
    assert_eq!(locked("dom")?.as_deref(), Some("1.0.0"));
    assert_eq!(locked("safe")?.as_deref(), Some("1.1.0"));

    // Current-line attempt from the restored baseline, on top of the accepted companion.
    baseline.restore()?;
    let retry = trial(vec![
        change("dom", "1.0.0", "1.1.0"),
        change("safe", "1.0.0", "1.1.0"),
    ]);
    let mutation = PreparedMutation::prepare(&tool, &project, &retry).await?;
    let report = tool.apply(&mutation).await?;
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    let mut landed: Vec<String> = report
        .applied
        .iter()
        .map(|change| format!("{}@{}", change.package.name, change.to))
        .collect();
    landed.sort();
    assert_eq!(landed, ["dom@1.1.0", "safe@1.1.0"]);
    assert_eq!(locked("dom")?.as_deref(), Some("1.1.0"));
    assert_eq!(locked("safe")?.as_deref(), Some("1.1.0"));
    // The in-line target stays on the major line the manifest declares.
    let declared = std::fs::read_to_string(root.join("package.json"))?;
    assert!(!declared.contains("^2"), "{declared}");
    Ok(())
}

/// npm holds a candidate on its exact `devDependencies` pin, with the pin named,
/// while the unrelated sibling in the same batch lands, and no npm command targets the held
/// candidate.
#[cfg(unix)]
#[tokio::test]
async fn npm_holds_a_hidden_pin_and_lands_its_sibling() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let script = current_line_fallback_fixture(&root)?;
    // npm's root lock entry mirrors both manifest fields, so the lock sees the pin as one of
    // two declarations and the dependency is not pinned as a whole.
    let manifest = indoc! {r#"
        {
          "name": "app",
          "dependencies": { "dom": "^1.0.0", "safe": "^1.0.0" },
          "devDependencies": { "dom": "1.0.0" }
        }
    "#};
    std::fs::write(root.join("package.json"), manifest)?;
    let lock = std::fs::read_to_string(root.join("package-lock.json"))?.replace(
        r#""dependencies": { "dom": "^1.0.0", "safe": "^1.0.0" } }"#,
        r#""dependencies": { "dom": "^1.0.0", "safe": "^1.0.0" }, "devDependencies": { "dom": "1.0.0" } }"#,
    );
    assert!(lock.contains("devDependencies"), "{lock}");
    std::fs::write(root.join("package-lock.json"), lock)?;
    let mut tool = tool();
    tool.cmd = crate::nodecmd::NodeCmd::with_bin(script.as_str());
    let project = Project {
        root: root.clone(),
        kind: Npm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    // The lock sees the pin beside the caret, so the dependency is not pinned as a whole and the
    // planner may move it.
    let deps = tool.dependencies(&project, DepScope::Direct).await?;
    assert!(
        deps.iter()
            .any(|dep| dep.package.name == "dom" && !dep.pinned),
        "{deps:?}"
    );
    let plan = Plan {
        changes: vec![
            change("dom", "1.0.0", "1.1.0"),
            change("safe", "1.0.0", "1.1.0"),
        ],
        ..Plan::default()
    };

    let mutation = PreparedMutation::prepare(&tool, &project, &plan).await?;
    let report = tool.apply(&mutation).await?;

    assert_eq!(
        report
            .applied
            .iter()
            .map(|change| format!("{}@{}", change.package.name, change.to))
            .collect::<Vec<_>>(),
        ["safe@1.1.0"]
    );
    let [skip] = report.skipped.as_slice() else {
        eyre::bail!("one held candidate: {:?}", report.skipped)
    };
    assert_eq!(skip.change.package.name, "dom");
    assert_eq!(skip.reason, SkipReason::PinHeld);
    assert_eq!(
        skip.detail.as_deref(),
        Some(
            "the exact pin 1.0.0 in devDependencies of package.json excludes 1.1.0; \
                 pass --rewrite to rewrite it, or edit the pin"
        )
    );
    let declared = std::fs::read_to_string(root.join("package.json"))?;
    assert!(declared.contains(r#""dom": "^1.0.0""#), "{declared}");
    assert!(
        declared.contains(r#""devDependencies": { "dom": "1.0.0" }"#),
        "{declared}"
    );
    let legs = std::fs::read_to_string(root.join("legs.log"))?;
    assert!(!legs.contains("dom@"), "{legs}");
    Ok(())
}

/// npm holds a `v`-prefixed or spaced hidden pin up front like a bare one: a lone held
/// candidate runs no npm command at all and leaves every byte in place, and `--rewrite` lands
/// it on an exact pin of the target, never a caret.
#[cfg(unix)]
#[tokio::test]
async fn npm_holds_a_prefixed_hidden_pin_without_running_npm() -> eyre::Result<()> {
    for (prefix, rewritten) in [("v", ""), ("=v", "="), ("= v", "=")] {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        let script = current_line_fallback_fixture(&root)?;
        let pin = format!("{prefix}1.0.0");
        let manifest = formatdoc! {r#"
            {{
              "name": "app",
              "dependencies": {{ "dom": "^1.0.0", "safe": "^1.0.0" }},
              "devDependencies": {{ "dom": "{pin}" }}
            }}
        "#};
        std::fs::write(root.join("package.json"), &manifest)?;
        let lock = std::fs::read_to_string(root.join("package-lock.json"))?.replace(
            r#""dependencies": { "dom": "^1.0.0", "safe": "^1.0.0" } }"#,
            &format!(
                r#""dependencies": {{ "dom": "^1.0.0", "safe": "^1.0.0" }}, "devDependencies": {{ "dom": "{pin}" }} }}"#
            ),
        );
        assert!(lock.contains("devDependencies"), "{lock}");
        std::fs::write(root.join("package-lock.json"), &lock)?;
        let mut tool = tool();
        tool.cmd = crate::nodecmd::NodeCmd::with_bin(script.as_str());
        let project = Project {
            root: root.clone(),
            kind: Npm::ID,
            manifest: root.join("package.json"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let plan = |rewrite| Plan {
            changes: vec![change("dom", "1.0.0", "1.1.0")],
            rewrite,
            ..Plan::default()
        };

        let mutation = PreparedMutation::prepare(&tool, &project, &plan(RewriteMode::Auto)).await?;
        let report = tool.apply(&mutation).await?;

        assert_eq!(report.applied, [], "{pin}");
        let [skip] = report.skipped.as_slice() else {
            eyre::bail!("{pin}: one held candidate: {:?}", report.skipped)
        };
        assert_eq!(skip.reason, SkipReason::PinHeld, "{pin}");
        assert_eq!(
            skip.detail.as_deref(),
            Some(
                format!(
                    "the exact pin {pin} in devDependencies of package.json excludes 1.1.0; \
                         pass --rewrite to rewrite it, or edit the pin"
                )
                .as_str()
            )
        );
        assert_eq!(
            std::fs::read_to_string(root.join("package.json"))?,
            manifest
        );
        assert_eq!(
            std::fs::read_to_string(root.join("package-lock.json"))?,
            lock
        );
        assert!(
            !root.join("legs.log").exists(),
            "{pin}: a lone held candidate runs no npm command"
        );

        let mutation =
            PreparedMutation::prepare(&tool, &project, &plan(RewriteMode::Always)).await?;
        let report = tool.apply(&mutation).await?;

        assert!(report.skipped.is_empty(), "{pin}: {:?}", report.skipped);
        assert_eq!(
            report
                .applied
                .iter()
                .map(|change| format!("{}@{}", change.package.name, change.to))
                .collect::<Vec<_>>(),
            ["dom@1.1.0"]
        );
        let declared = std::fs::read_to_string(root.join("package.json"))?;
        assert!(
            declared.contains(&format!(
                r#""devDependencies": {{ "dom": "{rewritten}1.1.0" }}"#
            )),
            "{declared}"
        );
        assert!(declared.contains(r#""dom": "^1.1.0""#), "{declared}");
    }
    Ok(())
}

/// An npm root declaring `deps` at carets and `pinned` exactly in `devDependencies`, every
/// package locked at 1.0.0, driven by a scripted npm whose exact pin of a name lands it at the
/// requested version.
/// The pin of `second`, and any pin while `moves-pinned` exists, also floats `pinned` to
/// 1.1.0, the way npm's install can re-resolve a sibling the manifest pins.
/// A pin carrying a `--before` cutoff fails as an unresolvable historical tree.
#[cfg(unix)]
fn sibling_pin_fixture(
    root: &Utf8Path,
    manifest: &str,
    names: &[&str],
) -> eyre::Result<NpmTool<Npm>> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(root.join("package.json"), manifest)?;
    let packages = names
        .iter()
        .map(|name| format!(r#""node_modules/{name}": {{ "version": "1.0.0" }}"#))
        .collect::<Vec<_>>()
        .join(", ");
    std::fs::write(
        root.join("package-lock.json"),
        formatdoc! {r#"
            {{
                "name": "app",
                "lockfileVersion": 3,
                "packages": {{ "": {{ "name": "app" }}, {packages} }}
            }}
        "#},
    )?;
    let script = root.join("fake-npm.sh");
    std::fs::write(
        &script,
        indoc! {r#"
            #!/bin/sh
            echo "$*" >> legs.log
            set_version() {
                sed "s|\"node_modules/$1\": { \"version\": \"[^\"]*\"|\"node_modules/$1\": { \"version\": \"$2\"|" \
                  package-lock.json > package-lock.next && mv package-lock.next package-lock.json
            }
            case "$*" in
              "install --package-lock-only"*)
                exit 0 ;;
              "install "*@*" --package-lock-only"*"--before="*)
                echo "npm error code ETARGET" >&2; exit 1 ;;
              "install "*@*" --package-lock-only"*)
                name="${2%@*}"; version="${2##*@}"
                set_version "$name" "$version"
                if [ "$name" = second ] || [ -f moves-pinned ]; then set_version pinned 1.1.0; fi
                if [ "$name" = second ] && [ -f displaces-first ]; then
                    set_version first "$(cat displaces-first)"
                fi
                exit 0 ;;
            esac
            echo "unexpected args: $*" >&2; exit 1
        "#},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    let mut tool = tool();
    tool.cmd = crate::nodecmd::NodeCmd::with_bin(script.as_str());
    Ok(tool)
}

#[cfg(unix)]
fn npm_project(root: &Utf8Path) -> Project {
    Project {
        root: root.to_owned(),
        kind: Npm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    }
}

/// npm lands candidates one at a time, so each is judged against the state the earlier
/// landings left: the first lands, the second's install floats a pinned sibling and alone is
/// rolled back, and the lock keeps exactly the first candidate's result.
#[cfg(unix)]
#[tokio::test]
async fn npm_rolls_back_only_the_candidate_that_moves_a_pin() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let tool = sibling_pin_fixture(
        &root,
        indoc! {r#"
            {
              "name": "app",
              "dependencies": { "first": "^1.0.0", "second": "^1.0.0", "pinned": "^1.0.0" },
              "devDependencies": { "pinned": "1.0.0" }
            }
        "#},
        &["first", "second", "pinned"],
    )?;
    let baseline = std::fs::read_to_string(root.join("package-lock.json"))?;
    let plan = Plan {
        changes: vec![
            change("first", "1.0.0", "1.1.0"),
            change("second", "1.0.0", "1.1.0"),
        ],
        ..Plan::default()
    };

    let mutation = PreparedMutation::prepare(&tool, &npm_project(&root), &plan).await?;
    let report = tool.apply(&mutation).await?;

    assert_eq!(
        report
            .applied
            .iter()
            .map(|change| format!("{}@{}", change.package.name, change.to))
            .collect::<Vec<_>>(),
        ["first@1.1.0"]
    );
    let [skip] = report.skipped.as_slice() else {
        eyre::bail!("one rolled-back candidate: {:?}", report.skipped)
    };
    assert_eq!(skip.change.package.name, "second");
    assert_eq!(skip.reason, SkipReason::ResolverConflict);
    assert_eq!(
        skip.detail.as_deref(),
        Some(
            "the resolve moved an exact pin it was not asked to rewrite: pinned resolves to \
                 1.1.0 for package.json, whose devDependencies pins 1.0.0"
        )
    );
    // The lock is the first candidate's post-state, byte for byte.
    let first_landed = baseline.replace(
        r#""node_modules/first": { "version": "1.0.0" }"#,
        r#""node_modules/first": { "version": "1.1.0" }"#,
    );
    assert_eq!(
        std::fs::read_to_string(root.join("package-lock.json"))?,
        first_landed
    );
    let declared = std::fs::read_to_string(root.join("package.json"))?;
    assert!(declared.contains(r#""second": "^1.0.0""#), "{declared}");
    assert!(
        declared.contains(r#""devDependencies": { "pinned": "1.0.0" }"#),
        "{declared}"
    );
    Ok(())
}

/// A later candidate whose install moves an earlier landed candidate off its target is rolled
/// back, so the earlier change keeps its landing and the later one leaves no manifest edit.
#[cfg(unix)]
#[tokio::test]
async fn npm_rolls_back_a_candidate_that_displaces_an_earlier_landing() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let tool = sibling_pin_fixture(
        &root,
        indoc! {r#"
            {
              "name": "app",
              "dependencies": { "first": "^1.0.0", "second": "^1.0.0" }
            }
        "#},
        &["first", "second"],
    )?;
    // Installing `second` dedupes `first` to another release inside its widened range.
    std::fs::write(root.join("displaces-first"), "2.1.0")?;
    let baseline = std::fs::read_to_string(root.join("package-lock.json"))?;
    // Both changes are the root's own declarations, so each landing is judged on the copy the
    // root binds rather than on the name's newest copy.
    let declared_by_root = |name: &str| {
        let mut planned = change(name, "1.0.0", "2.0.0");
        planned.members = vec![MemberRef {
            name: "app".to_string(),
            path: ".".to_string(),
        }];
        planned
    };
    let plan = Plan {
        changes: vec![declared_by_root("first"), declared_by_root("second")],
        ..Plan::default()
    };

    let mutation = PreparedMutation::prepare(&tool, &npm_project(&root), &plan).await?;
    let report = tool.apply(&mutation).await?;

    assert_eq!(
        report
            .applied
            .iter()
            .map(|change| format!("{}@{}", change.package.name, change.to))
            .collect::<Vec<_>>(),
        ["first@2.0.0"]
    );
    let [skip] = report.skipped.as_slice() else {
        eyre::bail!("one rolled-back candidate: {:?}", report.skipped)
    };
    assert_eq!(skip.change.package.name, "second");
    assert_eq!(skip.reason, SkipReason::ResolverConflict);
    assert_eq!(
        skip.offending.as_ref().map(|package| package.name.as_str()),
        Some("first")
    );
    // The lock holds the first candidate's landing, and only the first range was widened.
    let first_landed = baseline.replace(
        r#""node_modules/first": { "version": "1.0.0" }"#,
        r#""node_modules/first": { "version": "2.0.0" }"#,
    );
    assert_eq!(
        std::fs::read_to_string(root.join("package-lock.json"))?,
        first_landed
    );
    let declared = std::fs::read_to_string(root.join("package.json"))?;
    assert!(declared.contains(r#""first": "^2.0.0""#), "{declared}");
    assert!(declared.contains(r#""second": "^1.0.0""#), "{declared}");
    Ok(())
}

/// A `--rewrite` pin edit is recorded when cooldown writes it, so it survives npm's retry
/// without the cutoff and the authorized-manifest restoration before it: the candidate's own
/// rewritten pin lands, while an unrelated pin the retry floats is still refused.
#[cfg(unix)]
#[tokio::test]
async fn npm_keeps_a_rewrite_authority_across_the_cutoff_retry() -> eyre::Result<()> {
    let manifest = indoc! {r#"
        {
          "name": "app",
          "dependencies": { "own": "^1.0.0", "pinned": "^1.0.0" },
          "devDependencies": { "own": "1.0.0", "pinned": "1.0.0" }
        }
    "#};
    let plan = Plan {
        changes: vec![change("own", "1.0.0", "1.1.0")],
        rewrite: RewriteMode::Always,
        ..Plan::default()
    };
    let run = |moves_pinned: bool| {
        let plan = plan.clone();
        async move {
            let dir = tempfile::tempdir()?;
            let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
                .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
            let tool = sibling_pin_fixture(&root, manifest, &["own", "pinned"])?;
            if moves_pinned {
                std::fs::write(root.join("moves-pinned"), "")?;
            }
            let project = Project {
                exclude_newer: Some("2024-01-01T00:00:00Z".to_string()),
                ..npm_project(&root)
            };
            let mutation = PreparedMutation::prepare(&tool, &project, &plan).await?;
            let report = tool.apply(&mutation).await?;
            let legs = std::fs::read_to_string(root.join("legs.log"))?;
            let declared = std::fs::read_to_string(root.join("package.json"))?;
            eyre::Ok((report, legs, declared))
        }
    };

    let (landed, legs, declared) = run(false).await?;
    assert_eq!(
        landed
            .applied
            .iter()
            .map(|change| change.package.name.as_str())
            .collect::<Vec<_>>(),
        ["own"]
    );
    assert!(landed.skipped.is_empty(), "{:?}", landed.skipped);
    assert!(
        legs.contains("--before="),
        "the first pin carried the cutoff: {legs}"
    );
    assert!(
        declared.contains(r#""devDependencies": { "own": "1.1.0", "pinned": "1.0.0" }"#),
        "{declared}"
    );

    let (refused, _, declared) = run(true).await?;
    assert!(refused.applied.is_empty(), "{:?}", refused.applied);
    let [skip] = refused.skipped.as_slice() else {
        eyre::bail!("one rolled-back candidate: {:?}", refused.skipped)
    };
    assert_eq!(skip.reason, SkipReason::ResolverConflict);
    assert_eq!(
        skip.detail.as_deref(),
        Some(
            "the resolve moved an exact pin it was not asked to rewrite: pinned resolves to \
                 1.1.0 for package.json, whose devDependencies pins 1.0.0"
        )
    );
    assert!(
        declared.contains(r#""devDependencies": { "own": "1.0.0", "pinned": "1.0.0" }"#),
        "{declared}"
    );
    Ok(())
}

/// A Bun workspace whose root declares `first`, `second`, and `pinned` at carets and whose
/// excluded-to-be member `packages/a` (`pkg-a`) pins `pinned` exactly, kept at the member's
/// nested key below the root's newer copy, driven by a scripted `bun install` that lands each
/// widened root caret at 1.1.0.
/// Landing `second` also drops the member's nested `pinned`, the way Bun dedupes a nested key
/// onto the root copy, so the member's binding falls back to `pinned@1.1.0`.
#[cfg(unix)]
fn bun_sibling_pin_fixture(root: &Utf8Path) -> eyre::Result<NpmTool<Bun>> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(
        root.join("package.json"),
        indoc! {r#"
            {
              "name": "app",
              "workspaces": ["packages/*"],
              "dependencies": { "first": "^1.0.0", "second": "^1.0.0", "pinned": "^1.0.0" }
            }
        "#},
    )?;
    std::fs::create_dir_all(root.join("packages/a"))?;
    std::fs::write(
        root.join("packages/a/package.json"),
        r#"{ "name": "pkg-a", "dependencies": { "pinned": "1.0.0" } }"#,
    )?;
    std::fs::write(
        root.join("bun.lock"),
        indoc! {r#"
            {
              "lockfileVersion": 1,
              "workspaces": {
                "": {
                  "name": "app",
                  "dependencies": {
                    "first": "^1.0.0",
                    "pinned": "^1.0.0",
                    "second": "^1.0.0",
                  },
                },
                "packages/a": {
                  "name": "pkg-a",
                  "dependencies": {
                    "pinned": "1.0.0",
                  },
                },
              },
              "packages": {
                "first": ["first@1.0.0", "", {}, "sha512-x"],

                "pinned": ["pinned@1.1.0", "", {}, "sha512-x"],

                "pkg-a": ["pkg-a@workspace:packages/a"],

                "second": ["second@1.0.0", "", {}, "sha512-x"],

                "pkg-a/pinned": ["pinned@1.0.0", "", {}, "sha512-x"],
              }
            }
        "#},
    )?;
    let script = root.join("fake-bun.sh");
    std::fs::write(
        &script,
        indoc! {r#"
            #!/bin/sh
            echo "$*" >> legs.log
            land() {
                sed -e "s|\"$1\": \[\"$1@1.0.0\"|\"$1\": [\"$1@1.1.0\"|" \
                  bun.lock > bun.next && mv bun.next bun.lock
            }
            case "$*" in
              "install --lockfile-only --ignore-scripts")
                if grep -q '"first": "1.1.0"' package.json; then land first; fi
                if grep -q '"second": "1.1.0"' package.json; then
                  land second
                  grep -v '"pkg-a/pinned"' bun.lock > bun.next && mv bun.next bun.lock
                fi
                exit 0 ;;
            esac
            echo "unexpected args: $*" >&2; exit 1
        "#},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    let cache = tempfile::tempdir()?;
    let mut tool = NpmTool::<Bun>::from_http(SharedHttp::new(
        cache.path(),
        cooldown_registry::HttpOptions::default(),
    )?);
    tool.cmd = crate::nodecmd::NodeCmd::with_bin(script.as_str());
    Ok(tool)
}

fn bun_project(root: &Utf8Path) -> Project {
    Project {
        root: root.to_owned(),
        kind: Bun::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    }
}

/// A Bun change declared by `members`, given as `(name, path)`.
fn bun_change(name: &str, from: &str, to: &str, members: &[(&str, &str)]) -> Change {
    Change {
        package: PackageId::new(Bun::ID, name, Some(NPM.to_string())),
        members: members
            .iter()
            .map(|(name, path)| MemberRef {
                name: (*name).to_string(),
                path: (*path).to_string(),
            })
            .collect(),
        ..change(name, from, to)
    }
}

/// Bun lands candidates one at a time, judging each against the state the earlier landings
/// left: the first lands, while the second's install moves an excluded member's exact pin and
/// alone is rolled back, so the lock keeps exactly the first candidate's result.
#[cfg(unix)]
#[tokio::test]
async fn bun_rolls_back_only_the_candidate_that_moves_an_excluded_members_pin() -> eyre::Result<()>
{
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let tool = bun_sibling_pin_fixture(&root)?;
    let baseline = std::fs::read_to_string(root.join("bun.lock"))?;
    let plan = Plan {
        changes: vec![
            bun_change("first", "1.0.0", "1.1.0", &[("app", ".")]),
            bun_change("second", "1.0.0", "1.1.0", &[("app", ".")]),
        ],
        excluded_members: vec![MemberRef {
            name: "pkg-a".to_string(),
            path: "packages/a".to_string(),
        }],
        ..Plan::default()
    };

    let mutation = PreparedMutation::prepare(&tool, &bun_project(&root), &plan).await?;
    let report = tool.apply(&mutation).await?;

    // The accepted candidate stays applied.
    assert_eq!(
        report
            .applied
            .iter()
            .map(|change| format!("{}@{}", change.package.name, change.to))
            .collect::<Vec<_>>(),
        ["first@1.1.0"]
    );

    // The later candidate is refused on the excluded member's pin, which it alone moved.
    let [skip] = report.skipped.as_slice() else {
        eyre::bail!("one rolled-back candidate: {:?}", report.skipped)
    };
    assert_eq!(skip.change.package.name, "second");
    assert_eq!(skip.reason, SkipReason::ResolverConflict);
    assert_eq!(
        skip.detail.as_deref(),
        Some(
            "the resolve moved an exact pin it was not asked to rewrite: pinned resolves to \
                 1.1.0 for packages/a/package.json, whose dependencies pins 1.0.0"
        )
    );

    // The lock is the first candidate's post-state, with the member's nested copy restored,
    // and both carets stay as they were, since each admits its target.
    let first_landed = baseline.replace(r#""first@1.0.0""#, r#""first@1.1.0""#);
    assert_eq!(
        std::fs::read_to_string(root.join("bun.lock"))?,
        first_landed
    );
    let declared = std::fs::read_to_string(root.join("package.json"))?;
    assert!(declared.contains(r#""first": "^1.0.0""#), "{declared}");
    assert!(declared.contains(r#""second": "^1.0.0""#), "{declared}");
    Ok(())
}

/// Bun's landing is judged at each declaring member's own binding: a newer copy another member
/// binds never stands in for the member's own, and an alias is never landed by a copy of the
/// name elsewhere.
#[test]
fn bun_landing_is_verified_at_each_declaring_member() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let project = bun_project(&root);
    let lock = |member: &str, nested: &str| {
        formatdoc! {r#"
            {{
              "lockfileVersion": 2,
              "workspaces": {{
                "": {{ "name": "app", "dependencies": {{ "chalk": "^4.1.0" }} }},
                "packages/b": {{ "name": "pkg-b", "dependencies": {{ "chalk": "{member}" }} }},
              }},
              "packages": {{
                "chalk": ["chalk@4.1.2", "", {{}}, "sha512-x"],
                "pkg-b": ["pkg-b@workspace:packages/b"],
                {nested}
              }},
            }}
        "#}
    };
    let to = |version: &str| bun_change("chalk", "4.1.0", version, &[("pkg-b", "packages/b")]);

    // The member keeps its nested copy below the root's newer one.
    let nested = r#""pkg-b/chalk": ["chalk@4.1.0", "", {}, "sha512-x"],"#;
    std::fs::write(root.join("bun.lock"), lock("4.1.0", nested))?;
    assert!(!exact_target_reached::<Bun>(&project, &to("4.1.2"), None)?);
    assert!(exact_target_reached::<Bun>(&project, &to("4.1.0"), None)?);

    // The member binds the root copy once its nested one is gone.
    std::fs::write(root.join("bun.lock"), lock("^4.1.0", ""))?;
    assert!(exact_target_reached::<Bun>(&project, &to("4.1.2"), None)?);

    // An alias is no copy of the name, so the root's copy at the target never lands it.
    let aliased = r#""pkg-b/chalk": ["other@4.1.0", "", {}, "sha512-x"],"#;
    std::fs::write(root.join("bun.lock"), lock("npm:other@4.1.0", aliased))?;
    assert!(!exact_target_reached::<Bun>(&project, &to("4.1.2"), None)?);
    assert!(!exact_target_reached::<Bun>(&project, &to("4.1.0"), None)?);

    // A member that also declares the name as a peer is judged on the copy its key records,
    // here the root's bare key, since it has no nested one.
    let peer = lock("^4.1.0", "").replace(
        r#""dependencies": { "chalk": "^4.1.0" } },"#,
        r#""dependencies": { "chalk": "^4.1.0" }, "peerDependencies": { "chalk": "^4.0.0" } },"#,
    );
    assert!(peer.contains("peerDependencies"), "{peer}");
    std::fs::write(root.join("bun.lock"), &peer)?;
    assert!(exact_target_reached::<Bun>(&project, &to("4.1.2"), None)?);
    assert!(!exact_target_reached::<Bun>(&project, &to("4.1.0"), None)?);

    // A member with a known binding beside it is still judged on its own copy.
    let both = Change {
        members: vec![
            MemberRef {
                name: "pkg-b".to_string(),
                path: "packages/b".to_string(),
            },
            MemberRef {
                name: "pkg-c".to_string(),
                path: "packages/c".to_string(),
            },
        ],
        ..to("4.1.2")
    };
    let mixed = peer.replace(
        r#""pkg-b": ["pkg-b@workspace:packages/b"],"#,
        indoc! {r#"
            "pkg-b": ["pkg-b@workspace:packages/b"],
            "pkg-c": ["pkg-c@workspace:packages/c"],
            "pkg-c/chalk": ["chalk@4.1.0", "", {}, "sha512-x"],
        "#},
    );
    let mixed = mixed.replace(
        r#""packages/b": {"#,
        r#""packages/c": { "name": "pkg-c", "dependencies": { "chalk": "4.1.0" } }, "packages/b": {"#,
    );
    std::fs::write(root.join("bun.lock"), &mixed)?;
    assert_eq!(
        Bun::member_attribution(&mixed).resolution("packages/c", "chalk"),
        MemberResolution::Resolved("4.1.0")
    );
    assert!(!exact_target_reached::<Bun>(&project, &both, None)?);
    Ok(())
}

/// The Bun inventory attributes each resolved copy to the members binding it, so a version
/// only an alias installs is no member's, and an exact copy every declaration pins is held.
#[tokio::test]
async fn bun_inventory_attributes_each_member_its_own_copy() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    std::fs::write(root.join("bun.lock"), crate::lock::bun_fixtures::WORKSPACES)?;
    // The manifests the fixture's workspace entries copy.
    for (path, manifest) in [
        (
            "",
            r#"{ "name": "root", "workspaces": ["packages/*"], "dependencies": { "chalk": "4.1.2", "is-number": "^7.0.0" } }"#,
        ),
        (
            "packages/a",
            r#"{ "name": "pkg-a", "dependencies": { "chalk": "4.1.0", "@types/node": "20.0.0" } }"#,
        ),
        (
            "packages/b",
            r#"{ "name": "pkg-b", "dependencies": { "chalk": "4.1.2", "pkg-a": "workspace:*", "isnum": "npm:is-number@6.0.0" } }"#,
        ),
        (
            "packages/scoped",
            r#"{ "name": "@acme/scoped", "devDependencies": { "chalk": "5.3.0", "@types/node": "20.1.0" } }"#,
        ),
    ] {
        std::fs::create_dir_all(root.join(path))?;
        std::fs::write(root.join(path).join("package.json"), manifest)?;
    }
    let tool = NpmTool::<Bun>::from_http(SharedHttp::new(
        dir.path().join("cache").as_path(),
        cooldown_registry::HttpOptions::default(),
    )?);

    let deps = tool
        .dependencies(&bun_project(&root), DepScope::Graph)
        .await?;
    let mut rows: Vec<String> = deps
        .iter()
        .filter(|dep| dep.direct)
        .map(|dep| {
            let members = dep
                .members
                .iter()
                .map(|member| member.name.as_str())
                .collect::<Vec<_>>()
                .join(",");
            let pinned = if dep.pinned { " pinned" } else { "" };
            format!("{}@{} [{members}]{pinned}", dep.package.name, dep.current)
        })
        .collect();
    rows.sort();

    // Each copy belongs to its own members; the alias's target and every transitive are no
    // member's.
    assert_eq!(
        rows,
        [
            "@types/node@20.0.0 [pkg-a] pinned",
            "@types/node@20.1.0 [@acme/scoped] pinned",
            "chalk@4.1.0 [pkg-a] pinned",
            "chalk@4.1.2 [root,pkg-b] pinned",
            "chalk@5.3.0 [@acme/scoped] pinned",
            "is-number@7.0.0 [root]",
        ]
    );
    assert!(
        deps.iter().any(|dep| dep.package.name == "is-number"
            && dep.current.as_str() == "6.0.0"
            && !dep.direct),
        "{deps:?}"
    );
    Ok(())
}

/// A git identity's inner `@` must not make a registry package: the lock's `pkg` is a git
/// dependency, so neither a row for it nor one for its `pkg@git+ssh://git` split reaches
/// evaluation, while the registry copy beside it still does.
#[tokio::test]
async fn bun_git_identity_is_not_a_registry_package() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    std::fs::write(
        root.join("bun.lock"),
        indoc! {r#"
            {
                "lockfileVersion": 1,
                "workspaces": {
                    "": {
                        "name": "root",
                        "dependencies": {
                            "chalk": "4.1.2",
                            "pkg": "git+ssh://git@github.com/x/pkg.git#abc123",
                        },
                    },
                },
                "packages": {
                    "chalk": ["chalk@4.1.2", "", {}, "sha512-a"],
                    "pkg": ["pkg@git+ssh://git@github.com/x/pkg.git#abc123", {}],
                },
            }"#},
    )?;
    std::fs::write(
        root.join("package.json"),
        indoc! {r#"
            {
                "name": "root",
                "dependencies": {
                    "chalk": "4.1.2",
                    "pkg": "git+ssh://git@github.com/x/pkg.git#abc123"
                }
            }"#},
    )?;
    let tool = NpmTool::<Bun>::from_http(SharedHttp::new(
        dir.path().join("cache").as_path(),
        cooldown_registry::HttpOptions::default(),
    )?);

    let deps = tool
        .dependencies(&bun_project(&root), DepScope::Graph)
        .await?;
    let rows: Vec<String> = deps
        .iter()
        .map(|dep| format!("{}@{}", dep.package.name, dep.current.as_str()))
        .collect();
    assert_eq!(rows, ["chalk@4.1.2"]);
    Ok(())
}

/// A name the root and a member each declare both as a dev dependency and as a peer stays
/// direct, each copy attributed to the member whose key records it and bounded by its
/// declarations, though the lock leaves which copy each finally binds unknown.
#[tokio::test]
async fn bun_peer_and_dev_declarations_stay_direct() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    std::fs::write(
        root.join("bun.lock"),
        crate::lock::bun_fixtures::ROOT_PEER_AND_DEV,
    )?;
    // The manifests the fixture's workspace entries copy.
    for (path, manifest) in [
        (
            "",
            r#"{ "name": "root", "workspaces": ["packages/*"], "devDependencies": { "chalk": ">=4.1.0 <4.2.0" }, "peerDependencies": { "chalk": "^4.0.0" } }"#,
        ),
        (
            "packages/a",
            r#"{ "name": "pkg-a", "devDependencies": { "chalk": "4.1.0" }, "peerDependencies": { "chalk": ">=4.0.0 <5.0.0" } }"#,
        ),
    ] {
        std::fs::create_dir_all(root.join(path))?;
        std::fs::write(root.join(path).join("package.json"), manifest)?;
    }
    let tool = NpmTool::<Bun>::from_http(SharedHttp::new(
        dir.path().join("cache").as_path(),
        cooldown_registry::HttpOptions::default(),
    )?);
    let project = bun_project(&root);
    let rows = |deps: &[Dependency]| {
        let mut rows: Vec<String> = deps
            .iter()
            .filter(|dep| dep.package.name == "chalk")
            .map(|dep| {
                let members = dep
                    .members
                    .iter()
                    .map(|member| member.name.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                let bound = if dep.declared_bound.is_some() {
                    " bounded"
                } else {
                    ""
                };
                format!(
                    "chalk@{} direct={} [{members}]{bound}",
                    dep.current, dep.direct
                )
            })
            .collect();
        rows.sort();
        rows
    };
    // Each member owns the copy its own key records; the member's exact dev pin is no upper
    // bound, while the root's range is.
    let expected = [
        "chalk@4.1.0 direct=true [pkg-a]",
        "chalk@4.1.2 direct=true [root] bounded",
    ];

    // Both copies are direct rows of the upgrade inventory.
    let direct = tool.dependencies(&project, DepScope::Direct).await?;
    assert_eq!(rows(&direct), expected);

    // The graph inventory classifies them direct too, beside a transitive that stays one.
    let graph = tool.dependencies(&project, DepScope::Graph).await?;
    assert_eq!(rows(&graph), expected);
    assert!(
        graph
            .iter()
            .any(|dep| dep.package.name == "ansi-styles" && !dep.direct),
        "{graph:?}"
    );
    Ok(())
}

/// A project on the [`ALIAS_BESIDE_TRANSITIVE`](crate::lock::bun_fixtures::ALIAS_BESIDE_TRANSITIVE)
/// lock with the manifests its workspace entries copy, the cache under `root`.
fn bun_alias_project(root: &Utf8Path) -> eyre::Result<NpmTool<Bun>> {
    std::fs::write(
        root.join("bun.lock"),
        crate::lock::bun_fixtures::ALIAS_BESIDE_TRANSITIVE,
    )?;
    std::fs::write(
        root.join("package.json"),
        r#"{ "name": "root", "workspaces": ["packages/*"], "dependencies": { "log-symbols": "4.1.0" } }"#,
    )?;
    std::fs::create_dir_all(root.join("packages/b"))?;
    std::fs::write(
        root.join("packages/b/package.json"),
        r#"{ "name": "pkg-b", "dependencies": { "chalk": "npm:is-number@6.0.0" } }"#,
    )?;
    Ok(NpmTool::<Bun>::from_http(SharedHttp::new(
        root.join(".cache").as_std_path(),
        cooldown_registry::HttpOptions::default(),
    )?))
}

/// A version 0 `bun.lock` of a workspace binds a member through its workspace package row,
/// which cooldown does not model, so it attributes no copy to any member and the root's
/// declared `ms` plans without members: no declaration is proven to own it, so it is held
/// before Bun runs rather than judged by a copy of the name elsewhere, which a newer
/// transitive one would hide.
#[cfg(unix)]
#[tokio::test]
async fn bun_holds_a_candidate_no_member_owns() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let manifest = r#"{ "name": "root", "workspaces": ["packages/*"], "dependencies": { "ms": "~2.0.0", "debug": "4.3.7" } }"#;
    let lock = crate::lock::bun_fixtures::V0_WORKSPACE;
    std::fs::write(root.join("package.json"), manifest)?;
    std::fs::write(root.join("bun.lock"), lock)?;
    std::fs::create_dir_all(root.join("packages/a"))?;
    std::fs::write(
        root.join("packages/a/package.json"),
        r#"{ "name": "pkg-a", "dependencies": { "is-number": "7.0.0" } }"#,
    )?;
    let script = root.join("fake-bun.sh");
    std::fs::write(
        &script,
        indoc! {r#"
            #!/bin/sh
            echo "$*" >> legs.log
            exit 1
        "#},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    let mut tool = NpmTool::<Bun>::from_http(SharedHttp::new(
        root.join(".cache").as_std_path(),
        cooldown_registry::HttpOptions::default(),
    )?);
    tool.cmd = crate::nodecmd::NodeCmd::with_bin(script.as_str());
    let project = bun_project(&root);
    let graph = tool.dependencies(&project, DepScope::Graph).await?;
    let Some(ms) = graph
        .iter()
        .find(|dep| dep.package.name == "ms" && dep.current.as_str() == "2.0.0")
    else {
        eyre::bail!("the root's ms row is missing: {graph:?}")
    };
    assert!(ms.direct && ms.members.is_empty(), "{ms:?}");
    let plan = Plan {
        changes: vec![bun_change("ms", "2.0.0", "2.1.2", &[])],
        ..Plan::default()
    };

    let mutation = PreparedMutation::prepare(&tool, &project, &plan).await?;
    let report = tool.apply(&mutation).await?;

    assert_eq!(report.applied, []);
    let [skip] = report.skipped.as_slice() else {
        eyre::bail!("one held candidate: {:?}", report.skipped)
    };
    assert_eq!(skip.reason, SkipReason::NotEligible);
    assert!(!root.join("legs.log").exists(), "Bun ran");
    assert_eq!(
        std::fs::read_to_string(root.join("package.json"))?,
        manifest
    );
    assert_eq!(std::fs::read_to_string(root.join("bun.lock"))?, lock);
    Ok(())
}

/// A member aliasing a name to another package owns none of the name's registry copies, so the
/// root's transitive copy stays a memberless transitive row, which excluding the member cannot
/// prune, while the member's declaration is still shown.
#[tokio::test]
async fn bun_alias_owns_no_registry_copy_of_its_name() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let tool = bun_alias_project(&root)?;
    let project = bun_project(&root);

    // The transitive copy is no member's, whether or not the member is excluded.
    let graph = tool.dependencies(&project, DepScope::Graph).await?;
    let Some(chalk) = graph
        .iter()
        .find(|dep| dep.package.name == "chalk" && dep.current.as_str() == "4.1.2")
    else {
        eyre::bail!("the transitive chalk row is missing: {graph:?}")
    };
    assert!(!chalk.direct, "{chalk:?}");
    assert_eq!(chalk.members, []);
    let excluded = HashSet::from(["packages/b".to_string()]);
    let content = std::fs::read_to_string(root.join("bun.lock"))?;
    assert_eq!(
        Bun::member_sources_excluding(&content, &excluded).members_for("chalk", "4.1.2"),
        Bun::member_sources(&content).members_for("chalk", "4.1.2"),
    );

    // The member's own declaration is still shown, bound to no registry version.
    let declarations = tool.declarations(&project, "chalk").await?;
    let [declaration] = declarations.as_slice() else {
        eyre::bail!("one declaration: {declarations:?}")
    };
    assert_eq!(declaration.member.path, "packages/b");
    assert_eq!(declaration.range.as_deref(), Some("npm:is-number@6.0.0"));
    assert_eq!(declaration.resolved, None);
    Ok(())
}

/// A name a colliding member declares is unattributed, so no member owns a copy of it, yet the
/// root and the sibling still show the copy the lock proves they bind; only the colliding
/// member's binding is unknown.
#[tokio::test]
async fn bun_declarations_show_proven_bindings_of_an_unattributed_name() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    std::fs::write(
        root.join("bun.lock"),
        crate::lock::bun_fixtures::COLLIDING_MEMBER,
    )?;
    let manifests = [
        (
            "package.json",
            r#"{ "name": "root", "workspaces": ["packages/*"], "dependencies": { "chalk": "4.1.2", "is-number": "7.0.0" } }"#,
        ),
        (
            "packages/a/package.json",
            r#"{ "name": "is-number", "version": "1.0.0", "dependencies": { "chalk": "4.1.0" } }"#,
        ),
        (
            "packages/b/package.json",
            r#"{ "name": "pkg-b", "dependencies": { "chalk": "4.1.2" } }"#,
        ),
    ];
    for (path, contents) in manifests {
        let path = root.join(path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, contents)?;
    }
    let tool = NpmTool::<Bun>::from_http(SharedHttp::new(
        root.join(".cache").as_std_path(),
        cooldown_registry::HttpOptions::default(),
    )?);

    let declarations = tool.declarations(&bun_project(&root), "chalk").await?;

    let shown: Vec<(&str, Option<&str>)> = declarations
        .iter()
        .map(|declaration| {
            (
                declaration.member.path.as_str(),
                declaration.resolved.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            (".", Some("4.1.2")),
            ("packages/a", None),
            ("packages/b", Some("4.1.2")),
        ]
    );
    Ok(())
}

/// A landing that changes nothing never lands a candidate whose only declaring member aliases
/// the name, even though a registry copy of the name elsewhere already sits at the target.
#[cfg(unix)]
#[tokio::test]
async fn bun_alias_is_not_landed_by_an_unrelated_copy() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let mut tool = bun_alias_project(&root)?;
    let script = root.join("fake-bun.sh");
    std::fs::write(
        &script,
        indoc! {r#"
            #!/bin/sh
            echo "$*" >> legs.log
            [ "$*" = "install --lockfile-only --ignore-scripts" ] && exit 0
            echo "unexpected args: $*" >&2; exit 1
        "#},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    tool.cmd = crate::nodecmd::NodeCmd::with_bin(script.as_str());
    let lock = std::fs::read_to_string(root.join("bun.lock"))?;
    let plan = Plan {
        changes: vec![bun_change(
            "chalk",
            "4.1.0",
            "4.1.2",
            &[("pkg-b", "packages/b")],
        )],
        ..Plan::default()
    };

    let mutation = PreparedMutation::prepare(&tool, &bun_project(&root), &plan).await?;
    let report = tool.apply(&mutation).await?;

    // The no-op relock ran, yet nothing is reported applied.
    assert!(std::fs::read_to_string(root.join("legs.log"))?.contains("install"));
    assert_eq!(report.applied, []);
    let [skip] = report.skipped.as_slice() else {
        eyre::bail!("one held candidate: {:?}", report.skipped)
    };
    assert_eq!(skip.change.package.name, "chalk");
    assert_eq!(std::fs::read_to_string(root.join("bun.lock"))?, lock);
    Ok(())
}

/// A member whose binding the lock leaves undetermined lands on the copy its key records, the
/// one the executor's final check reads, never on the name's newest copy elsewhere: a newer
/// transitive copy does not miss a landed target, and one at the target does not land a member
/// left behind.
#[test]
fn bun_uncertain_member_lands_on_its_recorded_copy() -> eyre::Result<()> {
    let after = LandedLock::of::<Bun>(crate::lock::bun_fixtures::PEER_BESIDE_TRANSITIVE, None)?;
    let member = [("pkg-b", "packages/b")];

    assert!(after.reached(&bun_change("chalk", "4.0.0", "4.1.0", &member)));
    assert!(!after.reached(&bun_change("chalk", "4.1.0", "5.6.2", &member)));
    Ok(())
}

/// A member declaring a name as a dev range and a peer owns only the copy its key records, so
/// the root's transitive copy of another line stays a memberless transitive row that excluding
/// the member cannot prune, while the member's own copy stays direct with its bound.
#[tokio::test]
async fn bun_uncertain_member_owns_no_transitive_line() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let lock = crate::lock::bun_fixtures::PEER_BESIDE_TRANSITIVE;
    std::fs::write(root.join("bun.lock"), lock)?;
    std::fs::write(
        root.join("package.json"),
        r#"{ "name": "root", "workspaces": ["packages/*"], "dependencies": { "log-symbols": "6.0.0" } }"#,
    )?;
    std::fs::create_dir_all(root.join("packages/b"))?;
    std::fs::write(
        root.join("packages/b/package.json"),
        r#"{ "name": "pkg-b", "devDependencies": { "chalk": ">=4.1.0 <4.1.1" }, "peerDependencies": { "chalk": "^4.0.0" } }"#,
    )?;
    let tool = NpmTool::<Bun>::from_http(SharedHttp::new(
        root.join(".cache").as_std_path(),
        cooldown_registry::HttpOptions::default(),
    )?);

    let graph = tool
        .dependencies(&bun_project(&root), DepScope::Graph)
        .await?;
    let row = |version: &str| {
        graph
            .iter()
            .find(|dep| dep.package.name == "chalk" && dep.current.as_str() == version)
    };

    // The transitive line is no member's, so no exclusion can prune it.
    let Some(transitive) = row("5.6.2") else {
        eyre::bail!("the transitive chalk row is missing: {graph:?}")
    };
    assert!(!transitive.direct, "{transitive:?}");
    assert_eq!(transitive.members, []);

    // The member's own copy is direct, attributed to it, and bounded by its range.
    let Some(own) = row("4.1.0") else {
        eyre::bail!("the member's chalk row is missing: {graph:?}")
    };
    assert!(own.direct, "{own:?}");
    assert_eq!(
        own.members
            .iter()
            .map(|member| member.path.as_str())
            .collect::<Vec<_>>(),
        ["packages/b"]
    );
    assert_eq!(own.declared_bound.as_deref(), Some(">=4.1.0 <4.1.1"));

    // Excluding the member leaves the transitive line untouched.
    let excluded = HashSet::from(["packages/b".to_string()]);
    assert_eq!(
        Bun::member_sources_excluding(lock, &excluded).members_for("chalk", "5.6.2"),
        Bun::member_sources(lock).members_for("chalk", "5.6.2"),
    );
    Ok(())
}

/// The per-package post-apply diff fails the batch when the on-disk lock turns unparsable
/// during the apply loop: the journaled BEFORE parsed fine, but the AFTER is new content whose
/// failed parse must surface instead of diffing as an empty graph that hides every move.
#[tokio::test]
async fn apply_fails_closed_when_the_post_apply_lock_is_unparsable() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    std::fs::write(root.join("package.json"), r#"{ "name": "root" }"#)?;
    std::fs::write(
        root.join("package-lock.json"),
        indoc! {r#"{
            "name": "root",
            "lockfileVersion": 3,
            "packages": {
                "": { "name": "root" },
                "node_modules/nanoid": { "version": "3.1.0" }
            }
        }"#},
    )?;
    let project = Project {
        root: root.clone(),
        kind: Npm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    // No candidate runs, so the batch goes straight to the final before/after diff; a
    // candidate would refuse to start from a lock that changed since the journal.
    let plan = Plan {
        rewrite: RewriteMode::Always,
        ..Plan::default()
    };
    let tool = tool();
    let mutation = PreparedMutation::prepare(&tool, &project, &plan).await?;
    // Corrupt the on-disk lock after the journal captured the valid pre-apply copy — the
    // shape of a driver run that exits 0 but writes a lock the strict parse rejects.
    std::fs::write(root.join("package-lock.json"), r#"{ "lockfileVersion": 3,"#)?;

    let error = tool
        .apply(&mutation)
        .await
        .expect_err("an unparsable post-apply lock must fail the batch, not diff as empty");
    assert!(
        matches!(error, CoreError::Parse(_)),
        "npm's strict lock parse error propagates, got: {error:?}"
    );
    Ok(())
}
