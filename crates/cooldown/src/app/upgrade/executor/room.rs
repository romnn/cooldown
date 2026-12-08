//! The requirers `fix` moves down so a too-fresh dependency they hold can reach a matured release.
//!
//! The resolved graph's floor says what the *locked* requirers demand, not what their older
//! releases do. When it excludes every matured release of a too-fresh dependency, cooldown chooses
//! older requirer versions itself, each one its own policy admits, and walks up where a moved
//! requirer is held in turn. A requirer's locked requirement comes from its graph hold edge; an
//! older release's comes from the tool's per-release requirements. Those only propose and order:
//! the resolver accepts or refuses each whole room.

use cooldown_core::{
    CoreError, Dependency, GraphHoldEdge, GraphHoldKind, PackageId, Release, Version,
};
use std::collections::HashMap;

/// A package of the round's graph by name and locked version, as hold edges name it.
pub(super) type NodeKey = (String, Version);

/// A package of the round's graph the search may move.
pub(super) struct Node<'a> {
    pub(super) dep: &'a Dependency,
    pub(super) releases: &'a [Release],
    /// The older versions policy lets `fix` move the package to, newest first.
    pub(super) candidates: Vec<Version>,
    /// Why the package may not move, if it may not.
    pub(super) immovable: Option<Immovable>,
}

/// Why a requirer that has to move may not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Immovable {
    /// An exact pin, without `--downgrade-pinned`.
    Pinned,
    /// A transitive dependency `--transitive allow` leaves in place.
    TransitiveAllowed,
}

/// Why no room was found: the requirer the search could not move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Blocked {
    /// The requirer is not among the dependencies `fix` may move.
    OutOfScope(NodeKey),
    /// The requirer may not move.
    Immovable(NodeKey, Immovable),
    /// No older release the requirer may move to admits the versions below it.
    NoRelease(NodeKey),
}

/// The versions a room moves packages to, the held dependency's included.
pub(super) type Room = Vec<(NodeKey, Version)>;

/// What the search proposes for one held dependency.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Proposals {
    /// Rooms to try in order, the held dependency's newest version first.
    Rooms(Vec<Room>),
    /// No room, and why the search for the newest version stopped.
    Blocked(Blocked),
    /// The tool cannot tell which releases admit a version.
    Unknown,
}

/// Which releases of a requirer admit a version of one of its dependencies.
pub(super) trait Admission {
    /// The releases of `requirer` that admit `dependency` at `version`, or `None` when the tool
    /// cannot tell.
    async fn admitting(
        &self,
        requirer: &PackageId,
        dependency: &PackageId,
        version: &Version,
    ) -> Result<Option<Vec<Version>>, CoreError>;
}

/// Proposes up to `limit` rooms for the too-fresh `held` package, one per version it may move to,
/// newest first.
///
/// # Errors
///
/// Returns the admission lookup's error.
pub(super) async fn propose(
    held: &NodeKey,
    graph: &HashMap<NodeKey, Node<'_>>,
    admission: &impl Admission,
    limit: usize,
) -> Result<Proposals, CoreError> {
    let Some(node) = graph.get(held) else {
        return Ok(Proposals::Blocked(Blocked::OutOfScope(held.clone())));
    };
    let search = Search { graph, admission };
    let mut rooms = Vec::new();
    let mut first_blocked = None;
    for version in &node.candidates {
        if rooms.len() == limit {
            break;
        }
        match search.lower(held, version).await? {
            Walk::Unknown => return Ok(Proposals::Unknown),
            Walk::Room(room) => rooms.push(room),
            Walk::Blocked(blocked) => {
                // A requirer of the held package that cannot move excludes every older version of
                // it too; one further up may not hold an older version at all.
                let stop = match &blocked {
                    Blocked::OutOfScope(requirer) | Blocked::Immovable(requirer, _) => {
                        node.dep.hold_edges.iter().any(|edge| {
                            edge.requirer == requirer.0 && edge.requirer_version == requirer.1
                        })
                    }
                    Blocked::NoRelease(_) => false,
                };
                first_blocked.get_or_insert(blocked);
                if stop {
                    break;
                }
            }
        }
    }
    if !rooms.is_empty() {
        return Ok(Proposals::Rooms(rooms));
    }
    Ok(first_blocked.map_or(Proposals::Unknown, Proposals::Blocked))
}

/// Where one walk up the graph ended.
enum Walk {
    Room(Room),
    Blocked(Blocked),
    Unknown,
}

struct Search<'g, 'a, A> {
    graph: &'g HashMap<NodeKey, Node<'a>>,
    admission: &'g A,
}

impl<A: Admission> Search<'_, '_, A> {
    /// Moves `held` to `version`, then each requirer that excludes a moved package, up the graph.
    ///
    /// Every assignment moves a package strictly further down its finite candidates, so the walk
    /// ends.
    async fn lower(&self, held: &NodeKey, version: &Version) -> Result<Walk, CoreError> {
        let mut moved: HashMap<NodeKey, Version> = HashMap::from([(held.clone(), version.clone())]);
        let mut work = vec![held.clone()];
        while let Some(child) = work.pop() {
            let Some(child_node) = self.graph.get(&child) else {
                continue;
            };
            let Some(child_version) = moved.get(&child).cloned() else {
                continue;
            };
            for edge in &child_node.dep.hold_edges {
                let requirer: NodeKey = (edge.requirer.clone(), edge.requirer_version.clone());
                let node = self.graph.get(&requirer);
                let at = moved.get(&requirer);
                match self
                    .admits(edge, node, at, child_node, &child_version)
                    .await?
                {
                    Some(true) => continue,
                    Some(false) => {}
                    None => return Ok(Walk::Unknown),
                }
                let Some(node) = node else {
                    return Ok(Walk::Blocked(Blocked::OutOfScope(requirer)));
                };
                if let Some(why) = node.immovable {
                    return Ok(Walk::Blocked(Blocked::Immovable(requirer, why)));
                }
                match self.next_version(&requirer, node, &moved).await? {
                    Next::Version(next) => {
                        moved.insert(requirer.clone(), next);
                        work.push(requirer);
                    }
                    Next::None => return Ok(Walk::Blocked(Blocked::NoRelease(requirer))),
                    Next::Unknown => return Ok(Walk::Unknown),
                }
            }
        }
        // A walk that moves no requirer found no edge that holds the pin, so it cannot say what
        // does: an adapter that attributes no edges, or a requirement whose floor it cannot name.
        if moved.len() == 1 {
            return Ok(Walk::Unknown);
        }
        Ok(Walk::Room(moved.into_iter().collect()))
    }

    /// Whether the requirer behind `edge`, at `at` if it moved and locked otherwise, admits
    /// `child` at `version`, or `None` when the tool cannot tell.
    ///
    /// A locked requirement is judged by the edge's bound, and a moved one by the tool's
    /// requirements. A requirer outside the graph whose bound is not among the child's releases
    /// is taken to exclude it.
    async fn admits(
        &self,
        edge: &GraphHoldEdge,
        node: Option<&Node<'_>>,
        at: Option<&Version>,
        child: &Node<'_>,
        version: &Version,
    ) -> Result<Option<bool>, CoreError> {
        if at.is_none()
            && let Some(admits) = edge_admits(edge, child.releases, version)
        {
            return Ok(Some(admits));
        }
        let Some(node) = node else {
            return Ok(Some(false));
        };
        let at = at.unwrap_or(&edge.requirer_version);
        Ok(self
            .admission
            .admitting(&node.dep.package, &child.dep.package, version)
            .await?
            .map(|releases| releases.contains(at)))
    }

    /// The version `requirer` moves to, below where it stands: among its candidates that admit
    /// every moved package it requires, the newest its own requirers admit as they stand, which
    /// moves nothing further, or else the newest.
    async fn next_version(
        &self,
        requirer: &NodeKey,
        node: &Node<'_>,
        moved: &HashMap<NodeKey, Version>,
    ) -> Result<Next, CoreError> {
        let mut admitted = Vec::new();
        for (child, version) in moved {
            let Some(child_node) = self.graph.get(child) else {
                continue;
            };
            let held_by = child_node
                .dep
                .hold_edges
                .iter()
                .any(|edge| edge.requirer == requirer.0 && edge.requirer_version == requirer.1);
            if !held_by {
                continue;
            }
            let Some(releases) = self
                .admission
                .admitting(&node.dep.package, &child_node.dep.package, version)
                .await?
            else {
                return Ok(Next::Unknown);
            };
            admitted.push(releases);
        }
        let below = moved
            .get(requirer)
            .and_then(|at| node.candidates.iter().position(|candidate| candidate == at));
        let fitting: Vec<&Version> = node
            .candidates
            .iter()
            .skip(below.map_or(0, |at| at + 1))
            .filter(|candidate| admitted.iter().all(|releases| releases.contains(candidate)))
            .collect();
        for candidate in &fitting {
            match self.kept_by_requirers(node, candidate, moved).await? {
                Some(true) => return Ok(Next::Version((*candidate).clone())),
                Some(false) => {}
                None => return Ok(Next::Unknown),
            }
        }
        Ok(fitting
            .first()
            .map_or(Next::None, |candidate| Next::Version((*candidate).clone())))
    }

    /// Whether every requirer of `node` admits it at `version` where the requirer stands now, or
    /// `None` when the tool cannot tell.
    async fn kept_by_requirers(
        &self,
        node: &Node<'_>,
        version: &Version,
        moved: &HashMap<NodeKey, Version>,
    ) -> Result<Option<bool>, CoreError> {
        for edge in &node.dep.hold_edges {
            let holder: NodeKey = (edge.requirer.clone(), edge.requirer_version.clone());
            let kept = match (moved.get(&holder), self.graph.get(&holder)) {
                (Some(at), Some(holder)) => {
                    let Some(admitting) = self
                        .admission
                        .admitting(&holder.dep.package, &node.dep.package, version)
                        .await?
                    else {
                        return Ok(None);
                    };
                    admitting.contains(at)
                }
                _ => edge_admits(edge, node.releases, version).unwrap_or(false),
            };
            if !kept {
                return Ok(Some(false));
            }
        }
        Ok(Some(true))
    }
}

/// The version a requirer moves to.
enum Next {
    Version(Version),
    /// No candidate admits the moved packages it requires.
    None,
    /// The tool cannot tell.
    Unknown,
}

/// Whether the locked requirement behind `edge` admits `version`, judged by its bound among the
/// dependency's `releases`; `None` when the bound or the version is not among them.
fn edge_admits(edge: &GraphHoldEdge, releases: &[Release], version: &Version) -> Option<bool> {
    match edge.kind {
        GraphHoldKind::Ceiling => Some(edge.bound == *version),
        GraphHoldKind::Floor => {
            let order = |version: &Version| {
                releases
                    .iter()
                    .find(|release| release.version == *version)
                    .map(|release| &release.order)
            };
            Some(order(version)? >= order(&edge.bound)?)
        }
    }
}
