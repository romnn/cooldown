use super::compare;
use crate::lock::UvLock;
use crate::pypi::PYPI;
use color_eyre::eyre;
use cooldown_core::{LockComparison, LockMove, MemberRef, PackageId, UpdateKind, Version};
use indoc::formatdoc;

/// One image of a two-member workspace locked in two forks.
///
/// `app` is the root and `lib` lives at `packages/lib`.
/// `app` declares numpy for Python before 3.12 and `lib` for 3.12 on, so each binds the numpy
/// release of its own fork.
/// `lib` also declares the registry package `pandas`, which requires pytz.
struct Workspace<'a> {
    /// The numpy release the fork before Python 3.12 locks.
    app_numpy: &'a str,
    /// The numpy release the fork from Python 3.12 on locks.
    lib_numpy: &'a str,
    /// The pandas release `lib` binds.
    pandas: &'a str,
    /// The pytz release `pandas` binds.
    pytz: &'a str,
    /// Further dependency entries of `app`.
    app_entries: &'a str,
    /// The `[[package]]` blocks those entries bind.
    packages: &'a str,
}

impl Workspace<'_> {
    fn lock(&self) -> String {
        let Workspace {
            app_numpy,
            lib_numpy,
            pandas,
            pytz,
            app_entries,
            packages,
        } = self;
        formatdoc! {r#"
            version = 1
            revision = 3
            requires-python = ">=3.10"
            resolution-markers = [
                "python_full_version >= '3.12'",
                "python_full_version < '3.12'",
            ]

            [manifest]
            members = ["app", "lib"]

            [[package]]
            name = "app"
            version = "0.1.0"
            source = {{ virtual = "." }}
            dependencies = [
                {{ name = "lib" }},
                {{ name = "numpy", version = "{app_numpy}", source = {{ registry = "https://pypi.org/simple" }}, marker = "python_full_version < '3.12'" }},
                {app_entries}
            ]

            [[package]]
            name = "lib"
            version = "0.1.0"
            source = {{ editable = "packages/lib" }}
            dependencies = [
                {{ name = "numpy", version = "{lib_numpy}", source = {{ registry = "https://pypi.org/simple" }}, marker = "python_full_version >= '3.12'" }},
                {{ name = "pandas" }},
            ]

            [[package]]
            name = "numpy"
            version = "{app_numpy}"
            source = {{ registry = "https://pypi.org/simple" }}
            resolution-markers = ["python_full_version < '3.12'"]

            [[package]]
            name = "numpy"
            version = "{lib_numpy}"
            source = {{ registry = "https://pypi.org/simple" }}
            resolution-markers = ["python_full_version >= '3.12'"]

            [[package]]
            name = "pandas"
            version = "{pandas}"
            source = {{ registry = "https://pypi.org/simple" }}
            dependencies = [{{ name = "pytz" }}]

            [[package]]
            name = "pytz"
            version = "{pytz}"
            source = {{ registry = "https://pypi.org/simple" }}

            {packages}
        "#}
    }
}

/// The workspace before the run: numpy 2.0.0 before Python 3.12 and 1.9.0 from 3.12 on.
const BEFORE: Workspace<'static> = Workspace {
    app_numpy: "2.0.0",
    lib_numpy: "1.9.0",
    pandas: "2.2.0",
    pytz: "2024.1",
    app_entries: "",
    packages: "",
};

/// The workspace the run leaves: `app`'s fork moved back to 1.9.0 and `lib`'s on to 1.10.0.
const AFTER: Workspace<'static> = Workspace {
    app_numpy: "1.9.0",
    lib_numpy: "1.10.0",
    pandas: "2.2.0",
    pytz: "2024.2",
    app_entries: "",
    packages: "",
};

fn compare_locks(before: &Workspace<'_>, after: &Workspace<'_>) -> eyre::Result<LockComparison> {
    Ok(compare(
        &UvLock::parse(&before.lock())?,
        &UvLock::parse(&after.lock())?,
    ))
}

fn package(name: &str) -> PackageId {
    PackageId::new(crate::UV_ID, name, Some(PYPI.to_owned()))
}

fn member(name: &str, path: &str) -> MemberRef {
    MemberRef {
        name: name.to_owned(),
        path: path.to_owned(),
    }
}

/// The moves from [`BEFORE`] to [`AFTER`].
fn workspace_moves() -> Vec<LockMove> {
    vec![
        LockMove {
            package: package("numpy"),
            from: Version::new("1.9.0"),
            to: Version::new("1.10.0"),
            kind: UpdateKind::Minor,
            downgrade: false,
            label_shared: false,
            members: vec![member("lib", "packages/lib")],
        },
        LockMove {
            package: package("numpy"),
            from: Version::new("2.0.0"),
            to: Version::new("1.9.0"),
            kind: UpdateKind::Major,
            downgrade: true,
            label_shared: false,
            members: vec![member("app", ".")],
        },
        LockMove {
            package: package("pytz"),
            from: Version::new("2024.1"),
            to: Version::new("2024.2"),
            kind: UpdateKind::Minor,
            downgrade: false,
            label_shared: false,
            members: Vec::new(),
        },
    ]
}

/// Each member's numpy declaration moves its own fork's release, `app` 2.0.0 → 1.9.0 while `lib`
/// moves 1.9.0 → 1.10.0, so the two are two moves, each naming only its own member, never one
/// chained 2.0.0 → 1.10.0.
/// A dependency entry of a package that kept its version, source and fork proves its move too,
/// naming no member.
#[test]
fn each_fork_of_each_member_moves_on_its_own() -> eyre::Result<()> {
    let comparison = compare_locks(&BEFORE, &AFTER)?;

    // PEP 440 orders 1.10.0 after 1.9.0 and 1.9.0 before 2.0.0, whatever the string order says.
    assert_eq!(comparison.moves, workspace_moves());
    assert!(!comparison.unpaired);
    Ok(())
}

/// A fork split and a move to another index sit beside the workspace's moves and add none.
///
/// `idna` splits into one release per fork, so no entry of `app` continues and nothing says which
/// release replaced 3.6: no row, and the comparison is unpaired, which the run reports as its one
/// `unpaired_move` warning.
/// `certifi` moves to another index, a source switch rather than a version move, which warns
/// nothing.
#[test]
fn an_ambiguous_fork_and_another_index_move_nothing() -> eyre::Result<()> {
    let before = Workspace {
        app_entries: r#"{ name = "certifi" }, { name = "idna" },"#,
        packages: indoc::indoc! {r#"
            [[package]]
            name = "certifi"
            version = "2024.2.2"
            source = { registry = "https://pypi.org/simple" }

            [[package]]
            name = "idna"
            version = "3.6"
            source = { registry = "https://pypi.org/simple" }
        "#},
        ..BEFORE
    };
    let after = Workspace {
        app_entries: indoc::indoc! {r#"
            { name = "certifi" },
            { name = "idna", version = "3.7", source = { registry = "https://pypi.org/simple" }, marker = "python_full_version < '3.12'" },
            { name = "idna", version = "3.8", source = { registry = "https://pypi.org/simple" }, marker = "python_full_version >= '3.12'" },
        "#},
        packages: indoc::indoc! {r#"
            [[package]]
            name = "certifi"
            version = "2024.6.2"
            source = { registry = "https://mirror.example.com/simple" }

            [[package]]
            name = "idna"
            version = "3.7"
            source = { registry = "https://pypi.org/simple" }
            resolution-markers = ["python_full_version < '3.12'"]

            [[package]]
            name = "idna"
            version = "3.8"
            source = { registry = "https://pypi.org/simple" }
            resolution-markers = ["python_full_version >= '3.12'"]
        "#},
        ..AFTER
    };

    let split = compare_locks(&before, &after)?;
    assert_eq!(split.moves, workspace_moves());
    assert!(split.unpaired);

    // Without the split, the index switch alone leaves every change accounted for.
    let unsplit = Workspace {
        app_entries: r#"{ name = "certifi" }, { name = "idna" },"#,
        packages: indoc::indoc! {r#"
            [[package]]
            name = "certifi"
            version = "2024.6.2"
            source = { registry = "https://mirror.example.com/simple" }

            [[package]]
            name = "idna"
            version = "3.6"
            source = { registry = "https://pypi.org/simple" }
        "#},
        ..AFTER
    };
    let switched = compare_locks(&before, &unsplit)?;
    assert_eq!(switched.moves, workspace_moves());
    assert!(!switched.unpaired);
    Ok(())
}

/// A requirement of a package that moved with it is another requirement, so pytz, which only
/// `pandas` requires, moved with nothing to say which release replaced which: no row, and the
/// comparison is unpaired.
/// `pandas` itself moved through `lib`'s continuing declaration.
#[test]
fn a_move_only_a_replaced_holder_binds_is_unpaired() -> eyre::Result<()> {
    let after = Workspace {
        pandas: "2.2.1",
        ..AFTER
    };

    let comparison = compare_locks(&BEFORE, &after)?;

    let pandas = LockMove {
        package: package("pandas"),
        from: Version::new("2.2.0"),
        to: Version::new("2.2.1"),
        kind: UpdateKind::Patch,
        downgrade: false,
        label_shared: false,
        members: vec![member("lib", "packages/lib")],
    };
    let mut expected = workspace_moves();
    expected.retain(|moved| moved.package.name != "pytz");
    expected.push(pandas);
    assert_eq!(comparison.moves, expected);
    assert!(comparison.unpaired);
    Ok(())
}
