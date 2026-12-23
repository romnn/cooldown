use super::{CopyLanding, CopyLedger, Holder, compare_lock};
use crate::lock::{NodeLock as _, Pnpm};
use camino::Utf8PathBuf;
use color_eyre::eyre;
use cooldown_core::{
    Change, CoreError, FileImages, LockComparison, LockMove, LockRelease, MemberRef, PackageId,
    UpdateKind, Version,
};
use indoc::{formatdoc, indoc};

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

/// Compares two locks with no manifest captured.
fn compare(before: &str, after: &str) -> eyre::Result<LockComparison> {
    Ok(compare_lock(before, after, &FileImages::new())?)
}

/// Each release one image holds alone, `-` where it departed and `+` where it arrived, with its
/// registry label, `-` for none, then the index of every move that ends at it.
fn inventory(compared: &LockComparison) -> Vec<String> {
    let listed = |sign: &'static str, releases: &[LockRelease]| -> Vec<String> {
        releases
            .iter()
            .map(|release| {
                let label = release.package.registry.as_deref().unwrap_or("-");
                let moves = release
                    .moves
                    .iter()
                    .map(|index| format!(" by #{index}"))
                    .collect::<Vec<_>>()
                    .concat();
                format!(
                    "{sign}{} {} {label}{moves}",
                    release.package.name, release.version
                )
            })
            .collect()
    };
    let mut lines = listed("-", &compared.departed);
    lines.extend(listed("+", &compared.arrived));
    lines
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
    // are each an end of one of the moves.
    let compared = compare(&before, &after)?;
    assert_eq!(
        compared.moves,
        [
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
        ]
    );
    assert_eq!(
        inventory(&compared),
        ["-leaf 1.0.0 npm by #0", "+leaf 3.0.0 npm by #1"]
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
    let compared = compare(&before, &after)?;
    assert_eq!(compared.moves, []);
    assert_eq!(
        inventory(&compared),
        [
            "-leaf 1.0.0 npm",
            "-old 1.0.0 npm",
            "+leaf 1.1.0 npm",
            "+new 1.0.0 npm"
        ]
    );
    Ok(())
}

/// A holder whose key changed, by its peer context or its version, keeps its requirements where the
/// importer's own requirement proves which record it became.
/// A peer context is no part of a release, so `p` moving to another context at one version
/// neither left nor entered the lock.
#[test]
fn a_holder_that_moved_keeps_its_requirements() -> eyre::Result<()> {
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
    let leaf = || moved("leaf", "1.0.0", "1.1.0", UpdateKind::Minor, vec![]);
    let compared = compare(&before, &after)?;
    assert_eq!(compared.moves, [leaf()]);
    assert_eq!(
        inventory(&compared),
        [
            "-leaf 1.0.0 npm by #0",
            "-peer 1.0.0 npm",
            "+leaf 1.1.0 npm by #0",
            "+peer 2.0.0 npm"
        ]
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
    // The importer's `p` moves, and `leaf`, held by `p@1.0.0` and then by `p@1.1.0`, with it.
    let compared = compare(&before, &after)?;
    assert_eq!(
        compared.moves,
        [
            leaf(),
            moved(
                "p",
                "1.0.0",
                "1.1.0",
                UpdateKind::Minor,
                vec![importer(".", ".")],
            )
        ]
    );
    assert_eq!(
        inventory(&compared),
        [
            "-leaf 1.0.0 npm by #0",
            "-p 1.0.0 npm by #1",
            "+leaf 1.1.0 npm by #0",
            "+p 1.1.0 npm by #1"
        ]
    );
    Ok(())
}

/// A lock whose importers and snapshots each list their `(key, value)` requirements under
/// `dependencies`, with a release for every snapshot and every version one binds.
/// A value that is no version, such as a link, a path, a URL or an alias, adds no release.
fn graph(importers_bind: &[Listing<'_>], snapshots: &[Listing<'_>]) -> String {
    let importers: String = importers_bind
        .iter()
        .map(|(path, requirements)| root(requirements).replacen('.', path, 1))
        .collect();
    let mut releases: std::collections::BTreeSet<String> =
        snapshots.iter().map(|(key, _)| (*key).to_owned()).collect();
    releases.extend(
        importers_bind
            .iter()
            .chain(snapshots)
            .flat_map(|(_, requirements)| *requirements)
            .filter(|(_, value)| value.starts_with(|first: char| first.is_ascii_digit()))
            .map(|(name, version)| format!("{name}@{version}")),
    );
    let snapshots: String = snapshots
        .iter()
        .map(|(key, requirements)| {
            let requirements = requirements
                .iter()
                .map(|(name, version)| format!("{name}: {version}"))
                .collect::<Vec<_>>()
                .join("\n");
            formatdoc! {"
                {key}:
                  dependencies:
                {requirements}", requirements = indented(&requirements, 4)}
        })
        .collect();
    let releases: Vec<&str> = releases.iter().map(String::as_str).collect();
    lock(&importers, &releases, &snapshots)
}

/// An importer or snapshot and the `(key, version)` requirements it lists.
type Listing<'a> = (&'a str, &'a [(&'a str, &'a str)]);

/// What a resolve from `before` to `after` did to the `x` 1.0.0 copy planned onto 2.0.0.
fn landing_of_x(before: &str, after: &str) -> eyre::Result<CopyLanding> {
    let planned = Change {
        package: PackageId::new(Pnpm::ID, "x", None),
        from: Version::new("1.0.0"),
        to: Version::new("2.0.0"),
        kind: UpdateKind::Major,
        downgrade: false,
        direct: false,
        members: Vec::new(),
    };
    Ok(CopyLedger::read(Some(before), after)?.landing(&planned))
}

/// Asserts whether the settlement credits `x` 1.0.0 → 2.0.0, and every move of `x` the comparison
/// behind the final report finds.
#[track_caller]
fn assert_judged(before: &str, after: &str, replaced: bool, moves: &[&str]) -> eyre::Result<()> {
    let landing = landing_of_x(before, after)?;
    assert_eq!(landing.replaced(), replaced, "{landing:?}");
    let reported: Vec<String> = compare(before, after)?
        .moves
        .iter()
        .filter(|moved| moved.package.name == "x")
        .map(|moved| format!("{} -> {}", moved.from, moved.to))
        .collect();
    assert_eq!(reported, moves);
    Ok(())
}

/// `lock` with the `packages:` entry `release` recording `resolution`.
fn resolved_as(lock: &str, release: &str, resolution: &str) -> String {
    let entry = |resolution: &str| format!("'{release}':\n    resolution: {{{resolution}}}");
    lock.replacen(&entry("integrity: sha512-x"), &entry(resolution), 1)
}

/// A holder that stays for one importer and moves for another takes its requirement along to both
/// records, and the copy landed only where both bind the target.
#[test]
fn a_split_holder_keeps_its_requirement_in_every_record() -> eyre::Result<()> {
    let before = graph(
        &[("app", &[("p", "1.0.0")]), ("web", &[("p", "1.0.0")])],
        &[("p@1.0.0", &[("x", "1.0.0")])],
    );
    let split = |moved: &str| {
        graph(
            &[("app", &[("p", "1.0.0")]), ("web", &[("p", "2.0.0")])],
            &[("p@1.0.0", &[("x", "2.0.0")]), ("p@2.0.0", &[("x", moved)])],
        )
    };
    let apart = &["1.0.0 -> 2.0.0", "1.0.0 -> 3.0.0"];
    assert_judged(&before, &split("3.0.0"), false, apart)?;
    assert_judged(&before, &split("2.0.0"), true, &["1.0.0 -> 2.0.0"])
}

/// A moved holder that dropped the requirement holds nothing back, whatever another copy of it
/// binds.
#[test]
fn a_moved_holder_can_drop_its_requirement() -> eyre::Result<()> {
    let before = graph(
        &[
            ("a", &[("p", "1.0.0")]),
            ("b", &[("p", "2.0.0")]),
            ("c", &[("q", "1.0.0")]),
        ],
        &[
            ("p@1.0.0", &[("x", "1.0.0")]),
            ("p@2.0.0", &[("x", "3.0.0")]),
            ("q@1.0.0", &[("x", "1.0.0")]),
        ],
    );
    let after = graph(
        &[
            ("a", &[("p", "1.1.0")]),
            ("b", &[("p", "2.1.0")]),
            ("c", &[("q", "1.0.0")]),
        ],
        &[
            ("p@1.1.0", &[("y", "1.0.0")]),
            ("p@2.1.0", &[("x", "3.0.0")]),
            ("q@1.0.0", &[("x", "2.0.0")]),
        ],
    );
    assert_judged(&before, &after, true, &["1.0.0 -> 2.0.0"])
}

#[test]
fn two_holders_that_became_one_both_go_on_in_it() -> eyre::Result<()> {
    let before = graph(
        &[("app", &[("p", "1.0.0")]), ("web", &[("p", "2.0.0")])],
        &[
            ("p@1.0.0", &[("x", "1.0.0")]),
            ("p@2.0.0", &[("x", "1.0.0")]),
        ],
    );
    let after = graph(
        &[("app", &[("p", "3.0.0")]), ("web", &[("p", "3.0.0")])],
        &[("p@3.0.0", &[("x", "2.0.0")])],
    );
    assert_judged(&before, &after, true, &["1.0.0 -> 2.0.0"])
}

#[test]
fn holders_that_require_each_other_are_followed_once() -> eyre::Result<()> {
    let cycle = |version: &str| {
        graph(
            &[("app", &[("p", version)])],
            &[
                (&format!("p@{version}"), &[("q", version)]),
                (&format!("q@{version}"), &[("p", version), ("x", version)]),
            ],
        )
    };
    let moved = &["1.0.0 -> 2.0.0"];
    assert_judged(&cycle("1.0.0"), &cycle("2.0.0"), true, moved)
}

/// An artifact replaced under the same key may require anything, so no requirement of it, and none
/// below it, provably goes on.
#[test]
fn a_republished_holder_takes_no_requirement_along() -> eyre::Result<()> {
    let chain = |version: &str| {
        graph(
            &[("app", &[("h", "1.0.0")])],
            &[
                ("h@1.0.0", &[("p", version)]),
                (&format!("p@{version}"), &[("x", version)]),
            ],
        )
    };
    let after = resolved_as(&chain("2.0.0"), "h@1.0.0", "integrity: sha512-y");
    assert_judged(&chain("1.0.0"), &after, false, &[])
}

/// The resolution of an `h` 2.0.0 that names its registry. `h` 1.0.0 names none, so nothing follows
/// a path through `h`.
const H_FROM_A_NAMED_REGISTRY: &str =
    "integrity: sha512-x, tarball: https://registry.example.com/h/-/h-2.0.0.tgz";

/// `app` proves that `p` 1.0.0 became `p` 2.0.0, but `web` reached the same `p` through `h`, and
/// may have gone on to `p` 3.0.0.
#[test]
fn a_shared_holder_is_not_settled_by_one_of_its_paths() -> eyre::Result<()> {
    let before = graph(
        &[("app", &[("p", "1.0.0")]), ("web", &[("h", "1.0.0")])],
        &[
            ("h@1.0.0", &[("p", "1.0.0")]),
            ("p@1.0.0", &[("x", "1.0.0")]),
        ],
    );
    let after = graph(
        &[("app", &[("p", "2.0.0")]), ("web", &[("h", "2.0.0")])],
        &[
            ("h@2.0.0", &[("p", "3.0.0")]),
            ("p@2.0.0", &[("x", "2.0.0")]),
            ("p@3.0.0", &[("x", "3.0.0")]),
        ],
    );
    let after = resolved_as(&after, "h@2.0.0", H_FROM_A_NAMED_REGISTRY);
    assert_judged(&before, &after, false, &["1.0.0 -> 2.0.0"])
}

/// `web` reached `p` 4.0.0 through `h`, and may have gone on to `p` 3.0.0 although `api` proves
/// that another `p` became that record.
#[test]
fn a_record_another_holder_became_can_still_continue_an_unfollowed_one() -> eyre::Result<()> {
    let before = graph(
        &[
            ("api", &[("p", "5.0.0")]),
            ("app", &[("p", "1.0.0")]),
            ("web", &[("h", "1.0.0")]),
        ],
        &[
            ("h@1.0.0", &[("p", "4.0.0")]),
            ("p@1.0.0", &[("x", "1.0.0")]),
            ("p@4.0.0", &[("x", "1.0.0")]),
            ("p@5.0.0", &[("x", "3.0.0")]),
        ],
    );
    let after = graph(
        &[
            ("api", &[("p", "3.0.0")]),
            ("app", &[("p", "2.0.0")]),
            ("web", &[("h", "2.0.0")]),
        ],
        &[
            ("h@2.0.0", &[("p", "3.0.0")]),
            ("p@2.0.0", &[("x", "2.0.0")]),
            ("p@3.0.0", &[("x", "3.0.0")]),
        ],
    );
    let after = resolved_as(&after, "h@2.0.0", H_FROM_A_NAMED_REGISTRY);
    assert_judged(&before, &after, false, &["1.0.0 -> 2.0.0"])
}

/// `p` 1.0.0 stays for `app`, but `web` reached it through `h` too, and may have gone on to `p`
/// 3.0.0.
#[test]
fn a_surviving_holder_is_not_settled_by_one_of_its_paths() -> eyre::Result<()> {
    let before = graph(
        &[("app", &[("p", "1.0.0")]), ("web", &[("h", "1.0.0")])],
        &[
            ("h@1.0.0", &[("p", "1.0.0")]),
            ("p@1.0.0", &[("x", "1.0.0")]),
        ],
    );
    let after = graph(
        &[("app", &[("p", "1.0.0")]), ("web", &[("h", "2.0.0")])],
        &[
            ("h@2.0.0", &[("p", "3.0.0")]),
            ("p@1.0.0", &[("x", "2.0.0")]),
            ("p@3.0.0", &[("x", "3.0.0")]),
        ],
    );
    let after = resolved_as(&after, "h@2.0.0", H_FROM_A_NAMED_REGISTRY);
    assert_judged(&before, &after, false, &["1.0.0 -> 2.0.0"])
}

const HELPER_A: &str = "helper@https://codeload.github.com/org/helper/tar.gz/a";
const HELPER_B: &str = "helper@https://codeload.github.com/org/helper/tar.gz/b";

/// A lock like [`graph`]'s, whose importers list `helper` at the commits [`HELPER_A`] and
/// [`HELPER_B`] key.
fn graph_with_helper(importers: &[Listing<'_>], snapshots: &[Listing<'_>]) -> String {
    let mut lock = graph(importers, snapshots);
    for key in [HELPER_A, HELPER_B] {
        let entry = |resolution: &str| format!("'{key}':\n    resolution: {{{resolution}}}\n");
        let tarball = key.replacen("helper@", "tarball: ", 1);
        let recorded = format!("{}    version: 1.0.0\n", entry(&tarball));
        lock = lock.replacen(&entry("integrity: sha512-x"), &recorded, 1);
    }
    lock
}

/// The version part of a `helper` key, as an importer's value spells it.
fn commit(key: &str) -> &str {
    key.trim_start_matches("helper@")
}

/// `web` reaches `p` through a git dependency, and `api` has a line of `p` of its own, which binds
/// another `x`.
/// The git dependency may have gone on to that line only where the lock shows it.
#[test]
fn a_git_dependency_is_followed_by_what_it_binds() -> eyre::Result<()> {
    let judge = |web: &[(&str, &str)], helper: &[Listing<'_>], replaced: bool| {
        let before = graph_with_helper(
            &[
                ("api", &[("p", "9.0.0")]),
                ("app", &[("p", "1.0.0")]),
                ("web", &[("helper", commit(HELPER_A))]),
            ],
            &[
                (HELPER_A, &[("p", "1.0.0")]),
                ("p@1.0.0", &[("x", "1.0.0")]),
                ("p@9.0.0", &[("x", "9.0.0")]),
            ],
        );
        let mut snapshots: Vec<Listing<'_>> = vec![
            ("p@2.0.0", &[("x", "2.0.0")]),
            ("p@9.0.0", &[("x", "9.0.0")]),
        ];
        snapshots.extend_from_slice(helper);
        let after = graph_with_helper(
            &[
                ("api", &[("p", "9.0.0")]),
                ("app", &[("p", "2.0.0")]),
                ("web", web),
            ],
            &snapshots,
        );
        assert_judged(&before, &after, replaced, &["1.0.0 -> 2.0.0"])
    };
    let on_b = [("helper", commit(HELPER_B))];
    // Gone
    judge(&[("y", "1.0.0")], &[], true)?;
    // Another commit, on the record `p` provably became, and on the other line
    judge(&on_b, &[(HELPER_B, &[("p", "2.0.0")])], true)?;
    judge(&on_b, &[(HELPER_B, &[("p", "9.0.0")])], false)
}

/// `docs` keeps the commit that `web` leaves, so the record survives although one path through it
/// went on to another.
#[test]
fn a_git_dependency_can_split() -> eyre::Result<()> {
    let before = graph_with_helper(
        &[
            ("docs", &[("helper", commit(HELPER_A))]),
            ("web", &[("helper", commit(HELPER_A))]),
        ],
        &[(HELPER_A, &[("x", "1.0.0")])],
    );
    let after = graph_with_helper(
        &[
            ("docs", &[("helper", commit(HELPER_A))]),
            ("web", &[("helper", commit(HELPER_B))]),
        ],
        &[(HELPER_A, &[("x", "2.0.0")]), (HELPER_B, &[("x", "3.0.0")])],
    );
    assert_judged(&before, &after, false, &["1.0.0 -> 2.0.0"])
}

/// `web` proves that `x` 1.0.0 became 2.0.0, but `app` reached that copy through `adapter`, which
/// `driver` now links from the workspace, and the `parser` of that workspace package binds `x`
/// 3.0.0.
#[test]
fn a_release_a_workspace_package_replaced_is_followed_into_its_importer() -> eyre::Result<()> {
    let of_the_workspace: Listing<'_> = ("parser@3.0.0", &[("x", "3.0.0")]);
    let before = graph(
        &[
            ("app", &[("driver", "1.0.0")]),
            ("packages/adapter", &[("parser", "3.0.0")]),
            ("web", &[("parser", "1.0.0")]),
        ],
        &[
            ("adapter@1.0.0", &[("parser", "1.0.0")]),
            ("driver@1.0.0", &[("adapter", "1.0.0")]),
            ("parser@1.0.0", &[("x", "1.0.0")]),
            of_the_workspace,
        ],
    );
    let after = graph(
        &[
            ("app", &[("driver", "1.1.0")]),
            ("packages/adapter", &[("parser", "3.0.0")]),
            ("web", &[("parser", "1.1.0")]),
        ],
        &[
            ("driver@1.1.0", &[("adapter", "link:packages/adapter")]),
            ("parser@1.1.0", &[("x", "2.0.0")]),
            of_the_workspace,
        ],
    );
    assert_judged(&before, &after, false, &["1.0.0 -> 2.0.0"])
}

/// Every form of value pnpm writes names one record: a link the importer at its path, which is
/// relative to the importer that lists it and to the lock where a snapshot does, and any other
/// value a snapshot, by its own key under an alias and by the key of the requirement otherwise.
#[test]
fn every_value_names_one_record() {
    let importer = Holder::Importer("apps/web".to_owned());
    let snapshot = Holder::Snapshot("p@1.0.0".to_owned());

    let of_the_key = [
        "1.0.0",
        "1.0.0(peer@2.0.0)",
        "1.0.0(@scope/peer@2.0.0)",
        "1.0.0(4yqcytc6x3u4ky4rfqutcbsqty)",
        "1.0.0(patch_hash=abc)(peer@2.0.0)",
        "file:packages/x",
        "file:packages/@scope/x(peer@2.0.0)",
        "file:vendor/x-1.0.0.tgz",
        "https://codeload.github.com/org/x/tar.gz/abc",
        "git+https://git@example.com/org/x.git#abc",
        "runtime:22.0.0",
    ];
    let aliased = [
        "real@1.0.0",
        "real@1.0.0(peer@2.0.0)",
        "@scope/real@1.0.0",
        "@jsr/scope__real@1.0.0",
        "real@https://codeload.github.com/org/real/tar.gz/abc",
    ];
    for lists in [&importer, &snapshot] {
        for value in of_the_key {
            let named = Holder::Snapshot(format!("x@{value}"));
            assert_eq!(lists.named("x", value), named);
        }
        for value in aliased {
            let named = Holder::Snapshot(value.to_owned());
            assert_eq!(lists.named("x", value), named);
        }
    }

    let links = [
        (&importer, "link:../../packages/x", "packages/x"),
        (&importer, "link:tools/x", "apps/web/tools/x"),
        (&importer, "link:../..", "."),
        (&importer, "link:../../../shared", "../shared"),
        (&snapshot, "link:packages/x", "packages/x"),
        (&snapshot, "link:", "."),
        (&snapshot, "link:../shared", "../shared"),
    ];
    for (lists, value, path) in links {
        let named = Holder::Importer(path.to_owned());
        assert_eq!(lists.named("x", value), named, "{value}");
    }
}

/// How `app` binds `h`: the value it lists, and the key of the importer or snapshot that value
/// names, empty where the lock holds none.
#[derive(Clone, Copy)]
struct Through {
    value: &'static str,
    record: &'static str,
}

const fn through(value: &'static str, record: &'static str) -> Through {
    Through { value, record }
}

/// `web` proves that `x` 1.0.0 became 2.0.0 through `q`, while `app` reached the same copy
/// through `h` and the `c` it requires, with `h` bound by each kind of value pnpm writes.
/// That path holds the move back wherever it may lead to another version, and agrees with it
/// only where the lock shows what `h` requires afterwards.
#[test]
fn a_path_through_any_kind_of_value_is_accounted_for() -> eyre::Result<()> {
    let release = through("1.0.0", "h@1.0.0");
    let directory = through("file:packages/h", "h@file:packages/h");
    let workspace = through("link:../packages/h", "packages/h");
    let cases = [
        (
            "alias",
            through("g@1.0.0", "g@1.0.0"),
            through("g@1.1.0", "g@1.1.0"),
            true,
        ),
        ("injected directory", directory, directory, true),
        (
            "local tarball",
            through("file:vendor/h-1.0.0.tgz", "h@file:vendor/h-1.0.0.tgz"),
            through("file:vendor/h-1.1.0.tgz", "h@file:vendor/h-1.1.0.tgz"),
            true,
        ),
        (
            "tarball URL",
            through(
                "https://example.com/h-1.0.0.tgz",
                "h@https://example.com/h-1.0.0.tgz",
            ),
            through(
                "https://example.com/h-1.1.0.tgz",
                "h@https://example.com/h-1.1.0.tgz",
            ),
            true,
        ),
        (
            "git repository",
            through(
                "git+https://git@example.com/org/h.git#a",
                "h@git+https://git@example.com/org/h.git#a",
            ),
            through(
                "git+https://git@example.com/org/h.git#b",
                "h@git+https://git@example.com/org/h.git#b",
            ),
            true,
        ),
        (
            "workspace link in place of a release",
            release,
            workspace,
            true,
        ),
        (
            "release in place of a workspace link",
            workspace,
            release,
            true,
        ),
        (
            "link out of the lock",
            release,
            through("link:../../outside", ""),
            false,
        ),
        (
            "record the lock does not hold",
            release,
            through("https://example.com/h-1.1.0.tgz", ""),
            false,
        ),
        ("unreadable value", release, through("[1.1.0]", ""), false),
    ];
    // The lock holds `c` only where it holds the record that requires it.
    let lock = |h: Through, c: &str, c_binds: &str, q_binds: &str| {
        let c_key = format!("c@{c}");
        let (h_bound, of_h) = ([("h", h.value)], [("c", c)]);
        let (of_c, of_q) = ([("x", c_binds)], [("x", q_binds)]);
        let mut importers: Vec<Listing<'_>> = vec![("app", &h_bound), ("web", &[("q", "1.0.0")])];
        let mut snapshots: Vec<Listing<'_>> = vec![("q@1.0.0", &of_q)];
        if !h.record.is_empty() {
            snapshots.push((&c_key, &of_c));
        }
        if h.record.contains('@') {
            snapshots.push((h.record, &of_h));
        } else if !h.record.is_empty() {
            importers.push((h.record, &of_h));
        }
        graph(&importers, &snapshots)
    };
    let mut misjudged = Vec::new();
    for (kind, before, after, shown) in cases {
        let landed = |c_binds: &str| -> eyre::Result<bool> {
            let before = lock(before, "1.0.0", "1.0.0", "1.0.0");
            let after = lock(after, "1.1.0", c_binds, "2.0.0");
            Ok(landing_of_x(&before, &after)?.replaced())
        };
        if landed("3.0.0")? || landed("2.0.0")? != shown {
            misjudged.push(kind);
        }
    }
    assert_eq!(misjudged, Vec::<&str>::new());
    Ok(())
}

/// The requirements of an importer outside the workspace count like any other's, and no member
/// declares them.
#[test]
fn an_importer_outside_the_workspace_binds_its_copies() -> eyre::Result<()> {
    let workspace = |inside: &str, outside: &str| {
        graph(
            &[("app", &[("x", inside)]), ("../shared", &[("x", outside)])],
            &[],
        )
    };
    let before = workspace("1.0.0", "1.0.0");
    let left_behind = workspace("2.0.0", "1.0.0");
    assert_judged(&before, &left_behind, false, &["1.0.0 -> 2.0.0"])?;

    let compared = compare(&before, &workspace("2.0.0", "2.0.0"))?;
    let members: Vec<&str> = compared
        .moves
        .iter()
        .flat_map(|moved| &moved.members)
        .map(|member| member.path.as_str())
        .collect();
    assert_eq!(members, ["app"]);
    Ok(())
}

/// pnpm hashes a long peer context, which is no part of the version its value binds: such a holder
/// is followed, and such a binding still binds the release.
#[test]
fn a_hashed_peer_context_is_followed_as_its_release() -> eyre::Result<()> {
    let lock = |context: &str, p_lists: &str, q_binds: &str| {
        let releases = ["p@1.0.0", "q@1.0.0", "x@1.0.0", "x@2.0.0", "y@1.0.0"];
        lock(
            &root(&[("p", &format!("1.0.0({context})")), ("q", "1.0.0")]),
            &releases,
            &formatdoc! {"
                p@1.0.0({context}):
                  dependencies:
                    {p_lists}

                q@1.0.0:
                  dependencies:
                    x: {q_binds}

                x@{q_binds}: {{}}
            "},
        )
    };
    let before = lock("4yqcytc6x3u4ky4rfqutcbsqty", "x: 1.0.0", "2.0.0");
    let after = lock("7mzvmtcjlkd5qyl3kzgxgxz6ca", "x: 2.0.0", "2.0.0");
    assert_judged(&before, &after, true, &["1.0.0 -> 2.0.0"])?;

    // `p` no longer requires `x`, and `q` binds 1.0.0 under a hashed context of its own.
    let hashed = "1.0.0(9mzvmtcjlkd5qyl3kzgxgxz6cb)";
    let rebound = lock("7mzvmtcjlkd5qyl3kzgxgxz6ca", "y: 1.0.0", hashed);
    assert!(!landing_of_x(&before, &rebound)?.left_the_lock());
    Ok(())
}

/// A copy whose every requirement went away left the lock, unless another record binds its
/// version now or a requirement of it may have gone on.
#[test]
fn a_copy_left_the_lock_with_its_requirements() -> eyre::Result<()> {
    let before = graph(
        &[("app", &[("p", "1.0.0"), ("q", "1.0.0")])],
        &[("p@1.0.0", &[("x", "1.0.0")])],
    );
    let after =
        |snapshots: &[Listing<'_>]| graph(&[("app", &[("p", "2.0.0"), ("q", "2.0.0")])], snapshots);
    let dropped = after(&[]);
    assert!(landing_of_x(&before, &dropped)?.left_the_lock());

    let required_anew = after(&[("q@2.0.0", &[("x", "1.0.0")])]);
    assert!(!landing_of_x(&before, &required_anew)?.left_the_lock());

    let unfollowed = resolved_as(
        &after(&[("p@2.0.0", &[("x", "2.0.0")])]),
        "p@2.0.0",
        "integrity: sha512-x, tarball: https://registry.example.com/p/-/p-2.0.0.tgz",
    );
    assert!(!landing_of_x(&before, &unfollowed)?.left_the_lock());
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

    let compared = compare(&before, &after)?;
    assert_eq!(
        compared.moves,
        [
            moved("leaf", "1.0.0", "1.1.0", UpdateKind::Minor, vec![]),
            moved("leaf", "2.0.0", "2.1.0", UpdateKind::Minor, vec![]),
        ]
    );
    assert_eq!(
        inventory(&compared),
        [
            "-leaf 1.0.0 npm by #0",
            "-leaf 2.0.0 npm by #1",
            "+leaf 1.1.0 npm by #0",
            "+leaf 2.1.0 npm by #1"
        ]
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

    let compared = compare(&before, &after)?;
    assert_eq!(
        compared.moves,
        [
            moved("leaf", "1.0.0", "1.1.0", UpdateKind::Minor, vec![]),
            moved("leaf", "1.0.0", "1.1.0", UpdateKind::Minor, vec![]),
        ]
    );
    // The contexts, and the context-free snapshot the fixture also records, fold into one
    // release per version, which both moves end at.
    assert_eq!(
        inventory(&compared),
        ["-leaf 1.0.0 npm by #0 by #1", "+leaf 1.1.0 npm by #0 by #1"]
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
    let compared = compare(&before, &after)?;
    assert_eq!(
        compared.moves,
        [moved("leaf", "1.0.0", "1.1.0", UpdateKind::Minor, vec![])]
    );
    assert_eq!(
        inventory(&compared),
        ["-leaf 1.0.0 npm by #0", "+leaf 1.1.0 npm by #0"]
    );

    // Retargeted onto `other`, the alias ends on another package, and `leaf@1.0.0` merely left.
    let retargeted = lock(
        &importers,
        &["p@1.0.0", "other@1.1.0", "leaf@2.0.0"],
        &snapshots("2.0.0", "other@1.1.0"),
    );
    let compared = compare(&before, &retargeted)?;
    assert_eq!(compared.moves, []);
    assert_eq!(
        inventory(&compared),
        ["-leaf 1.0.0 npm", "+other 1.1.0 npm"]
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

    let compared = compare(&before, &after)?;
    assert_eq!(
        compared.moves,
        [moved(
            "leaf",
            "2.0.0",
            "2.1.0",
            UpdateKind::Minor,
            vec![importer(".", ".")],
        )]
    );
    assert_eq!(
        inventory(&compared),
        ["-leaf 2.0.0 npm by #0", "+leaf 2.1.0 npm by #0"]
    );
    Ok(())
}

/// Direction and kind follow npm semver precedence, so a change of build metadata alone is no
/// move, and a release without a registry resolution moves nothing and carries no label.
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
    let compared = compare_versions("1.2.3+a", "1.2.3+b")?;
    assert_eq!(compared.moves, []);
    assert_eq!(
        inventory(&compared),
        ["-leaf 1.2.3+a npm", "+leaf 1.2.3+b npm"]
    );

    // A directory resolution is no registry release.
    let directory = single("2.0.0", "{directory: vendor/leaf, type: directory}");
    let compared = compare(&single("1.0.0", registry), &directory)?;
    assert_eq!(compared.moves, []);
    assert_eq!(inventory(&compared), ["-leaf 1.0.0 npm", "+leaf 2.0.0 -"]);
    Ok(())
}

/// A record's origin is part of its identity: a release that moved to another tarball host is no
/// version move, while the same registry's tarballs pair.
/// The configured registry on one side and an explicit one on the other may or may not be one
/// origin, so the comparison claims no move.
/// Either way the record that left and the one that arrived are releases of their own, which
/// share the `npm` label even at one version.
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
    let compared = compare(
        &single("1.0.0", &tarball(public, "1.0.0")),
        &single("1.1.0", &tarball(mirror, "1.1.0")),
    )?;
    assert_eq!(compared.moves, []);
    assert_eq!(inventory(&compared), ["-leaf 1.0.0 npm", "+leaf 1.1.0 npm"]);

    // The configured registry to an explicit one
    let compared = compare(
        &single("1.0.0", integrity),
        &single("1.1.0", &tarball(public, "1.1.0")),
    )?;
    assert_eq!(compared.moves, []);
    assert_eq!(inventory(&compared), ["-leaf 1.0.0 npm", "+leaf 1.1.0 npm"]);

    // One version served from another origin
    let compared = compare(
        &single("1.0.0", integrity),
        &single("1.0.0", &tarball(mirror, "1.0.0")),
    )?;
    assert_eq!(compared.moves, []);
    assert_eq!(inventory(&compared), ["-leaf 1.0.0 npm", "+leaf 1.0.0 npm"]);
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

/// A resolved package keeps its requirements under one key only when its `resolution` is equal in
/// both locks: `p@1.0.0` served from another tarball host may require anything, so its new
/// `leaf` proves no move, and the two `p@1.0.0` records are a release that left and one that
/// arrived.
#[test]
fn a_holder_whose_resolution_changed_moves_nothing() -> eyre::Result<()> {
    // The root importer keeps `leaf@1.0.0`, and both locks record `leaf@2.0.0`, so no release of
    // `leaf` leaves or arrives and only the holder's record can change.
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
    let compared = compare(&lock(public, "1.0.0"), &lock(public, "2.0.0"))?;
    assert_eq!(
        compared.moves,
        [moved("leaf", "1.0.0", "2.0.0", UpdateKind::Major, vec![])]
    );
    assert_eq!(inventory(&compared), Vec::<String>::new());

    // A `p` from another host proves nothing.
    let compared = compare(&lock(public, "1.0.0"), &lock(mirror, "2.0.0"))?;
    assert_eq!(compared.moves, []);
    assert_eq!(inventory(&compared), ["-p 1.0.0 npm", "+p 1.0.0 npm"]);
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

/// A lock captured absent is read as an empty one, so every record of the other image is a
/// release that arrived or left, and nothing moves.
#[test]
fn an_empty_lock_holds_no_release() -> eyre::Result<()> {
    let created = single("1.0.0", "{integrity: sha512-x}");

    let compared = compare("", &created)?;
    assert_eq!(compared.moves, []);
    assert_eq!(inventory(&compared), ["+leaf 1.0.0 npm"]);

    let compared = compare(&created, "")?;
    assert_eq!(inventory(&compared), ["-leaf 1.0.0 npm"]);
    Ok(())
}

/// A record keyed by a URL names no version a row could show, so a lock where one left or
/// arrived is not compared, in a fixed message that quotes nothing from the lock.
#[test]
fn a_record_without_a_version_that_changed_fails_the_comparison() {
    let tarball = |commit: &str| {
        formatdoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  leaf:
                    specifier: github:org/leaf
                    version: https://codeload.github.com/org/leaf/tar.gz/{commit}

            packages:

              leaf@https://codeload.github.com/org/leaf/tar.gz/{commit}:
                resolution: {{tarball: https://codeload.github.com/org/leaf/tar.gz/{commit}}}

            snapshots:

              leaf@https://codeload.github.com/org/leaf/tar.gz/{commit}: {{}}
        "}
    };

    std::assert_matches!(
        compare(&tarball("aaaa"), &tarball("bbbb")),
        Err(error) if matches!(
            error.downcast_ref::<CoreError>(),
            Some(CoreError::LockUnreadable(message))
                if message == "pnpm-lock.yaml: a package that left or entered the lock has no version"
        )
    );
    // Unchanged, the same record needs no version.
    assert!(compare(&tarball("aaaa"), &tarball("aaaa")).is_ok());
}

/// pnpm hashes a long peer context into a group with neither `@` nor `=`, which is no part of the
/// version: a hashed context that changed is no release, one that left names its version, and a
/// patch at one version is a release of its own.
#[test]
fn a_hashed_peer_context_folds_into_its_release() -> eyre::Result<()> {
    let hashed = |context: &str| {
        formatdoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  leaf:
                    specifier: '*'
                    version: 1.0.0{context}

            packages:

              leaf@1.0.0:
                resolution: {{integrity: sha512-x}}

            snapshots:

              leaf@1.0.0{context}: {{}}
        "}
    };
    let before = hashed("(4yqcytc6x3u4ky4rfqutcbsqty)");

    // Peer context alone
    let compared = compare(&before, &hashed("(7mzvmtcjlkd5qyl3kzgxgxz6ca)"))?;
    assert_eq!(inventory(&compared), Vec::<String>::new());

    // The release left the lock
    let compared = compare(&before, "")?;
    assert_eq!(inventory(&compared), ["-leaf 1.0.0 npm"]);

    // A patch applied at the same version
    let patched = hashed("(patch_hash=abc)(7mzvmtcjlkd5qyl3kzgxgxz6ca)");
    let compared = compare(&before, &patched)?;
    assert_eq!(inventory(&compared), ["-leaf 1.0.0 npm", "+leaf 1.0.0 npm"]);
    Ok(())
}

/// A record keyed by a URL is named by the version its `packages:` entry records, so it left or
/// entered the lock like any other release.
#[test]
fn a_url_keyed_release_is_named_by_its_recorded_version() -> eyre::Result<()> {
    let tarball = |commit: &str, version: &str| {
        formatdoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  leaf:
                    specifier: github:org/leaf
                    version: https://codeload.github.com/org/leaf/tar.gz/{commit}

            packages:

              leaf@https://codeload.github.com/org/leaf/tar.gz/{commit}:
                resolution: {{tarball: https://codeload.github.com/org/leaf/tar.gz/{commit}}}
                version: {version}

            snapshots:

              leaf@https://codeload.github.com/org/leaf/tar.gz/{commit}: {{}}
        "}
    };

    let compared = compare(&tarball("aaaa", "1.2.0"), &tarball("bbbb", "1.3.0"))?;

    assert_eq!(compared.moves, []);
    assert_eq!(inventory(&compared), ["-leaf 1.2.0 -", "+leaf 1.3.0 -"]);
    Ok(())
}
