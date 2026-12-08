use super::super::room::{Admission, Blocked, Immovable, Node, NodeKey, Proposals, Room, propose};
use super::{dep, hold_edge, rel};
use cooldown_core::{CoreError, Dependency, GraphHoldKind, PackageId, Release, Version};
use std::collections::HashMap;

/// Which releases of a requirer admit a version of its dependency, keyed by the requirer, the
/// dependency and the version; a missing key admits nowhere.
#[derive(Default)]
struct Requirements(HashMap<(String, String, String), Vec<Version>>);

impl Requirements {
    fn admit(mut self, requirer: &str, dependency: &str, version: &str, releases: &[&str]) -> Self {
        self.0.insert(
            (requirer.into(), dependency.into(), version.into()),
            releases
                .iter()
                .map(|release| Version::new(*release))
                .collect(),
        );
        self
    }
}

impl Admission for Requirements {
    fn admitting(
        &self,
        requirer: &PackageId,
        dependency: &PackageId,
        version: &Version,
    ) -> impl Future<Output = Result<Option<Vec<Version>>, CoreError>> {
        let key = (
            requirer.name.clone(),
            dependency.name.clone(),
            version.to_string(),
        );
        std::future::ready(Ok(Some(self.0.get(&key).cloned().unwrap_or_default())))
    }
}

/// A tool that cannot tell which releases admit a version.
struct Unknowable;

impl Admission for Unknowable {
    fn admitting(
        &self,
        _: &PackageId,
        _: &PackageId,
        _: &Version,
    ) -> impl Future<Output = Result<Option<Vec<Version>>, CoreError>> {
        std::future::ready(Ok(None))
    }
}

/// A package of the graph: its locked version, its releases oldest first (each older one a
/// candidate), and the floors its requirers put under it as `(requirer, version, bound)`.
struct Package {
    dep: Dependency,
    releases: Vec<Release>,
}

fn package(name: &str, releases: &[&str], locked: &str, floors: &[(&str, &str, &str)]) -> Package {
    let mut dep = dep(name, locked);
    dep.hold_edges = floors
        .iter()
        .map(|(requirer, version, bound)| hold_edge(requirer, version, bound, GraphHoldKind::Floor))
        .collect();
    let releases = releases
        .iter()
        .zip(1u8..)
        .map(|(version, order)| rel(version, order))
        .collect();
    Package { dep, releases }
}

fn graph<'a>(
    packages: &'a [Package],
    immovable: &[(&str, Immovable)],
) -> HashMap<NodeKey, Node<'a>> {
    packages
        .iter()
        .map(|Package { dep, releases }| {
            let locked = releases
                .iter()
                .position(|release| release.version == dep.current)
                .unwrap_or(releases.len());
            let candidates = releases[..locked]
                .iter()
                .rev()
                .map(|release| release.version.clone())
                .collect();
            let node = Node {
                dep,
                releases,
                candidates,
                immovable: immovable
                    .iter()
                    .find(|(name, _)| *name == dep.package.name)
                    .map(|(_, why)| *why),
            };
            ((dep.package.name.clone(), dep.current.clone()), node)
        })
        .collect()
}

fn key(name: &str, version: &str) -> NodeKey {
    (name.to_string(), Version::new(version))
}

fn sorted(room: Room) -> Vec<(String, String)> {
    let mut room: Vec<(String, String)> = room
        .into_iter()
        .map(|((name, _), to)| (name, to.to_string()))
        .collect();
    room.sort();
    room
}

fn rooms(proposals: Proposals) -> Vec<Vec<(String, String)>> {
    match proposals {
        Proposals::Rooms(rooms) => rooms.into_iter().map(sorted).collect(),
        other => panic!("expected rooms, got {other:?}"),
    }
}

/// `pin-project-lite` 0.2.19 held by `tracing` 0.1.44's `^0.2.9`, whose 0.1.35 admits the matured
/// 0.2.6 (#301).
fn tracing_holds_the_leaf() -> Vec<Package> {
    vec![
        package(
            "pin-project-lite",
            &["0.2.5", "0.2.6", "0.2.19"],
            "0.2.19",
            &[("tracing", "0.1.44", "0.2.9")],
        ),
        package(
            "tracing",
            &["0.1.34", "0.1.35", "0.1.36", "0.1.44"],
            "0.1.44",
            &[],
        ),
    ]
}

fn tracing_admits_the_old_leaf() -> Requirements {
    Requirements::default()
        .admit(
            "tracing",
            "pin-project-lite",
            "0.2.6",
            &["0.1.34", "0.1.35"],
        )
        .admit(
            "tracing",
            "pin-project-lite",
            "0.2.5",
            &["0.1.34", "0.1.35"],
        )
}

fn proposals(packages: &[Package], admission: &impl Admission, limit: usize) -> Proposals {
    let graph = graph(packages, &[]);
    futures::executor::block_on(propose(
        &key("pin-project-lite", "0.2.19"),
        &graph,
        admission,
        limit,
    ))
    .expect("the lookups succeed")
}

/// The requirer moves to its newest release that admits the leaf's newest matured release, one
/// room per leaf version, newest first.
#[test]
fn a_room_moves_the_requirer_to_its_newest_release_that_admits_the_leaf() {
    let packages = tracing_holds_the_leaf();

    let proposed = rooms(proposals(&packages, &tracing_admits_the_old_leaf(), 3));

    let room = |leaf: &str| {
        vec![
            ("pin-project-lite".to_string(), leaf.to_string()),
            ("tracing".to_string(), "0.1.35".to_string()),
        ]
    };
    assert_eq!(proposed, [room("0.2.6"), room("0.2.5")]);
}

/// A moved requirer that is held in turn moves its own requirer, up the graph.
#[test]
fn a_room_walks_up_to_the_requirer_of_a_moved_requirer() {
    let mut packages = tracing_holds_the_leaf();
    packages[1].dep.hold_edges = vec![hold_edge(
        "tracing-subscriber",
        "0.3.22",
        "0.1.43",
        GraphHoldKind::Floor,
    )];
    packages.push(package(
        "tracing-subscriber",
        &["0.3.18", "0.3.19", "0.3.22"],
        "0.3.22",
        &[],
    ));
    let admission = tracing_admits_the_old_leaf().admit(
        "tracing-subscriber",
        "tracing",
        "0.1.35",
        &["0.3.17", "0.3.18"],
    );

    let proposed = rooms(proposals(&packages, &admission, 1));

    assert_eq!(
        proposed,
        [vec![
            ("pin-project-lite".to_string(), "0.2.6".to_string()),
            ("tracing".to_string(), "0.1.35".to_string()),
            ("tracing-subscriber".to_string(), "0.3.18".to_string()),
        ]]
    );
}

/// A requirer of two moved packages moves to a release that admits both: `tokio-util` holds the
/// leaf and `tokio`, which moves for the leaf too.
#[test]
fn a_shared_requirer_admits_every_moved_package_it_requires() {
    let packages = vec![
        package(
            "pin-project-lite",
            &["0.2.6", "0.2.19"],
            "0.2.19",
            &[
                ("tokio", "1.48.0", "0.2.11"),
                ("tokio-util", "0.7.20", "0.2.11"),
            ],
        ),
        package(
            "tokio",
            &["1.28.2", "1.29.0", "1.48.0"],
            "1.48.0",
            &[("tokio-util", "0.7.20", "1.44.0")],
        ),
        package("tokio-util", &["0.7.8", "0.7.9", "0.7.20"], "0.7.20", &[]),
    ];
    let admission = Requirements::default()
        .admit("tokio", "pin-project-lite", "0.2.6", &["1.28.2"])
        .admit(
            "tokio-util",
            "pin-project-lite",
            "0.2.6",
            &["0.7.8", "0.7.9"],
        )
        .admit("tokio-util", "tokio", "1.28.2", &["0.7.8"]);

    let proposed = rooms(proposals(&packages, &admission, 1));

    assert_eq!(
        proposed,
        [vec![
            ("pin-project-lite".to_string(), "0.2.6".to_string()),
            ("tokio".to_string(), "1.28.2".to_string()),
            ("tokio-util".to_string(), "0.7.8".to_string()),
        ]]
    );
}

/// When no matured requirer release admits the leaf's newest matured release, the next older leaf
/// release gets its room.
#[test]
fn a_leaf_version_no_requirer_admits_falls_back_to_the_next() {
    let packages = tracing_holds_the_leaf();
    let admission =
        Requirements::default().admit("tracing", "pin-project-lite", "0.2.5", &["0.1.35"]);

    let proposed = rooms(proposals(&packages, &admission, 3));

    assert_eq!(
        proposed,
        [vec![
            ("pin-project-lite".to_string(), "0.2.5".to_string()),
            ("tracing".to_string(), "0.1.35".to_string()),
        ]]
    );
}

/// When no leaf release gets a room, the search names the requirer it could not move for the
/// newest one.
#[test]
fn a_requirer_that_may_not_move_blocks_the_room() {
    let packages = tracing_holds_the_leaf();
    let pinned = graph(&packages, &[("tracing", Immovable::Pinned)]);
    let blocked = futures::executor::block_on(propose(
        &key("pin-project-lite", "0.2.19"),
        &pinned,
        &tracing_admits_the_old_leaf(),
        3,
    ))
    .expect("the lookups succeed");
    assert_eq!(
        blocked,
        Proposals::Blocked(Blocked::Immovable(
            key("tracing", "0.1.44"),
            Immovable::Pinned
        ))
    );

    let out_of_scope = futures::executor::block_on(propose(
        &key("pin-project-lite", "0.2.19"),
        &graph(&packages[..1], &[]),
        &tracing_admits_the_old_leaf(),
        3,
    ))
    .expect("the lookups succeed");
    assert_eq!(
        out_of_scope,
        Proposals::Blocked(Blocked::OutOfScope(key("tracing", "0.1.44")))
    );

    let no_release = proposals(&packages, &Requirements::default(), 3);
    assert_eq!(
        no_release,
        Proposals::Blocked(Blocked::NoRelease(key("tracing", "0.1.44")))
    );
}

/// Without per-release requirements, or without an edge that holds the leaf, the search cannot
/// say what would make room.
#[test]
fn a_room_needs_requirements_and_a_holding_edge() {
    let packages = tracing_holds_the_leaf();
    assert_eq!(proposals(&packages, &Unknowable, 3), Proposals::Unknown);

    let mut unattributed = tracing_holds_the_leaf();
    unattributed[0].dep.hold_edges.clear();
    assert_eq!(
        proposals(&unattributed, &tracing_admits_the_old_leaf(), 3),
        Proposals::Unknown
    );
}

/// A requirer further up that may not move blocks only the held versions that need it moved, even
/// where it requires the held package too: an older held version whose requirer stays within what
/// that ancestor admits still gets its room.
#[test]
fn a_blocked_ancestor_leaves_older_held_versions_to_try() {
    let packages = vec![
        package(
            "c",
            &["1.1.0", "1.2.0", "1.3.0"],
            "1.3.0",
            &[("p", "2.3.0", "1.3.0"), ("a", "1.0.0", "1.1.0")],
        ),
        package(
            "p",
            &["2.1.0", "2.2.0", "2.3.0"],
            "2.3.0",
            &[("a", "1.0.0", "2.2.0")],
        ),
        package("a", &["1.0.0"], "1.0.0", &[]),
    ];
    let admission = Requirements::default()
        .admit("p", "c", "1.2.0", &["2.1.0"])
        .admit("p", "c", "1.1.0", &["2.1.0", "2.2.0"]);
    let graph = graph(&packages, &[("a", Immovable::Pinned)]);

    let proposed = futures::executor::block_on(propose(&key("c", "1.3.0"), &graph, &admission, 3))
        .expect("the lookups succeed");

    assert_eq!(
        rooms(proposed),
        [vec![
            ("c".to_string(), "1.1.0".to_string()),
            ("p".to_string(), "2.2.0".to_string()),
        ]]
    );
}
