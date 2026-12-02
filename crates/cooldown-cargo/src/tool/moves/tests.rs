use super::{LockState, compare};
use crate::lockfile::{CRATES_IO_SOURCE, CargoLock};
use camino::Utf8PathBuf;
use color_eyre::eyre;
use cooldown_core::{
    GeneratedMembers, LockComparison, LockMove, LockRelease, MemberRef, UpdateKind,
};
use indoc::{formatdoc, indoc};
use std::collections::BTreeMap;
use toml_edit::DocumentMut;

/// An alternate registry index, for moves that change source.
const ALT_SOURCE: &str = "registry+https://registry.example.com/index";

/// One `[[package]]` block: a registry crate from `source`, or a workspace member without one.
fn block(name: &str, version: &str, source: Option<&str>, dependencies: &[&str]) -> String {
    let source = source.map_or(String::new(), |source| format!("source = \"{source}\"\n"));
    let dependencies: Vec<String> = dependencies
        .iter()
        .map(|entry| format!("\"{entry}\""))
        .collect();
    formatdoc! {r#"

        [[package]]
        name = "{name}"
        version = "{version}"
        {source}dependencies = [{dependencies}]
    "#, dependencies = dependencies.join(", ")}
}

/// A crates.io crate without dependencies.
fn leaf(name: &str, version: &str) -> String {
    block(name, version, Some(CRATES_IO_SOURCE), &[])
}

/// A crates.io crate `1.0.0` requiring `dependencies`.
fn dependent(name: &str, dependencies: &[&str]) -> String {
    block(name, "1.0.0", Some(CRATES_IO_SOURCE), dependencies)
}

/// A workspace member requiring `dependencies`.
fn member(name: &str, dependencies: &[&str]) -> String {
    block(name, "0.1.0", None, dependencies)
}

fn lock(blocks: &[String]) -> eyre::Result<CargoLock> {
    Ok(CargoLock::parse(&format!(
        "version = 4\n{}",
        blocks.concat()
    ))?)
}

/// The root manifest `text`, as the only manifest an image captured.
fn root_manifest(text: &str) -> eyre::Result<BTreeMap<Utf8PathBuf, DocumentMut>> {
    Ok(BTreeMap::from([(
        Utf8PathBuf::from("Cargo.toml"),
        text.parse()?,
    )]))
}

/// The comparison of two locks with the manifests each image captured.
fn compare_with(
    (before, before_manifests): (&[String], &BTreeMap<Utf8PathBuf, DocumentMut>),
    (after, after_manifests): (&[String], &BTreeMap<Utf8PathBuf, DocumentMut>),
    generated: &GeneratedMembers,
) -> eyre::Result<LockComparison> {
    Ok(compare(
        &LockState {
            lock: &lock(before)?,
            manifests: before_manifests,
        },
        &LockState {
            lock: &lock(after)?,
            manifests: after_manifests,
        },
        generated,
    ))
}

/// The comparison of two locks whose images captured no manifest.
fn compare_locks(before: &[String], after: &[String]) -> eyre::Result<LockComparison> {
    let none = BTreeMap::new();
    compare_with(
        (before, &none),
        (after, &none),
        &GeneratedMembers::undeclared(),
    )
}

/// Each move's crate and ends.
fn ends(moves: &[LockMove]) -> Vec<(&str, &str, &str)> {
    moves
        .iter()
        .map(|moved| {
            (
                moved.package.name.as_str(),
                moved.from.as_str(),
                moved.to.as_str(),
            )
        })
        .collect()
}

/// Each release one image holds alone, `-` where it departed and `+` where it arrived, then the
/// index of every move that ends at it.
fn releases(compared: &LockComparison) -> Vec<String> {
    let listed = |sign: &'static str, releases: &[LockRelease]| -> Vec<String> {
        releases
            .iter()
            .map(|release| {
                let moves = release
                    .moves
                    .iter()
                    .map(|index| format!(" by #{index}"))
                    .collect::<Vec<_>>()
                    .concat();
                format!("{sign}{} {}{moves}", release.package.name, release.version)
            })
            .collect()
    };
    let mut lines = listed("-", &compared.departed);
    lines.extend(listed("+", &compared.arrived));
    lines
}

/// `web` moving `1.0.0 → 2.0.0` while `api` moves `2.0.0 → 3.0.0` are two moves, each through
/// its own requirement, never one chained `1.0.0 → 3.0.0`; a binding that went through `2.0.0`
/// on its way to `3.0.0` is the one move between its ends.
#[test]
fn touching_moves_of_two_dependents_stay_two_moves() -> eyre::Result<()> {
    let before = [
        dependent("web", &["foo 1.0.0"]),
        dependent("api", &["foo 2.0.0"]),
        leaf("foo", "1.0.0"),
        leaf("foo", "2.0.0"),
    ];
    let after = [
        dependent("web", &["foo 2.0.0"]),
        dependent("api", &["foo 3.0.0"]),
        leaf("foo", "2.0.0"),
        leaf("foo", "3.0.0"),
    ];

    let touching = compare_locks(&before, &after)?;

    assert_eq!(
        ends(&touching.moves),
        [("foo", "1.0.0", "2.0.0"), ("foo", "2.0.0", "3.0.0")]
    );
    // The releases that left and arrived are each an end of one of the moves.
    assert_eq!(
        releases(&touching),
        ["-foo 1.0.0 by #0", "+foo 3.0.0 by #1"]
    );

    // One continuing binding
    let continuing = compare_locks(
        &[dependent("web", &["foo"]), leaf("foo", "1.0.0")],
        &[dependent("web", &["foo"]), leaf("foo", "3.0.0")],
    )?;
    assert_eq!(ends(&continuing.moves), [("foo", "1.0.0", "3.0.0")]);
    Ok(())
}

/// Two indexes on one host share a registry label, so the same move on each stays two moves,
/// both named by the same credential-free label and marked as sharing it.
#[test]
fn moves_on_two_indexes_of_one_host_stay_apart() -> eyre::Result<()> {
    let first = "sparse+https://user:secret@registry.example.com/first/";
    let second = "sparse+https://user:secret@registry.example.com/second/";
    let locks = |version: &str| {
        [
            dependent("web", &[format!("foo {version} ({first})").as_str()]),
            dependent("api", &[format!("foo {version} ({second})").as_str()]),
            block("foo", version, Some(first), &[]),
            block("foo", version, Some(second), &[]),
        ]
    };

    let moved = compare_locks(&locks("1.0.0"), &locks("1.1.0"))?;

    assert_eq!(
        ends(&moved.moves),
        [("foo", "1.0.0", "1.1.0"), ("foo", "1.0.0", "1.1.0")]
    );
    for each in &moved.moves {
        assert!(each.label_shared, "{each:?}");
        let label = each.package.registry.as_deref().unwrap_or_default();
        assert!(
            !label.contains("secret") && !label.contains("user"),
            "{label}"
        );
    }
    Ok(())
}

/// A departure and an arrival of one crate on one compatibility line, through unrelated
/// dependents, are no move: `a`, which bound `foo 1.0.0`, left the lock, and the new `c` binds
/// `foo 1.2.0`; each is a release no move ends at.
#[test]
fn unrelated_departures_and_arrivals_pair_nothing() -> eyre::Result<()> {
    let before = [
        dependent("a", &["foo 1.0.0"]),
        dependent("b", &["foo 1.1.0"]),
        leaf("foo", "1.0.0"),
        leaf("foo", "1.1.0"),
    ];
    let after = [
        dependent("b", &["foo 1.1.0"]),
        dependent("c", &["foo 1.2.0"]),
        leaf("foo", "1.1.0"),
        leaf("foo", "1.2.0"),
    ];

    let compared = compare_locks(&before, &after)?;

    assert_eq!(compared.moves, []);
    assert_eq!(
        releases(&compared),
        ["-a 1.0.0", "-foo 1.0.0", "+c 1.0.0", "+foo 1.2.0"]
    );
    Ok(())
}

/// An entry that names a version two sources lock selects no block, so it moves nothing even
/// when the version it names moves on one of them, and the versions that left and arrived are
/// releases no move ends at.
#[test]
fn an_entry_two_blocks_could_satisfy_moves_nothing() -> eyre::Result<()> {
    let before = [
        dependent("app", &["foo 1.0.0"]),
        leaf("foo", "1.0.0"),
        block("foo", "1.0.0", Some(ALT_SOURCE), &[]),
    ];
    let after = [
        dependent("app", &["foo 1.1.0"]),
        leaf("foo", "1.1.0"),
        block("foo", "1.0.0", Some(ALT_SOURCE), &[]),
    ];

    let compared = compare_locks(&before, &after)?;

    assert_eq!(compared.moves, []);
    assert_eq!(releases(&compared), ["-foo 1.0.0", "+foo 1.1.0"]);
    Ok(())
}

/// Direction and kind come from the two ends under semver precedence, whatever the steps between
/// them were; ends that meet move nothing, and so do ends that differ only in build metadata.
#[test]
fn direction_and_kind_come_from_the_ends() -> eyre::Result<()> {
    let moved = |from: &str, to: &str| -> eyre::Result<Vec<(bool, UpdateKind)>> {
        Ok(compare_locks(
            &[dependent("app", &["foo"]), leaf("foo", from)],
            &[dependent("app", &["foo"]), leaf("foo", to)],
        )?
        .moves
        .iter()
        .map(|moved| (moved.downgrade, moved.kind))
        .collect())
    };

    // `2 → 1 → 3` and `2 → 4 → 1` leave only their ends, and `2 → 4 → 2` returns to its start.
    assert_eq!(moved("2.0.0", "3.0.0")?, [(false, UpdateKind::Major)]);
    assert_eq!(moved("2.0.0", "1.0.0")?, [(true, UpdateKind::Major)]);
    assert_eq!(moved("2.0.0", "2.0.0")?, []);
    // A prerelease precedes its release.
    assert_eq!(moved("1.0.0-rc.1", "1.0.0")?, [(false, UpdateKind::Patch)]);
    assert_eq!(moved("1.1.0", "1.1.0-rc.1")?, [(true, UpdateKind::Patch)]);
    assert_eq!(moved("1.2.3+one", "1.2.3+two")?, []);
    Ok(())
}

/// A rebind between two blocks both locks hold is no version move, which the edge audit reports
/// instead: dependents swapping two coexisting copies move nothing here, and no release left or
/// arrived.
#[test]
fn a_rebind_between_coexisting_copies_is_no_version_move() -> eyre::Result<()> {
    let both = [leaf("foo", "1.0.0"), leaf("foo", "2.0.0")];
    let locks = |x: &str, y: &str| {
        let mut blocks = vec![
            dependent("x", &[format!("foo {x}").as_str()]),
            dependent("y", &[format!("foo {y}").as_str()]),
        ];
        blocks.extend(both.iter().cloned());
        blocks
    };

    let swapped = compare_locks(&locks("1.0.0", "2.0.0"), &locks("2.0.0", "1.0.0"))?;
    assert_eq!(swapped.moves, []);
    assert_eq!(releases(&swapped), Vec::<String>::new());

    // `app`'s entries `1.0.0`, `2.0.0` becoming `2.0.0`, `3.0.0` moved either `1 → 2` beside
    // `2 → 3`, or `1 → 3` beside an unmoved `2`; every block stays, so either way only bindings
    // moved, which the edge audit reports, and no version.
    let all = [
        dependent("holder", &["foo 1.0.0", "foo 2.0.0", "foo 3.0.0"]),
        leaf("foo", "1.0.0"),
        leaf("foo", "2.0.0"),
        leaf("foo", "3.0.0"),
    ];
    let app = |entries: &[&str]| {
        let mut blocks = vec![member("app", entries)];
        blocks.extend(all.iter().cloned());
        blocks
    };
    let undecided = compare_locks(
        &app(&["foo 1.0.0", "foo 2.0.0"]),
        &app(&["foo 2.0.0", "foo 3.0.0"]),
    )?;
    assert_eq!(undecided.moves, []);
    assert_eq!(releases(&undecided), Vec::<String>::new());
    Ok(())
}

/// `app` binds git `foo 1.0.0` throughout; once `newcomer` brings crates.io `foo 1.0.0`, Cargo
/// respells `app`'s entry with its git source, which binds the same block, so nothing moved and
/// only the two crates `newcomer` brought arrived.
#[test]
fn a_git_entry_respelled_with_its_source_moves_nothing() -> eyre::Result<()> {
    let git = "git+https://example.com/foo?branch=main#abc123";
    let before = [
        dependent("app", &["foo 1.0.0"]),
        dependent("holder", &["foo 2.0.0"]),
        block("foo", "1.0.0", Some(git), &[]),
        leaf("foo", "2.0.0"),
    ];
    let after = [
        dependent(
            "app",
            &["foo 1.0.0 (git+https://example.com/foo?branch=main)"],
        ),
        dependent("holder", &["foo 2.0.0"]),
        dependent(
            "newcomer",
            &["foo 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)"],
        ),
        block("foo", "1.0.0", Some(git), &[]),
        leaf("foo", "1.0.0"),
        leaf("foo", "2.0.0"),
    ];

    let compared = compare_locks(&before, &after)?;

    assert_eq!(compared.moves, []);
    assert_eq!(releases(&compared), ["+foo 1.0.0", "+newcomer 1.0.0"]);
    Ok(())
}

/// A crate whose every requirer changed version has no requirement continuing across the locks,
/// so it moves only through a declaration both images captured, such as a member's own; without
/// one its versions are releases no move ends at.
#[test]
fn a_changed_requirer_continues_no_binding_without_a_declaration() -> eyre::Result<()> {
    let locks = |app: &[&str]| {
        (
            [
                member("app", app),
                block("parent", "1.0.0", Some(CRATES_IO_SOURCE), &["foo"]),
                leaf("foo", "1.0.0"),
            ],
            [
                member("app", app),
                block("parent", "1.1.0", Some(CRATES_IO_SOURCE), &["foo"]),
                leaf("foo", "1.1.0"),
            ],
        )
    };
    let manifest = |dependencies: &str| {
        root_manifest(&formatdoc! {r#"
            [package]
            name = "app"
            version = "0.1.0"

            [dependencies]
            {dependencies}
        "#})
    };
    let undeclared = GeneratedMembers::undeclared();

    // Through `parent` alone
    let (before, after) = locks(&["parent"]);
    let only_parent = manifest(r#"parent = "1""#)?;
    let compared = compare_with((&before, &only_parent), (&after, &only_parent), &undeclared)?;
    assert_eq!(ends(&compared.moves), [("parent", "1.0.0", "1.1.0")]);
    assert_eq!(
        releases(&compared),
        [
            "-foo 1.0.0",
            "-parent 1.0.0 by #0",
            "+foo 1.1.0",
            "+parent 1.1.0 by #0"
        ]
    );

    // Declared by `app` as well
    let (before, after) = locks(&["foo", "parent"]);
    let both = manifest(indoc! {r#"
        foo = "1"
        parent = "1"
    "#})?;
    let compared = compare_with((&before, &both), (&after, &both), &undeclared)?;
    assert_eq!(
        ends(&compared.moves),
        [("foo", "1.0.0", "1.1.0"), ("parent", "1.0.0", "1.1.0")]
    );
    assert_eq!(
        releases(&compared),
        [
            "-foo 1.0.0 by #0",
            "-parent 1.0.0 by #1",
            "+foo 1.1.0 by #0",
            "+parent 1.1.0 by #1"
        ]
    );
    let app = MemberRef {
        name: "app".to_owned(),
        path: ".".to_owned(),
    };
    assert!(
        compared
            .moves
            .iter()
            .all(|moved| moved.members == [app.clone()])
    );
    Ok(())
}

/// A workspace member's entries alone identify none of its requirements: its name and version
/// do not say which directory it is, so without its manifest in both images nothing of it moves,
/// and the crate's two versions are releases no move ends at.
#[test]
fn a_path_dependent_without_a_captured_manifest_moves_nothing() -> eyre::Result<()> {
    let compared = compare_locks(
        &[member("app", &["foo"]), leaf("foo", "1.0.0")],
        &[member("app", &["foo"]), leaf("foo", "1.1.0")],
    )?;

    assert_eq!(compared.moves, []);
    assert_eq!(releases(&compared), ["-foo 1.0.0", "+foo 1.1.0"]);
    Ok(())
}

/// A member holding one crate through two entries, as renamed dependencies on two versions give
/// it, moves by its declarations when both images captured its manifest: each declaration's
/// requirement selects one entry, an inherited one through the workspace's own table.
/// A manifest only one image captured identifies nothing.
#[test]
fn a_member_with_two_entries_of_one_crate_moves_only_by_its_declarations() -> eyre::Result<()> {
    let before = [
        member("app", &["foo 1.0.0", "foo 2.0.0"]),
        leaf("foo", "1.0.0"),
        leaf("foo", "2.0.0"),
    ];
    let after = [
        member("app", &["foo 1.1.0", "foo 2.0.0"]),
        leaf("foo", "1.1.0"),
        leaf("foo", "2.0.0"),
    ];
    let manifest = root_manifest(indoc! {r#"
        [package]
        name = "app"
        version = "0.1.0"

        [workspace.dependencies]
        foo_new = { package = "foo", version = "2" }

        [dependencies]
        foo_old = { package = "foo", version = "1" }
        foo_new = { workspace = true }
    "#})?;
    let none = BTreeMap::new();
    let undeclared = GeneratedMembers::undeclared();

    // A manifest only one image holds proves nothing, so no move ends at the versions that left
    // and arrived.
    let one_sided = compare_with((&before, &manifest), (&after, &none), &undeclared)?;
    assert_eq!(one_sided.moves, []);
    assert_eq!(releases(&one_sided), ["-foo 1.0.0", "+foo 1.1.0"]);

    // The declarations prove both aliases' fate, so the move ends at both.
    let declared = compare_with((&before, &manifest), (&after, &manifest), &undeclared)?;
    assert_eq!(ends(&declared.moves), [("foo", "1.0.0", "1.1.0")]);
    assert_eq!(
        releases(&declared),
        ["-foo 1.0.0 by #0", "+foo 1.1.0 by #0"]
    );
    let [moved] = declared.moves.as_slice() else {
        eyre::bail!("one move expected: {declared:?}");
    };
    assert_eq!(
        moved.members,
        [MemberRef {
            name: "app".to_owned(),
            path: ".".to_owned(),
        }]
    );
    Ok(())
}

/// `holder` pairs `foo 1.0.0 → 1.1.0`, but `app`'s entries `1.0.0`, `2.0.0` becoming `1.1.0`, `2.0.0`
/// could also be `2.0.0 → 1.1.0` beside `1.0.0 → 2.0.0`: only a declaration for each entry that
/// moved names `app` among the move's members, and one for the entry that stayed does not.
/// Either way, the versions that left and arrived are the move's ends.
#[test]
fn entries_the_lock_cannot_pair_need_a_declaration_for_each() -> eyre::Result<()> {
    let image = |app: &[&str], foo: &str| {
        [
            member("app", app),
            dependent("holder", &[&format!("foo {foo}")]),
            leaf("foo", foo),
            leaf("foo", "2.0.0"),
        ]
    };
    let before = image(&["foo 1.0.0", "foo 2.0.0"], "1.0.0");
    let after = image(&["foo 1.1.0", "foo 2.0.0"], "1.1.0");
    let manifest = |dependencies: &str| {
        root_manifest(&formatdoc! {r#"
            [package]
            name = "app"
            version = "0.1.0"

            [dependencies]
            {dependencies}
        "#})
    };
    let undeclared = GeneratedMembers::undeclared();

    let members = |compared: &LockComparison| -> Vec<Vec<MemberRef>> {
        compared
            .moves
            .iter()
            .map(|moved| moved.members.clone())
            .collect()
    };
    let app = MemberRef {
        name: "app".to_owned(),
        path: ".".to_owned(),
    };

    let raw = compare_locks(&before, &after)?;
    assert_eq!(ends(&raw.moves), [("foo", "1.0.0", "1.1.0")]);
    assert_eq!(members(&raw), [Vec::new()]);
    assert_eq!(releases(&raw), ["-foo 1.0.0 by #0", "+foo 1.1.0 by #0"]);

    let stayed = manifest(r#"foo_new = { package = "foo", version = "2" }"#)?;
    let partly = compare_with((&before, &stayed), (&after, &stayed), &undeclared)?;
    assert_eq!(members(&partly), [Vec::new()]);

    let moved = manifest(r#"foo_old = { package = "foo", version = "1" }"#)?;
    let declared = compare_with((&before, &moved), (&after, &moved), &undeclared)?;
    assert_eq!(ends(&declared.moves), [("foo", "1.0.0", "1.1.0")]);
    assert_eq!(members(&declared), [vec![app]]);
    assert_eq!(
        releases(&declared),
        ["-foo 1.0.0 by #0", "+foo 1.1.0 by #0"]
    );
    Ok(())
}

/// A key renamed onto another package is another requirement, so `codec` going from `foo 1` to
/// `bar 2` moves neither crate, whatever versions the two share.
#[test]
fn a_key_renamed_onto_another_package_moves_nothing() -> eyre::Result<()> {
    let manifest = |package: &str, requirement: &str| {
        root_manifest(&formatdoc! {r#"
            [package]
            name = "app"
            version = "0.1.0"

            [dependencies]
            codec = {{ package = "{package}", version = "{requirement}" }}
        "#})
    };

    let compared = compare_with(
        (
            &[member("app", &["foo"]), leaf("foo", "1.0.0")],
            &manifest("foo", "1")?,
        ),
        (
            &[member("app", &["bar"]), leaf("bar", "2.0.0")],
            &manifest("bar", "2")?,
        ),
        &GeneratedMembers::undeclared(),
    )?;

    assert_eq!(compared.moves, []);
    Ok(())
}

/// A member whose two declarations of a crate converge on one version, a dev-dependency raised
/// onto the major its normal dependency holds, moves the raised declaration's entry: the lock
/// then lists the crate once, and only the manifests say which declaration bound the old entry.
#[test]
fn two_declarations_converging_on_one_entry_move_the_raised_one() -> eyre::Result<()> {
    let before = [
        member("app", &["itoa 0.4.8", "itoa 1.0.11"]),
        leaf("itoa", "0.4.8"),
        leaf("itoa", "1.0.11"),
    ];
    let after = [member("app", &["itoa"]), leaf("itoa", "1.0.11")];
    let manifest = |dev: &str| {
        root_manifest(&formatdoc! {r#"
            [package]
            name = "app"
            version = "0.1.0"

            [dependencies]
            itoa = "1"

            [dev-dependencies]
            itoa = "{dev}"
        "#})
    };

    let compared = compare_with(
        (&before, &manifest("0.4")?),
        (&after, &manifest("1")?),
        &GeneratedMembers::undeclared(),
    )?;

    assert_eq!(ends(&compared.moves), [("itoa", "0.4.8", "1.0.11")]);
    assert_eq!(releases(&compared), ["-itoa 0.4.8 by #0"]);
    Ok(())
}

/// A member's manifest captured at another path in each image is two unrelated members, so a
/// crate both declare moves nothing.
#[test]
fn a_member_replaced_at_another_path_moves_nothing() -> eyre::Result<()> {
    let manifest = |path: &str| -> eyre::Result<BTreeMap<Utf8PathBuf, DocumentMut>> {
        Ok(BTreeMap::from([(
            Utf8PathBuf::from(path),
            indoc! {r#"
                [package]
                name = "app"
                version = "0.1.0"

                [dependencies]
                foo = "1"
            "#}
            .parse()?,
        )]))
    };

    let compared = compare_with(
        (
            &[member("app", &["foo"]), leaf("foo", "1.0.0")],
            &manifest("old/Cargo.toml")?,
        ),
        (
            &[member("app", &["foo"]), leaf("foo", "1.1.0")],
            &manifest("new/Cargo.toml")?,
        ),
        &GeneratedMembers::undeclared(),
    )?;

    assert_eq!(compared.moves, []);
    Ok(())
}

/// A move to another source, or between git revisions, is no version move: the versions belong
/// to different packages, or carry no order.
/// Each side is a release of its own, labelled by its source's kind and host alone, never the
/// credential or path its URL carries, so a revision switch at one version is a removal and an
/// addition that share their label.
#[test]
fn a_source_change_is_no_version_move() -> eyre::Result<()> {
    let registry = compare_locks(
        &[dependent("app", &["foo"]), leaf("foo", "1.0.0")],
        &[
            dependent("app", &["foo"]),
            block("foo", "1.1.0", Some(ALT_SOURCE), &[]),
        ],
    )?;
    assert_eq!(registry.moves, []);
    assert_eq!(
        labelled(&registry),
        [
            "-foo 1.0.0 crates.io",
            "+foo 1.1.0 registry:registry.example.com"
        ]
    );

    let git = |revision: &str| {
        block(
            "foo",
            "1.0.0",
            Some(&format!(
                "git+https://user:SECRET@example.com/TOKEN/foo?branch=main#{revision}"
            )),
            &[],
        )
    };
    let revision = compare_locks(
        &[dependent("app", &["foo"]), git("aaaaaa")],
        &[dependent("app", &["foo"]), git("bbbbbb")],
    )?;
    assert_eq!(revision.moves, []);
    assert_eq!(
        labelled(&revision),
        ["-foo 1.0.0 git:example.com", "+foo 1.0.0 git:example.com"]
    );
    Ok(())
}

/// Each release one image holds alone, `-` where it departed and `+` where it arrived, with the
/// registry label a report row names it by.
fn labelled(compared: &LockComparison) -> Vec<String> {
    let listed = |sign: &'static str, releases: &[LockRelease]| -> Vec<String> {
        releases
            .iter()
            .map(|release| {
                let label = release.package.registry.as_deref().unwrap_or("-");
                format!("{sign}{} {} {label}", release.package.name, release.version)
            })
            .collect()
    };
    let mut lines = listed("-", &compared.departed);
    lines.extend(listed("+", &compared.arrived));
    lines
}

/// A generated member's declaration names no authored member, so its move is not direct.
#[test]
fn a_generated_members_declaration_is_not_direct() -> eyre::Result<()> {
    let manifest = root_manifest(indoc! {r#"
        [package]
        name = "hack"
        version = "0.1.0"

        [dependencies]
        foo = "1"
    "#})?;

    let compared = compare_with(
        (&[member("hack", &["foo"]), leaf("foo", "1.0.0")], &manifest),
        (&[member("hack", &["foo"]), leaf("foo", "1.1.0")], &manifest),
        &GeneratedMembers::declared(vec!["hack".to_owned()]),
    )?;

    assert_eq!(ends(&compared.moves), [("foo", "1.0.0", "1.1.0")]);
    assert!(compared.moves.iter().all(|moved| moved.members.is_empty()));
    Ok(())
}
