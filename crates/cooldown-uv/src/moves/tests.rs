use super::compare;
use crate::lock::UvLock;
use crate::pypi::PYPI;
use color_eyre::eyre;
use cooldown_core::{
    CoreError, LockComparison, LockMove, LockRelease, MemberRef, PackageId, UpdateKind, Version,
};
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
    )?)
}

/// Each release one image holds alone, `-` where it departed and `+` where it arrived, with its
/// registry label, `-` for none, then the index of every move that ends at it.
fn releases(comparison: &LockComparison) -> Vec<String> {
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
    let mut lines = listed("-", &comparison.departed);
    lines.extend(listed("+", &comparison.arrived));
    lines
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
/// Every release that left or arrived is an end of one of the moves.
#[test]
fn each_fork_of_each_member_moves_on_its_own() -> eyre::Result<()> {
    let comparison = compare_locks(&BEFORE, &AFTER)?;

    // PEP 440 orders 1.10.0 after 1.9.0 and 1.9.0 before 2.0.0, whatever the string order says.
    assert_eq!(comparison.moves, workspace_moves());
    assert_eq!(
        releases(&comparison),
        [
            "-numpy 2.0.0 pypi by #1",
            "-pytz 2024.1 pypi by #2",
            "+numpy 1.10.0 pypi by #0",
            "+pytz 2024.2 pypi by #2"
        ]
    );
    Ok(())
}

/// A fork split and a move to another index sit beside the workspace's moves and add none.
///
/// `idna` splits into one release per fork, so no entry of `app` continues and nothing says which
/// release replaced 3.6: no move, and 3.6 is a release that left beside two that arrived.
/// `certifi` moves to another index, a source switch rather than a version move, so it gets no
/// move either, and the releases it left and arrived at are listed like any other.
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
    assert_eq!(
        releases(&split),
        [
            "-certifi 2024.2.2 pypi",
            "-idna 3.6 pypi",
            "-numpy 2.0.0 pypi by #1",
            "-pytz 2024.1 pypi by #2",
            "+certifi 2024.6.2 pypi",
            "+idna 3.7 pypi",
            "+idna 3.8 pypi",
            "+numpy 1.10.0 pypi by #0",
            "+pytz 2024.2 pypi by #2"
        ]
    );

    // Without the split, the index switch alone is a departure and an arrival.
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
    assert_eq!(
        releases(&switched),
        [
            "-certifi 2024.2.2 pypi",
            "-numpy 2.0.0 pypi by #1",
            "-pytz 2024.1 pypi by #2",
            "+certifi 2024.6.2 pypi",
            "+numpy 1.10.0 pypi by #0",
            "+pytz 2024.2 pypi by #2"
        ]
    );
    Ok(())
}

/// A requirement of a package that moved with it is another requirement, so pytz, which only
/// `pandas` requires, moved with nothing to say which release replaced which: no move ends at
/// either pytz release.
/// `pandas` itself moved through `lib`'s continuing declaration.
#[test]
fn a_move_only_a_replaced_holder_binds_is_no_move() -> eyre::Result<()> {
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
    assert_eq!(
        releases(&comparison),
        [
            "-numpy 2.0.0 pypi by #1",
            "-pandas 2.2.0 pypi by #2",
            "-pytz 2024.1 pypi",
            "+numpy 1.10.0 pypi by #0",
            "+pandas 2.2.1 pypi by #2",
            "+pytz 2024.2 pypi"
        ]
    );
    Ok(())
}

/// A lock of `packages` resolved for the Python versions `requires_python` allows.
fn lock_text(requires_python: &str, packages: &str) -> String {
    formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = "{requires_python}"

        [manifest]
        members = ["app", "lib"]

        {packages}
    "#}
}

fn compare_texts(before: &str, after: &str) -> cooldown_core::Result<LockComparison> {
    compare(&UvLock::parse(before)?, &UvLock::parse(after)?)
}

/// The project declares `x==1` for Python before 3.11 and `x==2` from 3.11 on.
/// Each lock's `requires-python` leaves one declaration unconditional, so uv records neither
/// marker, and the two entries look alike although the declaration that binds them changed: no
/// move ends at either release of `x`.
#[test]
fn a_marker_under_another_requires_python_is_another_requirement() -> eyre::Result<()> {
    let packages = |x: &str| {
        formatdoc! {r#"
            [[package]]
            name = "app"
            version = "0.1.0"
            source = {{ virtual = "." }}
            dependencies = [{{ name = "x" }}]

            [[package]]
            name = "x"
            version = "{x}"
            source = {{ registry = "https://pypi.org/simple" }}
        "#}
    };

    let comparison = compare_texts(
        &lock_text("==3.10.*", &packages("1.0")),
        &lock_text(">=3.12", &packages("2.0")),
    )?;

    assert_eq!(comparison.moves, []);
    assert_eq!(releases(&comparison), ["-x 1.0 pypi", "+x 2.0 pypi"]);
    Ok(())
}

/// `h`, the only requirer of `x` 1.0, moved to a version that requires the `x` 2.0 another fork
/// already holds, so `x` gained no release.
/// Nothing proves `h`'s requirement moved, so `x` 1.0 is a release that left with no move to end
/// at it.
#[test]
fn a_replaced_holder_rebinding_onto_another_forks_release_is_no_move() -> eyre::Result<()> {
    let before = lock_text(
        ">=3.10",
        indoc::indoc! {r#"
            [[package]]
            name = "app"
            version = "0.1.0"
            source = { virtual = "." }
            dependencies = [{ name = "g" }, { name = "h" }]

            [[package]]
            name = "g"
            version = "1.0"
            source = { registry = "https://pypi.org/simple" }
            dependencies = [{ name = "x", version = "2.0", source = { registry = "https://pypi.org/simple" } }]

            [[package]]
            name = "h"
            version = "1.0"
            source = { registry = "https://pypi.org/simple" }
            dependencies = [{ name = "x", version = "1.0", source = { registry = "https://pypi.org/simple" } }]

            [[package]]
            name = "x"
            version = "1.0"
            source = { registry = "https://pypi.org/simple" }
            resolution-markers = ["python_full_version < '3.12'"]

            [[package]]
            name = "x"
            version = "2.0"
            source = { registry = "https://pypi.org/simple" }
            resolution-markers = ["python_full_version >= '3.12'"]
        "#},
    );
    let after = lock_text(
        ">=3.10",
        indoc::indoc! {r#"
            [[package]]
            name = "app"
            version = "0.1.0"
            source = { virtual = "." }
            dependencies = [{ name = "g" }, { name = "h" }]

            [[package]]
            name = "g"
            version = "1.0"
            source = { registry = "https://pypi.org/simple" }
            dependencies = [{ name = "x" }]

            [[package]]
            name = "h"
            version = "1.1"
            source = { registry = "https://pypi.org/simple" }
            dependencies = [{ name = "x" }]

            [[package]]
            name = "x"
            version = "2.0"
            source = { registry = "https://pypi.org/simple" }
        "#},
    );

    let comparison = compare_texts(&before, &after)?;

    // `h` itself moved through the root's declaration; `x` did not.
    let moved: Vec<&str> = comparison
        .moves
        .iter()
        .map(|moved| moved.package.name.as_str())
        .collect();
    assert_eq!(moved, ["h"]);
    assert_eq!(
        releases(&comparison),
        ["-h 1.0 pypi by #0", "-x 1.0 pypi", "+h 1.1 pypi by #0"]
    );
    Ok(())
}

/// `x` lost 1.0 at one index and gained 3.0 at another, while `h`'s replacement rebound onto the
/// 2.0 the first index already served: `h`'s requirement may have moved from 1.0 to 2.0, but
/// nothing proves it, so each is a release no move ends at.
#[test]
fn a_departure_at_one_index_beside_an_arrival_at_another_is_no_move() -> eyre::Result<()> {
    let before = lock_text(
        ">=3.10",
        indoc::indoc! {r#"
            [[package]]
            name = "app"
            version = "0.1.0"
            source = { virtual = "." }
            dependencies = [{ name = "g" }, { name = "h" }]

            [[package]]
            name = "g"
            version = "1.0"
            source = { registry = "https://pypi.org/simple" }
            dependencies = [{ name = "x", version = "2.0", source = { registry = "https://pypi.org/simple" } }]

            [[package]]
            name = "h"
            version = "1.0"
            source = { registry = "https://pypi.org/simple" }
            dependencies = [{ name = "x", version = "1.0", source = { registry = "https://pypi.org/simple" } }]

            [[package]]
            name = "x"
            version = "1.0"
            source = { registry = "https://pypi.org/simple" }

            [[package]]
            name = "x"
            version = "2.0"
            source = { registry = "https://pypi.org/simple" }
        "#},
    );
    let after = lock_text(
        ">=3.10",
        indoc::indoc! {r#"
            [[package]]
            name = "app"
            version = "0.1.0"
            source = { virtual = "." }
            dependencies = [{ name = "g" }, { name = "h" }, { name = "j" }]

            [[package]]
            name = "g"
            version = "1.0"
            source = { registry = "https://pypi.org/simple" }
            dependencies = [{ name = "x", version = "2.0", source = { registry = "https://pypi.org/simple" } }]

            [[package]]
            name = "h"
            version = "1.1"
            source = { registry = "https://pypi.org/simple" }
            dependencies = [{ name = "x", version = "2.0", source = { registry = "https://pypi.org/simple" } }]

            [[package]]
            name = "j"
            version = "1.0"
            source = { registry = "https://pypi.org/simple" }
            dependencies = [{ name = "x", version = "3.0", source = { registry = "https://mirror.example.com/simple" } }]

            [[package]]
            name = "x"
            version = "2.0"
            source = { registry = "https://pypi.org/simple" }

            [[package]]
            name = "x"
            version = "3.0"
            source = { registry = "https://mirror.example.com/simple" }
        "#},
    );

    let comparison = compare_texts(&before, &after)?;

    let moved: Vec<&str> = comparison
        .moves
        .iter()
        .map(|moved| moved.package.name.as_str())
        .collect();
    assert_eq!(moved, ["h"]);
    assert_eq!(
        releases(&comparison),
        [
            "-h 1.0 pypi by #0",
            "-x 1.0 pypi",
            "+h 1.1 pypi by #0",
            "+j 1.0 pypi",
            "+x 3.0 pypi"
        ]
    );
    Ok(())
}

/// `lib`'s declaration would prove `x` 1.0 → 3.0, while `app`'s later entry names a version but
/// no source although two `x` packages are locked, which uv refuses to read.
/// `app`'s requirement could have moved to the 2.0 `g` holds, between the same releases a row
/// would report, so the later image is unreadable and the run reports that the lock could not be
/// compared, with no row at all.
/// So is a lock that records one package twice, even under two spellings of one version.
#[test]
fn a_lock_uv_refuses_to_read_cannot_be_compared() {
    let before = lock_text(
        ">=3.10",
        indoc::indoc! {r#"
            [[package]]
            name = "app"
            version = "0.1.0"
            source = { virtual = "." }
            dependencies = [{ name = "x", version = "1.0", source = { registry = "https://pypi.org/simple" } }]

            [[package]]
            name = "lib"
            version = "0.1.0"
            source = { editable = "packages/lib" }
            dependencies = [
                { name = "g" },
                { name = "x", version = "1.0", source = { registry = "https://pypi.org/simple" } },
            ]

            [[package]]
            name = "g"
            version = "1.0"
            source = { registry = "https://pypi.org/simple" }
            dependencies = [{ name = "x", version = "2.0", source = { registry = "https://pypi.org/simple" } }]

            [[package]]
            name = "x"
            version = "1.0"
            source = { registry = "https://pypi.org/simple" }

            [[package]]
            name = "x"
            version = "2.0"
            source = { registry = "https://pypi.org/simple" }
        "#},
    );
    let after = lock_text(
        ">=3.10",
        indoc::indoc! {r#"
            [[package]]
            name = "app"
            version = "0.1.0"
            source = { virtual = "." }
            dependencies = [{ name = "x", version = "3.0" }]

            [[package]]
            name = "lib"
            version = "0.1.0"
            source = { editable = "packages/lib" }
            dependencies = [
                { name = "g" },
                { name = "x", version = "3.0", source = { registry = "https://pypi.org/simple" } },
            ]

            [[package]]
            name = "g"
            version = "1.0"
            source = { registry = "https://pypi.org/simple" }
            dependencies = [{ name = "x", version = "2.0", source = { registry = "https://pypi.org/simple" } }]

            [[package]]
            name = "x"
            version = "2.0"
            source = { registry = "https://pypi.org/simple" }

            [[package]]
            name = "x"
            version = "3.0"
            source = { registry = "https://pypi.org/simple" }
        "#},
    );

    assert!(matches!(
        compare_texts(&before, &after),
        Err(CoreError::LockUnreadable(_))
    ));

    // The same package locked twice, as `1.0` and as `1.0.0`
    let twice = lock_text(
        ">=3.10",
        indoc::indoc! {r#"
            [[package]]
            name = "app"
            version = "0.1.0"
            source = { virtual = "." }
            dependencies = [{ name = "x", version = "1.0", source = { registry = "https://pypi.org/simple" } }]

            [[package]]
            name = "x"
            version = "1.0"
            source = { registry = "https://pypi.org/simple" }

            [[package]]
            name = "x"
            version = "1.0.0"
            source = { registry = "https://pypi.org/simple" }
        "#},
    );
    assert!(matches!(
        compare_texts(&before, &twice),
        Err(CoreError::LockUnreadable(_))
    ));
}

/// A local archive rebuilt in place keeps its path and version but records another hash, so it
/// is another holder: its requirement of `x` proves no move.
/// It is another release too, a removal and an addition at one version, with no label for a local
/// path.
#[test]
fn a_rebuilt_archive_is_another_holder() -> eyre::Result<()> {
    let packages = |hash: &str, x: &str| {
        formatdoc! {r#"
            [[package]]
            name = "app"
            version = "0.1.0"
            source = {{ virtual = "." }}
            dependencies = [{{ name = "localpkg" }}]

            [[package]]
            name = "localpkg"
            version = "1.0.0"
            source = {{ path = "dist/localpkg-1.0.0.tar.gz" }}
            dependencies = [{{ name = "x" }}]
            sdist = {{ hash = "sha256:{hash}" }}

            [[package]]
            name = "x"
            version = "{x}"
            source = {{ registry = "https://pypi.org/simple" }}
        "#}
    };

    let comparison = compare_texts(
        &lock_text(">=3.10", &packages("aaaa", "1.0")),
        &lock_text(">=3.10", &packages("bbbb", "2.0")),
    )?;

    assert_eq!(comparison.moves, []);
    assert_eq!(
        releases(&comparison),
        [
            "-localpkg 1.0.0 -",
            "-x 1.0 pypi",
            "+localpkg 1.0.0 -",
            "+x 2.0 pypi"
        ]
    );
    Ok(())
}

/// `h` moved to a version that requires `x` with another extra and binds another release of it,
/// so the requirement that bound `x` 1.0 is not the one that binds `x` 2.0: `h` has its move, and
/// no move ends at the release `x` left or the one it arrived at.
#[test]
fn a_requirement_whose_extras_changed_proves_no_move() -> eyre::Result<()> {
    let packages = |h: &str, extra: &str, x: &str| {
        formatdoc! {r#"
            [[package]]
            name = "app"
            version = "0.1.0"
            source = {{ virtual = "." }}
            dependencies = [{{ name = "h" }}]

            [[package]]
            name = "h"
            version = "{h}"
            source = {{ registry = "https://pypi.org/simple" }}
            dependencies = [{{ name = "x", extra = ["{extra}"] }}]

            [[package]]
            name = "x"
            version = "{x}"
            source = {{ registry = "https://pypi.org/simple" }}
        "#}
    };

    let comparison = compare_texts(
        &lock_text(">=3.10", &packages("1.0", "foo", "1.0")),
        &lock_text(">=3.10", &packages("2.0", "bar", "2.0")),
    )?;

    let moved: Vec<&str> = comparison
        .moves
        .iter()
        .map(|moved| moved.package.name.as_str())
        .collect();
    assert_eq!(moved, ["h"]);
    assert_eq!(
        releases(&comparison),
        [
            "-h 1.0 pypi by #0",
            "-x 1.0 pypi",
            "+h 2.0 pypi by #0",
            "+x 2.0 pypi"
        ]
    );
    Ok(())
}

/// Both locks cover the same Python versions, but the run resolved for another supported
/// environment, which uv factors out of every marker it records, so an entry without a marker can
/// stand for another declaration: no move ends at either release of `x`.
#[test]
fn a_marker_under_another_supported_environment_is_another_requirement() -> eyre::Result<()> {
    let lock = |environment: &str, x: &str| {
        formatdoc! {r#"
            version = 1
            revision = 3
            requires-python = ">=3.10"
            supported-markers = ["{environment}"]

            [[package]]
            name = "app"
            version = "0.1.0"
            source = {{ virtual = "." }}
            dependencies = [{{ name = "x" }}]

            [[package]]
            name = "x"
            version = "{x}"
            source = {{ registry = "https://pypi.org/simple" }}
        "#}
    };

    let comparison = compare_texts(
        &lock("sys_platform == 'linux'", "1.0"),
        &lock("sys_platform == 'win32'", "2.0"),
    )?;

    assert_eq!(comparison.moves, []);
    assert_eq!(releases(&comparison), ["-x 1.0 pypi", "+x 2.0 pypi"]);
    Ok(())
}

/// `p` is installed only on Linux, and uv records the markers of its entries relative to that, so
/// its entry of `x` without a marker can stand for another declaration in each lock: it proves
/// no move, although `p` itself did not change.
#[test]
fn an_entry_of_a_package_installed_only_somewhere_proves_no_move() -> eyre::Result<()> {
    let packages = |x: &str| {
        formatdoc! {r#"
            [[package]]
            name = "app"
            version = "0.1.0"
            source = {{ virtual = "." }}
            dependencies = [{{ name = "p", marker = "sys_platform == 'linux'" }}]

            [[package]]
            name = "p"
            version = "1.0"
            source = {{ registry = "https://pypi.org/simple" }}
            dependencies = [{{ name = "x" }}]

            [[package]]
            name = "x"
            version = "{x}"
            source = {{ registry = "https://pypi.org/simple" }}
        "#}
    };

    let comparison = compare_texts(
        &lock_text(">=3.10", &packages("1.0")),
        &lock_text(">=3.10", &packages("2.0")),
    )?;

    assert_eq!(comparison.moves, []);
    assert_eq!(releases(&comparison), ["-x 1.0 pypi", "+x 2.0 pypi"]);
    Ok(())
}

/// `h` itself is always installed, but its `fast` extra is requested on Linux before and on
/// Windows after, and uv records the extra's entries relative to where the extra is installed,
/// which the lock does not say: its entry of `x` without a marker can stand for `x==1` on Linux
/// before and `x==2` on Windows after, so it proves no move.
#[test]
fn an_entry_of_a_packages_extra_proves_no_move() -> eyre::Result<()> {
    let packages = |platform: &str, x: &str| {
        formatdoc! {r#"
            [[package]]
            name = "app"
            version = "0.1.0"
            source = {{ virtual = "." }}
            dependencies = [
                {{ name = "h" }},
                {{ name = "h", extra = ["fast"], marker = "sys_platform == '{platform}'" }},
            ]

            [[package]]
            name = "h"
            version = "1.0"
            source = {{ registry = "https://pypi.org/simple" }}

            [package.optional-dependencies]
            fast = [{{ name = "x" }}]

            [[package]]
            name = "x"
            version = "{x}"
            source = {{ registry = "https://pypi.org/simple" }}
        "#}
    };

    let comparison = compare_texts(
        &lock_text(">=3.10", &packages("linux", "1.0")),
        &lock_text(">=3.10", &packages("win32", "2.0")),
    )?;

    assert_eq!(comparison.moves, []);
    assert_eq!(releases(&comparison), ["-x 1.0 pypi", "+x 2.0 pypi"]);
    Ok(())
}

/// The member's `cpu` and `gpu` extras conflict, and the only path to `h` moves from `cpu` to
/// `gpu`. uv leaves out a conflict marker that every path to an entry implies, so `h`'s entry of
/// `x` carries none in either lock although it binds `x==1` for `cpu` and `x==2` for `gpu`: a
/// path through a member's extra makes no package unconditional. The paths into a member's extra
/// can differ in the same way, so `gpu`'s own entry of `y` proves no move either, and no move
/// ends at any release of `x` or `y`.
#[test]
fn a_path_through_a_conflicting_extra_proves_no_move() -> eyre::Result<()> {
    let lock = |cpu: &str, gpu: &str, x: &str, y: &str| {
        formatdoc! {r#"
            version = 1
            revision = 3
            requires-python = ">=3.10"
            conflicts = [[
                {{ package = "app", extra = "cpu" }},
                {{ package = "app", extra = "gpu" }},
            ]]

            [manifest]
            members = ["app"]

            [[package]]
            name = "app"
            version = "0.1.0"
            source = {{ editable = "." }}

            [package.optional-dependencies]
            cpu = [{cpu}]
            gpu = [{gpu}]

            [[package]]
            name = "h"
            version = "1.0"
            source = {{ registry = "https://pypi.org/simple" }}
            dependencies = [{{ name = "x" }}]

            [[package]]
            name = "x"
            version = "{x}"
            source = {{ registry = "https://pypi.org/simple" }}

            [[package]]
            name = "y"
            version = "{y}"
            source = {{ registry = "https://pypi.org/simple" }}
        "#}
    };
    let h = r#"{ name = "h" }"#;
    let y = r#"{ name = "y" }"#;

    let comparison = compare_texts(
        &lock(h, y, "1.0", "1.0"),
        &lock("", &format!("{h}, {y}"), "2.0", "2.0"),
    )?;

    assert_eq!(comparison.moves, []);
    assert_eq!(
        releases(&comparison),
        ["-x 1.0 pypi", "-y 1.0 pypi", "+x 2.0 pypi", "+y 2.0 pypi"]
    );
    Ok(())
}

/// A lock of nothing, as a lock captured absent reads, records no release, so every versioned
/// package of the other lock arrived: an index's labelled `pypi`, a git or URL source's by its kind
/// and host alone, whatever credential or path its URL carries, and a local one's not at all.
/// A versionless project directory is no release.
#[test]
fn every_versioned_package_of_a_created_lock_arrived() -> eyre::Result<()> {
    let created = UvLock::parse(&lock_text(
        ">=3.10",
        indoc::indoc! {r#"
            [[package]]
            name = "app"
            version = "0.1.0"
            source = { virtual = "." }

            [[package]]
            name = "dynamic"
            source = { directory = "vendor/dynamic" }

            [[package]]
            name = "fork"
            version = "1.0.0"
            source = { git = "https://user:TOKEN@git.example.com/org/fork?rev=main#0123abcd" }

            [[package]]
            name = "wheel"
            version = "2.0.0"
            source = { url = "https://files.example.com/TOKEN/wheel-2.0.0.tar.gz" }

            [[package]]
            name = "x"
            version = "1.0"
            source = { registry = "https://pypi.org/simple" }
        "#},
    ))?;

    let comparison = compare(&UvLock::default(), &created)?;

    assert_eq!(comparison.moves, []);
    assert_eq!(
        releases(&comparison),
        [
            "+app 0.1.0 -",
            "+fork 1.0.0 git:git.example.com",
            "+wheel 2.0.0 url:files.example.com",
            "+x 1.0 pypi"
        ]
    );
    let deleted = compare(&created, &UvLock::default())?;
    assert_eq!(deleted.arrived, []);
    assert_eq!(deleted.departed.len(), 4);
    Ok(())
}

/// A version uv respells under PEP 440 equality is the same release, so it neither left nor
/// arrived.
#[test]
fn a_respelled_version_is_the_same_release() -> eyre::Result<()> {
    let x = |version: &str| {
        lock_text(
            ">=3.10",
            &formatdoc! {r#"
                [[package]]
                name = "x"
                version = "{version}"
                source = {{ registry = "https://pypi.org/simple" }}
            "#},
        )
    };

    let comparison = compare_texts(&x("1.0"), &x("1.0.0"))?;

    assert_eq!(releases(&comparison), Vec::<String>::new());
    Ok(())
}
