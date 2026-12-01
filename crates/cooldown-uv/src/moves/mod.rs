//! The comparison of two images of a `uv.lock`: the moves each proven by a requirement both images
//! hold, and whether a release changed in a way no proven move accounts for.
//!
//! A requirement is one dependency entry of a holder: a workspace member, by its
//! workspace-relative path, or another locked package, by its full identity and the forks it was
//! locked in.
//! Within its holder, the entry is identified by the section it is listed under, the dependency's
//! name, the extras it requests and the marker uv recorded, so the entries of one dependency in two
//! forks stay two requirements.
//! A move is claimed only where one requirement binds a registry release in the earlier lock and
//! another release of the same package from the same index in the later one.
//! Pairing departing releases with arriving ones by name, version or count would invent moves
//! between unrelated forks.

use crate::lock::{Dep, Package, Source, UvLock};
use crate::pypi::PYPI;
use crate::tool::UV_ID;
use crate::version;
use cooldown_core::{LockComparison, LockMove, MemberRef, PackageId, UpdateKind, Version};
use std::cmp::Ordering;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

/// The record holding one requirement of a uv lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Holder<'lock> {
    /// A workspace member, by its workspace-relative path, `.` for the root.
    Member(&'lock str),
    /// A locked package that is no workspace member, by its full identity and the forks it was
    /// locked in, so a holder whose version, source or fork changed is another holder.
    Package {
        name: &'lock str,
        version: Option<&'lock str>,
        source: Option<&'lock Source>,
        forks: &'lock [String],
    },
}

/// The section of its holder a requirement is listed under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Section<'lock> {
    /// `dependencies`.
    Runtime,
    /// `optional-dependencies`, under the extra it names.
    Extra(&'lock str),
    /// `dev-dependencies`, under the dependency group it names.
    Group(&'lock str),
}

/// One requirement of a uv lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Requirement<'lock> {
    holder: Holder<'lock>,
    section: Section<'lock>,
    /// The dependency's name.
    name: &'lock str,
    /// The extras of the dependency the entry requests.
    extras: &'lock [String],
    /// The marker uv recorded for the entry.
    marker: Option<&'lock str>,
}

/// The package one requirement binds, and the workspace member holding the requirement.
struct Bound<'lock> {
    target: &'lock Package,
    member: Option<MemberRef>,
}

/// A registry release a lock records: a package, the index serving it, and its version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Release<'lock> {
    name: &'lock str,
    index: &'lock str,
    version: &'lock str,
}

impl<'lock> Release<'lock> {
    /// The registry release `package` is, or `None` for a package from another source.
    fn of(package: &'lock Package) -> Option<Self> {
        Some(Release {
            name: &package.name,
            index: package.source.as_ref()?.registry.as_deref()?,
            version: package.version.as_deref()?,
        })
    }
}

/// The requirements of one uv lock and the registry releases it records.
struct Image<'lock> {
    /// Each requirement that occurs once, of a holder whose identity occurs once, whose entry
    /// names exactly one locked package.
    bound: BTreeMap<Requirement<'lock>, Bound<'lock>>,
    /// Every registry release the lock records.
    releases: BTreeSet<Release<'lock>>,
}

impl<'lock> Image<'lock> {
    /// Reads the requirements of `lock` and the releases it records.
    fn read(lock: &'lock UvLock) -> Self {
        let mut by_name: BTreeMap<&str, Vec<&Package>> = BTreeMap::new();
        let mut occurrences: BTreeMap<Holder<'_>, usize> = BTreeMap::new();
        for package in &lock.packages {
            by_name
                .entry(package.name.as_str())
                .or_default()
                .push(package);
            *occurrences.entry(holder(lock, package)).or_default() += 1;
        }

        // The package each requirement binds, `None` for one listed twice or naming no single
        // package
        let mut listed: BTreeMap<Requirement<'lock>, Option<Bound<'lock>>> = BTreeMap::new();
        for package in &lock.packages {
            let holder = holder(lock, package);
            // Two packages of one identity hold requirements no image can tell apart.
            if occurrences.get(&holder) != Some(&1) {
                continue;
            }
            let member = member_path(lock, package).map(|path| MemberRef {
                name: package.name.clone(),
                path: path.to_owned(),
            });
            for (section, dep) in sections(package) {
                let requirement = Requirement {
                    holder,
                    section,
                    name: &dep.name,
                    extras: &dep.extra,
                    marker: dep.marker.as_deref(),
                };
                let bound = resolve(&by_name, dep).map(|target| Bound {
                    target,
                    member: member.clone(),
                });
                match listed.entry(requirement) {
                    Entry::Vacant(entry) => {
                        entry.insert(bound);
                    }
                    Entry::Occupied(mut entry) => {
                        entry.insert(None);
                    }
                }
            }
        }
        Image {
            bound: listed
                .into_iter()
                .filter_map(|(requirement, bound)| Some((requirement, bound?)))
                .collect(),
            releases: lock.packages.iter().filter_map(Release::of).collect(),
        }
    }
}

/// The holder of the requirements `package` lists in `lock`.
fn holder<'lock>(lock: &UvLock, package: &'lock Package) -> Holder<'lock> {
    member_path(lock, package).map_or_else(
        || Holder::Package {
            name: &package.name,
            version: package.version.as_deref(),
            source: package.source.as_ref(),
            forks: &package.resolution_markers,
        },
        Holder::Member,
    )
}

/// The workspace-relative path of `package` when it is a workspace member of `lock`, `.` for the
/// root.
///
/// A member is a package `[manifest] members` names, or the root project, which the lock of a
/// single project names nowhere else; a package at a local path is no member by that alone.
fn member_path<'lock>(lock: &UvLock, package: &'lock Package) -> Option<&'lock str> {
    let source = package.source.as_ref()?;
    let path = source.r#virtual.as_deref().or(source.editable.as_deref())?;
    if path.is_empty() || path == "." {
        return Some(".");
    }
    lock.members.contains(&package.name).then_some(path)
}

/// Every dependency entry of `package`, each with the section it is listed under.
fn sections(package: &Package) -> impl Iterator<Item = (Section<'_>, &Dep)> {
    let runtime = package
        .dependencies
        .iter()
        .map(|dep| (Section::Runtime, dep));
    let extras = package
        .optional_dependencies
        .iter()
        .flat_map(|(extra, deps)| {
            deps.iter()
                .map(move |dep| (Section::Extra(extra.as_str()), dep))
        });
    let groups = package.dev_dependencies.iter().flat_map(|(group, deps)| {
        deps.iter()
            .map(move |dep| (Section::Group(group.as_str()), dep))
    });
    runtime.chain(extras).chain(groups)
}

/// The one locked package the entry `dep` names, or `None` when no package or several match it.
///
/// An entry names its package's version and source only when the name alone is ambiguous, so an
/// entry naming neither binds the only package of its name.
fn resolve<'lock>(
    by_name: &BTreeMap<&str, Vec<&'lock Package>>,
    dep: &Dep,
) -> Option<&'lock Package> {
    let mut matching = by_name
        .get(dep.name.as_str())?
        .iter()
        .copied()
        .filter(|package| {
            dep.version
                .as_ref()
                .is_none_or(|version| package.version.as_ref() == Some(version))
                && dep
                    .source
                    .as_ref()
                    .is_none_or(|source| package.source.as_ref() == Some(source))
        });
    let (Some(package), None) = (matching.next(), matching.next()) else {
        return None;
    };
    Some(package)
}

/// The two releases a group of requirements moved between.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Endpoints<'lock> {
    from: Release<'lock>,
    to: Release<'lock>,
}

/// What one pair of endpoints is under PEP 440.
struct Step {
    kind: UpdateKind,
    downgrade: bool,
}

/// The step from `from` to `to` under PEP 440, or `None` when the two are equal or either is no
/// PEP 440 version.
fn step(from: &str, to: &str) -> Option<Step> {
    // The kind is `None` unless both versions parse.
    let kind = version::classify_kind(from, to)?;
    match version::compare(from, to) {
        Ordering::Equal => None,
        order => Some(Step {
            kind,
            downgrade: order == Ordering::Greater,
        }),
    }
}

/// Compares the uv lock `before` with the lock `after`, the moves sorted by package, index and
/// version text.
///
/// One move gathers every requirement both locks hold that bound one registry release before and
/// another release of the same package from the same index after, at versions PEP 440 orders
/// apart.
/// A move to another index or source is no version move, and neither is a rebind between two
/// releases both locks record.
/// A move names the workspace members among its requirements' holders, by their names in the
/// later lock.
///
/// The comparison is `unpaired` when, for some package from one index, a release left the lock
/// and another arrived, and one of them is no endpoint of a move: every holder binding it changed,
/// a fork split or merged so no requirement continues, or an entry named no single package.
pub(crate) fn compare(before: &UvLock, after: &UvLock) -> LockComparison {
    let earlier = Image::read(before);
    let later = Image::read(after);

    // Group the continuing requirements by the releases they moved between
    let mut grouped: BTreeMap<Endpoints<'_>, BTreeSet<MemberRef>> = BTreeMap::new();
    for (requirement, was) in &earlier.bound {
        let Some(now) = later.bound.get(requirement) else {
            continue;
        };
        let (Some(from), Some(to)) = (Release::of(was.target), Release::of(now.target)) else {
            continue;
        };
        let coexisting = later.releases.contains(&from) && earlier.releases.contains(&to);
        if from.index != to.index || from == to || coexisting {
            continue;
        }
        grouped
            .entry(Endpoints { from, to })
            .or_default()
            .extend(now.member.clone());
    }

    // Report rows label every index `pypi`, so a package two indexes serve shares a label
    let mut indexes: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for release in earlier.releases.iter().chain(&later.releases) {
        indexes
            .entry(release.name)
            .or_default()
            .insert(release.index);
    }

    let mut endpoints: BTreeSet<Release<'_>> = BTreeSet::new();
    let mut moves = Vec::new();
    for (Endpoints { from, to }, members) in grouped {
        let Some(Step { kind, downgrade }) = step(from.version, to.version) else {
            continue;
        };
        endpoints.extend([from, to]);
        moves.push(LockMove {
            package: PackageId::new(UV_ID, from.name.to_owned(), Some(PYPI.to_owned())),
            from: Version::new(from.version.to_owned()),
            to: Version::new(to.version.to_owned()),
            kind,
            downgrade,
            label_shared: indexes
                .get(from.name)
                .is_some_and(|indexes| indexes.len() > 1),
            members: members.into_iter().collect(),
        });
    }

    // Whether any package moved in a way the moves do not account for
    let departed: Vec<&Release<'_>> = earlier.releases.difference(&later.releases).collect();
    let arrived: Vec<&Release<'_>> = later.releases.difference(&earlier.releases).collect();
    let same_package = |a: &Release<'_>, b: &Release<'_>| a.name == b.name && a.index == b.index;
    let replaced = |release: &Release<'_>| {
        departed.iter().any(|left| same_package(left, release))
            && arrived.iter().any(|came| same_package(came, release))
    };
    let unpaired = departed
        .iter()
        .chain(&arrived)
        .any(|release| replaced(release) && !endpoints.contains(*release));
    LockComparison { moves, unpaired }
}

#[cfg(test)]
mod tests;
