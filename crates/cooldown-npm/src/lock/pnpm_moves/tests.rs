use super::compare_lock;
use crate::lock::{NodeLock as _, Pnpm};
use camino::Utf8PathBuf;
use color_eyre::eyre;
use cooldown_core::{
    CoreError, FileImages, LockComparison, LockMove, MemberRef, PackageId, UpdateKind, Version,
};
use indoc::{formatdoc, indoc};
use std::collections::HashMap;

/// `text` with each non-empty line indented by `by` spaces, to nest it under a YAML key.
fn indented(text: &str, by: usize) -> String {
    text.lines()
        .map(|line| {
            if line.is_empty() {
                "\n".to_owned()
            } else {
                format!("{:by$}{line}\n", "")
            }
        })
        .collect()
}

/// A lock whose `importers:` are the entries `importers` spells from column zero, whose
/// `packages:` record every one of `releases` (each `name@version`) with a registry integrity,
/// and whose `snapshots:` are the entries `snapshots` spells from column zero plus an empty entry
/// for every release `snapshots` does not key itself.
fn lock(importers: &str, releases: &[&str], snapshots: &str) -> String {
    let packages: String = releases
        .iter()
        .map(|release| {
            formatdoc! {"

                '{release}':
                  resolution: {{integrity: sha512-x}}
            "}
        })
        .collect();
    let missing: Vec<String> = releases
        .iter()
        .filter(|release| {
            !snapshots
                .lines()
                .any(|line| line.starts_with(&format!("{release}:")))
        })
        .map(|release| format!("\n'{release}': {{}}\n"))
        .collect();
    let snapshots = format!("{snapshots}{}", missing.concat());
    formatdoc! {"
        lockfileVersion: '9.0'

        importers:

        {importers}
        packages:
        {packages}
        snapshots:
        {snapshots}
    ", importers = indented(importers, 2), packages = indented(&packages, 2), snapshots = indented(&snapshots, 2)}
}

/// A root importer listing each `key: version` under `dependencies`.
fn root(dependencies: &[(&str, &str)]) -> String {
    let entries: String = dependencies
        .iter()
        .map(|(key, version)| {
            formatdoc! {"
                {key}:
                  specifier: '*'
                  version: {version}
            "}
        })
        .collect();
    formatdoc! {"
        .:
          dependencies:
        {entries}", entries = indented(&entries, 4)}
}

/// A lock whose root importer lists `leaf` at `version` and whose only release, `leaf@{version}`,
/// is resolved by `resolution`.
fn single(version: &str, resolution: &str) -> String {
    formatdoc! {"
        lockfileVersion: '9.0'

        importers:

          .:
            dependencies:
              leaf:
                specifier: '*'
                version: {version}

        packages:

          leaf@{version}:
            resolution: {resolution}

        snapshots:

          leaf@{version}: {{}}
    "}
}

/// Compares two locks with no manifest captured, leaving out the versions the later lock
/// records, which these tests of moves do not check.
fn compare(before: &str, after: &str) -> eyre::Result<LockComparison> {
    Ok(LockComparison {
        locked: HashMap::new(),
        ..compare_lock(before, after, &FileImages::new())?
    })
}

/// The importer at `path`, its member named `name`.
fn importer(path: &str, name: &str) -> MemberRef {
    MemberRef {
        name: name.to_owned(),
        path: path.to_owned(),
    }
}

/// An upgrade of the npm package `name` that nothing else labels alike.
fn moved(name: &str, from: &str, to: &str, kind: UpdateKind, members: Vec<MemberRef>) -> LockMove {
    LockMove {
        package: PackageId::new(Pnpm::ID, name, Some("npm".to_owned())),
        from: Version::new(from),
        to: Version::new(to),
        kind,
        downgrade: false,
        label_shared: false,
        members,
    }
}

/// `apps/web` moving `leaf` `1.0.0 → 2.0.0` while `apps/api` moves it `2.0.0 → 3.0.0` are two
/// moves, each with its own importer, never one chained `1.0.0 → 3.0.0`.
#[test]
fn touching_moves_of_two_importers_stay_two_moves() -> eyre::Result<()> {
    let importers = |web: &str, api: &str| {
        formatdoc! {"
            apps/api:
              dependencies:
                leaf:
                  specifier: '*'
                  version: {api}

            apps/web:
              dependencies:
                leaf:
                  specifier: '*'
                  version: {web}
        "}
    };
    let before = lock(
        &importers("1.0.0", "2.0.0"),
        &["leaf@1.0.0", "leaf@2.0.0"],
        "",
    );
    let after = lock(
        &importers("2.0.0", "3.0.0"),
        &["leaf@2.0.0", "leaf@3.0.0"],
        "",
    );

    // Each importer's requirement moves on its own, and the departed 1.0.0 and the arrived 3.0.0
    // are both endpoints, so nothing is unpaired.
    assert_eq!(
        compare(&before, &after)?,
        LockComparison {
            moves: vec![
                moved(
                    "leaf",
                    "1.0.0",
                    "2.0.0",
                    UpdateKind::Major,
                    vec![importer("apps/web", "apps/web")],
                ),
                moved(
                    "leaf",
                    "2.0.0",
                    "3.0.0",
                    UpdateKind::Major,
                    vec![importer("apps/api", "apps/api")],
                ),
            ],
            unpaired: false,
            locked: HashMap::new(),
        }
    );
    Ok(())
}

/// A copy added for a new dependent beside one that a vanished dependent bound is no move, even
/// when the new copy is the name's newest: nothing pairs by name or version.
#[test]
fn a_copy_added_for_another_dependent_is_no_move() -> eyre::Result<()> {
    let before = lock(
        &root(&[("old", "1.0.0")]),
        &["old@1.0.0", "leaf@1.0.0"],
        indoc! {"
            old@1.0.0:
              dependencies:
                leaf: 1.0.0
        "},
    );
    let after = lock(
        &root(&[("new", "1.0.0")]),
        &["new@1.0.0", "leaf@1.1.0"],
        indoc! {"
            new@1.0.0:
              dependencies:
                leaf: 1.1.0
        "},
    );

    // One `leaf` release left and another arrived with no move between them, while `old` and
    // `new` only left and joined.
    assert_eq!(
        compare(&before, &after)?,
        LockComparison {
            moves: vec![],
            unpaired: true,
            locked: HashMap::new(),
        }
    );
    Ok(())
}

/// A requirement of a holder whose key changed, by its peer context or its version, has no
/// continuation, so the release it bound and the one it binds are unpaired.
#[test]
fn a_changed_holder_continues_no_requirement() -> eyre::Result<()> {
    let holder = |key: &str, leaf: &str| {
        formatdoc! {"
            {key}:
              dependencies:
                leaf: {leaf}
        "}
    };

    // Peer context
    let before = lock(
        &root(&[("p", "1.0.0(peer@1.0.0)")]),
        &["p@1.0.0", "peer@1.0.0", "leaf@1.0.0"],
        &holder("p@1.0.0(peer@1.0.0)", "1.0.0"),
    );
    let after = lock(
        &root(&[("p", "1.0.0(peer@2.0.0)")]),
        &["p@1.0.0", "peer@2.0.0", "leaf@1.1.0"],
        &holder("p@1.0.0(peer@2.0.0)", "1.1.0"),
    );
    // `p` itself kept its version and changed only its peer context, which is no move either.
    assert_eq!(
        compare(&before, &after)?,
        LockComparison {
            moves: vec![],
            unpaired: true,
            locked: HashMap::new(),
        }
    );

    // Version
    let before = lock(
        &root(&[("p", "1.0.0")]),
        &["p@1.0.0", "leaf@1.0.0"],
        &holder("p@1.0.0", "1.0.0"),
    );
    let after = lock(
        &root(&[("p", "1.1.0")]),
        &["p@1.1.0", "leaf@1.1.0"],
        &holder("p@1.1.0", "1.1.0"),
    );
    // The importer's `p` moves, while `leaf`, held by `p@1.0.0` and then by `p@1.1.0`, does not.
    assert_eq!(
        compare(&before, &after)?,
        LockComparison {
            moves: vec![moved(
                "p",
                "1.0.0",
                "1.1.0",
                UpdateKind::Minor,
                vec![importer(".", ".")],
            )],
            unpaired: true,
            locked: HashMap::new(),
        }
    );
    Ok(())
}

/// A requirement keeps its holder's peer context, so two contexts of one package version move
/// their own bindings.
#[test]
fn each_peer_context_of_a_holder_moves_its_own_requirement() -> eyre::Result<()> {
    let snapshots = |first: &str, second: &str| {
        formatdoc! {"
            p@1.0.0(peer@1.0.0):
              dependencies:
                leaf: {first}

            p@1.0.0(peer@2.0.0):
              dependencies:
                leaf: {second}

            q@1.0.0:
              dependencies:
                p: 1.0.0(peer@2.0.0)
        "}
    };
    let importers = root(&[("p", "1.0.0(peer@1.0.0)"), ("q", "1.0.0")]);
    let releases = |leaves: &[&'static str]| {
        let mut releases = vec!["p@1.0.0", "q@1.0.0", "peer@1.0.0", "peer@2.0.0"];
        releases.extend_from_slice(leaves);
        releases
    };
    let before = lock(
        &importers,
        &releases(&["leaf@1.0.0", "leaf@2.0.0"]),
        &snapshots("1.0.0", "2.0.0"),
    );
    let after = lock(
        &importers,
        &releases(&["leaf@1.1.0", "leaf@2.1.0"]),
        &snapshots("1.1.0", "2.1.0"),
    );

    assert_eq!(
        compare(&before, &after)?,
        LockComparison {
            moves: vec![
                moved("leaf", "1.0.0", "1.1.0", UpdateKind::Minor, vec![],),
                moved("leaf", "2.0.0", "2.1.0", UpdateKind::Minor, vec![],),
            ],
            unpaired: false,
            locked: HashMap::new(),
        }
    );
    Ok(())
}

/// Two peer contexts of one target release are two records, so the requirements moving each to
/// the same next version are two moves rather than one.
#[test]
fn peer_variants_of_a_target_are_not_merged() -> eyre::Result<()> {
    let snapshots = |version: &str| {
        formatdoc! {"
            a@1.0.0:
              dependencies:
                leaf: {version}(peer@1.0.0)

            b@1.0.0:
              dependencies:
                leaf: {version}(peer@2.0.0)

            leaf@{version}(peer@1.0.0): {{}}

            leaf@{version}(peer@2.0.0): {{}}
        "}
    };
    let importers = root(&[("a", "1.0.0"), ("b", "1.0.0")]);
    let releases =
        |leaf: &'static str| vec!["a@1.0.0", "b@1.0.0", "peer@1.0.0", "peer@2.0.0", leaf];
    let before = lock(&importers, &releases("leaf@1.0.0"), &snapshots("1.0.0"));
    let after = lock(&importers, &releases("leaf@1.1.0"), &snapshots("1.1.0"));

    assert_eq!(
        compare(&before, &after)?,
        LockComparison {
            moves: vec![
                moved("leaf", "1.0.0", "1.1.0", UpdateKind::Minor, vec![],),
                moved("leaf", "1.0.0", "1.1.0", UpdateKind::Minor, vec![],),
            ],
            unpaired: false,
            locked: HashMap::new(),
        }
    );
    Ok(())
}

/// An alias keeps its own key, so the aliased copy and the plain one move apart, each named by
/// its real package; an alias retargeted onto another package moves nothing.
#[test]
fn an_alias_moves_by_its_own_key_and_real_package() -> eyre::Result<()> {
    let snapshots = |plain: &str, aliased: &str| {
        formatdoc! {"
            p@1.0.0:
              dependencies:
                leaf: {plain}
                old-leaf: {aliased}
        "}
    };
    let importers = root(&[("p", "1.0.0")]);
    let before = lock(
        &importers,
        &["p@1.0.0", "leaf@1.0.0", "leaf@2.0.0"],
        &snapshots("2.0.0", "leaf@1.0.0"),
    );
    let after = lock(
        &importers,
        &["p@1.0.0", "leaf@1.1.0", "leaf@2.0.0"],
        &snapshots("2.0.0", "leaf@1.1.0"),
    );
    assert_eq!(
        compare(&before, &after)?,
        LockComparison {
            moves: vec![moved("leaf", "1.0.0", "1.1.0", UpdateKind::Minor, vec![],)],
            unpaired: false,
            locked: HashMap::new(),
        }
    );

    // Retargeted onto `other`, the alias ends on another package, and `leaf@1.0.0` merely left.
    let retargeted = lock(
        &importers,
        &["p@1.0.0", "other@1.1.0", "leaf@2.0.0"],
        &snapshots("2.0.0", "other@1.1.0"),
    );
    assert_eq!(
        compare(&before, &retargeted)?,
        LockComparison {
            moves: vec![],
            unpaired: false,
            locked: HashMap::new(),
        }
    );
    Ok(())
}

/// An importer's requirement names its member, in whichever dependency group it is listed,
/// while the same key in another group is another requirement.
#[test]
fn an_importer_requirement_is_kept_per_group() -> eyre::Result<()> {
    let importers = |dev: &str| {
        formatdoc! {"
            .:
              dependencies:
                leaf:
                  specifier: ^1.0.0
                  version: 1.0.0
              devDependencies:
                leaf:
                  specifier: '*'
                  version: {dev}
        "}
    };
    let before = lock(&importers("2.0.0"), &["leaf@1.0.0", "leaf@2.0.0"], "");
    let after = lock(&importers("2.1.0"), &["leaf@1.0.0", "leaf@2.1.0"], "");

    assert_eq!(
        compare(&before, &after)?,
        LockComparison {
            moves: vec![moved(
                "leaf",
                "2.0.0",
                "2.1.0",
                UpdateKind::Minor,
                vec![importer(".", ".")],
            )],
            unpaired: false,
            locked: HashMap::new(),
        }
    );
    Ok(())
}

/// Direction and kind follow npm semver precedence, so a change of build metadata alone is no
/// move, and a release without a registry resolution moves nothing.
#[test]
fn direction_and_kind_follow_semver_precedence() -> eyre::Result<()> {
    let registry = "{integrity: sha512-x}";
    let compare_versions =
        |from: &str, to: &str| compare(&single(from, registry), &single(to, registry));
    let root_leaf = || vec![importer(".", ".")];

    // Upgrade, downgrade, and a prerelease reaching its release
    assert_eq!(
        compare_versions("2.0.0", "3.0.0")?.moves,
        [moved(
            "leaf",
            "2.0.0",
            "3.0.0",
            UpdateKind::Major,
            root_leaf()
        )]
    );
    assert_eq!(
        compare_versions("2.0.0", "1.9.0")?.moves,
        [LockMove {
            downgrade: true,
            ..moved("leaf", "2.0.0", "1.9.0", UpdateKind::Major, root_leaf())
        }]
    );
    assert_eq!(
        compare_versions("1.0.0-rc.1", "1.0.0")?.moves,
        [moved(
            "leaf",
            "1.0.0-rc.1",
            "1.0.0",
            UpdateKind::Patch,
            root_leaf()
        )]
    );

    // Equal precedence: one release left and another arrived with no move between them.
    assert_eq!(
        compare_versions("1.2.3+a", "1.2.3+b")?,
        LockComparison {
            moves: vec![],
            unpaired: true,
            locked: HashMap::new(),
        }
    );

    // A directory resolution is no registry release.
    let directory = single("2.0.0", "{directory: vendor/leaf, type: directory}");
    assert_eq!(
        compare(&single("1.0.0", registry), &directory)?,
        LockComparison::default()
    );
    Ok(())
}

/// A record's origin is part of its identity: a release that moved to another tarball host is no
/// version move, while the same registry's tarballs pair.
/// The configured registry on one side and an explicit one on the other may or may not be one
/// origin, so the comparison claims no move and is unpaired.
#[test]
fn a_change_of_origin_is_no_version_move() -> eyre::Result<()> {
    let tarball = |host: &str, version: &str| {
        format!("{{integrity: sha512-x, tarball: https://{host}/leaf/-/leaf-{version}.tgz}}")
    };
    let integrity = "{integrity: sha512-x}";
    let public = "registry.npmjs.org";
    let mirror = "mirror.example.com/npm";

    // Same registry tarball on both sides
    assert_eq!(
        compare(
            &single("1.0.0", &tarball(public, "1.0.0")),
            &single("1.1.0", &tarball(public, "1.1.0")),
        )?
        .moves,
        [moved(
            "leaf",
            "1.0.0",
            "1.1.0",
            UpdateKind::Minor,
            vec![importer(".", ".")],
        )]
    );

    // Another tarball host
    assert_eq!(
        compare(
            &single("1.0.0", &tarball(public, "1.0.0")),
            &single("1.1.0", &tarball(mirror, "1.1.0")),
        )?,
        LockComparison::default()
    );

    // The configured registry to an explicit one
    assert_eq!(
        compare(
            &single("1.0.0", integrity),
            &single("1.1.0", &tarball(public, "1.1.0")),
        )?,
        LockComparison {
            moves: vec![],
            unpaired: true,
            locked: HashMap::new(),
        }
    );
    Ok(())
}

/// A move of a package that another origin also serves in either lock shares its report label.
#[test]
fn a_package_from_two_origins_shares_its_label() -> eyre::Result<()> {
    let lock = |root_leaf: &str| {
        formatdoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  a:
                    specifier: '*'
                    version: 1.0.0
                  leaf:
                    specifier: '*'
                    version: {root_leaf}

            packages:

              a@1.0.0:
                resolution: {{integrity: sha512-a}}

              leaf@{root_leaf}:
                resolution: {{integrity: sha512-l}}

              leaf@2.0.0:
                resolution: {{integrity: sha512-m, tarball: https://mirror.example.com/leaf/-/leaf-2.0.0.tgz}}

            snapshots:

              a@1.0.0:
                dependencies:
                  leaf: 2.0.0

              leaf@{root_leaf}: {{}}

              leaf@2.0.0: {{}}
        "}
    };

    assert_eq!(
        compare(&lock("1.0.0"), &lock("1.1.0"))?.moves,
        [LockMove {
            label_shared: true,
            ..moved(
                "leaf",
                "1.0.0",
                "1.1.0",
                UpdateKind::Minor,
                vec![importer(".", ".")],
            )
        }]
    );
    Ok(())
}

/// A lock that lists a key twice is not compared, even when the second entry would bind nothing,
/// since no single entry says which record it is.
#[test]
fn a_lock_listing_a_key_twice_is_not_compared() {
    let importers = root(&[("leaf", "1.0.0")]);
    let valid = lock(&importers, &["leaf@1.0.0"], "");
    // The refusal is one fixed message that quotes nothing from the lock, whose keys may carry
    // credentials.
    let refused = |lock: &str| {
        matches!(
            compare_lock(lock, &valid, &FileImages::new()),
            Err(CoreError::LockUnreadable(message))
                if message == "pnpm-lock.yaml: a mapping lists one key twice"
        )
    };

    // A requirement listed again without a version
    assert!(refused(indoc! {"
        lockfileVersion: '9.0'

        importers:

          .:
            dependencies:
              leaf:
                specifier: '*'
                version: 1.0.0
              leaf:
                specifier: '*'

        packages:

          leaf@1.0.0:
            resolution: {integrity: sha512-x}
    "}));

    // A `packages:` record and a `snapshots:` record listed twice
    let twice = indoc! {"
        leaf@1.0.0: {}

        leaf@1.0.0: {}
    "};
    assert!(refused(&lock(
        &importers,
        &["leaf@1.0.0", "leaf@1.0.0"],
        "leaf@1.0.0: {}"
    )));
    assert!(refused(&lock(&importers, &["leaf@1.0.0"], twice)));
}

/// An importer listing a dependency group twice does not decode, so its requirements would go
/// unread: the lock is not compared rather than compared without them.
#[test]
fn a_lock_with_an_unreadable_importer_is_not_compared() {
    let importers = root(&[("leaf", "1.0.0")]);
    let valid = lock(&importers, &["leaf@1.0.0"], "");
    let twice = indoc! {"
        lockfileVersion: '9.0'

        importers:

          .:
            dependencies:
              leaf:
                specifier: '*'
                version: 1.0.0
            dependencies:
              other:
                specifier: '*'
                version: 1.0.0

        packages:

          leaf@1.0.0:
            resolution: {integrity: sha512-x}
    "};

    std::assert_matches!(
        compare_lock(twice, &valid, &FileImages::new()),
        Err(CoreError::LockUnreadable(message))
            if message == "pnpm-lock.yaml: an importer or snapshot cannot be read"
    );
}

/// A resolved package holds the same requirement in both locks only when its `resolution` is
/// equal in both: `p@1.0.0` served from another tarball host may require anything, so its new
/// `leaf` proves no move and leaves the comparison unpaired.
#[test]
fn a_holder_whose_resolution_changed_moves_nothing() -> eyre::Result<()> {
    // The root importer keeps `leaf@1.0.0`, and both locks record `leaf@2.0.0`, so no release of
    // `leaf` leaves or arrives and only the holder's change can leave the comparison unpaired.
    let lock = |host: &str, leaf: &str| {
        formatdoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  leaf:
                    specifier: '*'
                    version: 1.0.0
                  p:
                    specifier: '*'
                    version: 1.0.0

            packages:

              leaf@1.0.0:
                resolution: {{integrity: sha512-x}}

              leaf@2.0.0:
                resolution: {{integrity: sha512-y}}

              p@1.0.0:
                resolution: {{integrity: sha512-p, tarball: https://{host}/p/-/p-1.0.0.tgz}}

            snapshots:

              p@1.0.0:
                dependencies:
                  leaf: {leaf}
        "}
    };
    let (public, mirror) = ("registry.npmjs.org", "mirror.example.com");

    // The same `p` moves its `leaf`.
    assert_eq!(
        compare(&lock(public, "1.0.0"), &lock(public, "2.0.0"))?,
        LockComparison {
            moves: vec![moved("leaf", "1.0.0", "2.0.0", UpdateKind::Major, vec![])],
            unpaired: false,
            locked: HashMap::new(),
        }
    );

    // A `p` from another host proves nothing.
    assert_eq!(
        compare(&lock(public, "1.0.0"), &lock(mirror, "2.0.0"))?,
        LockComparison {
            moves: vec![],
            unpaired: true,
            locked: HashMap::new(),
        }
    );
    Ok(())
}

/// An importer's binding names its member by the `name` of the `package.json` the later image
/// captured for it, and by its path where none was captured.
#[test]
fn an_importer_binding_names_its_member_from_the_captured_manifest() -> eyre::Result<()> {
    let importers = |version: &str| {
        formatdoc! {"
            .:
              dependencies:
                leaf:
                  specifier: '*'
                  version: {version}

            apps/web:
              dependencies:
                leaf:
                  specifier: '*'
                  version: {version}
        "}
    };
    let before = lock(&importers("1.0.0"), &["leaf@1.0.0"], "");
    let after = lock(&importers("1.1.0"), &["leaf@1.1.0"], "");
    // The root manifest was captured absent, so only `apps/web` has a name to read.
    let manifests = FileImages::from([
        (Utf8PathBuf::from("package.json"), None),
        (
            Utf8PathBuf::from("apps/web/package.json"),
            Some(br#"{ "name": "@x/web" }"#.to_vec()),
        ),
    ]);

    assert_eq!(
        compare_lock(&before, &after, &manifests)?.moves,
        [moved(
            "leaf",
            "1.0.0",
            "1.1.0",
            UpdateKind::Minor,
            vec![importer(".", "."), importer("apps/web", "@x/web"),],
        )]
    );
    Ok(())
}
