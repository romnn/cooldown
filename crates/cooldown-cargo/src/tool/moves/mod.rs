//! The moves between two images of a `Cargo.lock`, each proven by a requirement both images
//! identify.
//!
//! A version row claims that a package moved from one version to another.
//! The lock records which block each dependent's entry binds, not which block of one lock
//! continues which block of the other, so a move is claimed only where one requirement binds a
//! block in the earlier lock and another block in the later one.
//! A requirement is a sourced dependent's only entry of a crate name, or a workspace member's
//! declaration in a manifest both images captured ([`declared`]).
//! Pairing departures with arrivals by version line, rank or count would invent moves between
//! unrelated blocks, and chaining versions across steps would merge unrelated copies.

mod declared;

use crate::CARGO_ID;
use crate::lockfile::{CargoLock, EntryIndex, LockPackage, LockPackageId};
use crate::version;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{
    GeneratedMembers, LockComparison, LockMove, LockRelease, MemberRef, PackageId, Version,
};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use toml_edit::DocumentMut;

/// One image of a `Cargo.lock` and of the manifests captured beside it, keyed by their
/// project-relative paths.
pub(crate) struct LockState<'image> {
    pub(crate) lock: &'image CargoLock,
    pub(crate) manifests: BTreeMap<&'image Utf8Path, &'image DocumentMut>,
}

impl<'image> LockState<'image> {
    pub(super) fn new(
        lock: &'image CargoLock,
        docs: impl IntoIterator<Item = (&'image Utf8PathBuf, &'image DocumentMut)>,
    ) -> Self {
        Self {
            lock,
            manifests: docs
                .into_iter()
                .map(|(path, doc)| (path.as_path(), doc))
                .collect(),
        }
    }
}

/// One requirement as both images identify it: what holds it, and which of the holder's
/// requirements it is.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Requirement {
    /// A sourced dependent's only entry of a crate name, the dependent by its full identity.
    Entry {
        dependent: LockPackageId,
        name: String,
    },
    /// A workspace member's registry declaration, by its manifest, dependency table and key, and
    /// the package the key names, so a key renamed onto another package is another requirement.
    Declared {
        manifest: Utf8PathBuf,
        table: Vec<String>,
        key: String,
        package: String,
    },
}

/// The block one requirement binds in one image, and the authored member whose declaration it
/// is.
struct Bound {
    target: LockPackageId,
    member: Option<MemberRef>,
}

/// One version move and the two blocks it moved between.
struct Proven<'lock> {
    moved: LockMove,
    from: &'lock LockPackageId,
    to: &'lock LockPackageId,
}

pub(super) struct Rebindings {
    pub(super) moves: BTreeMap<(LockPackageId, LockPackageId), BTreeSet<MemberRef>>,
    /// An unidentified requirement might be a competing predecessor or successor.
    pub(super) unassigned: BTreeSet<String>,
}

/// All changes of binding proven by the same requirement. A split or
/// merger can prove several moves without identifying one predecessor.
pub(super) fn rebindings(
    before: &LockState<'_>,
    after: &LockState<'_>,
    generated: &GeneratedMembers,
) -> Rebindings {
    let mut unassigned = BTreeSet::new();
    let before_bound = requirements(before, after, generated, &mut unassigned);
    let after_bound = requirements(after, before, generated, &mut unassigned);
    let mut rebound: BTreeMap<(LockPackageId, LockPackageId), BTreeSet<MemberRef>> =
        BTreeMap::new();
    for (requirement, from) in &before_bound {
        if let Some(to) = after_bound.get(requirement)
            && from.target != to.target
        {
            rebound
                .entry((from.target.clone(), to.target.clone()))
                .or_default()
                .extend(to.member.clone());
        }
    }
    Rebindings {
        moves: rebound,
        unassigned,
    }
}

/// The comparison of the lock `before` with the lock `after`, its moves sorted by package,
/// registry and source version.
///
/// One move gathers every requirement whose binding went from exactly one block to exactly
/// another of the same crate.
/// Only a move within one registry source between two versions of different precedence is
/// representable as a version row; a move to another source or a git revision is left out.
/// So is a rebind between two blocks both locks hold, which the edge audit reports.
/// Every versioned block one lock holds and the other does not is a departed or arrived release,
/// a git or source-less block included, labelled by its source's kind and host alone.
pub(crate) fn compare(
    before: &LockState<'_>,
    after: &LockState<'_>,
    generated: &GeneratedMembers,
) -> LockComparison {
    let rebound = rebindings(before, after, generated).moves;
    let blocks = |lock: &CargoLock| -> BTreeSet<LockPackageId> {
        lock.package.iter().filter_map(LockPackage::id).collect()
    };
    let (before_blocks, after_blocks) = (blocks(before.lock), blocks(after.lock));
    let label_sources = label_sources(before.lock, after.lock);
    let mut proven: Vec<Proven<'_>> = Vec::new();
    for ((from, to), members) in &rebound {
        // A rebind between two blocks both locks hold is the edge audit's, never a version row:
        // the exact complement of Cargo's binding observation.
        if after_blocks.contains(from) && before_blocks.contains(to) {
            continue;
        }
        if let Some(moved) = version_move(from, to, members.clone(), &label_sources) {
            proven.push(Proven { moved, from, to });
        }
    }
    proven.sort_by(|a, b| {
        let (a, b) = (&a.moved, &b.moved);
        a.package
            .name
            .cmp(&b.package.name)
            .then_with(|| a.package.registry.cmp(&b.package.registry))
            .then_with(|| version::compare(a.from.as_str(), b.from.as_str()))
            .then_with(|| version::compare(a.to.as_str(), b.to.as_str()))
    });
    LockComparison {
        departed: releases(&before_blocks, &after_blocks, &proven, |proven| proven.from),
        arrived: releases(&after_blocks, &before_blocks, &proven, |proven| proven.to),
        moves: proven.into_iter().map(|proven| proven.moved).collect(),
    }
}

/// The blocks `blocks` holds and `other` does not, by their full identity, each with the indices
/// in `proven` of the moves whose `end` it is.
fn releases<'lock>(
    blocks: &BTreeSet<LockPackageId>,
    other: &BTreeSet<LockPackageId>,
    proven: &[Proven<'lock>],
    end: impl Fn(&Proven<'lock>) -> &'lock LockPackageId,
) -> Vec<LockRelease> {
    blocks
        .difference(other)
        .map(|block| LockRelease {
            moves: proven
                .iter()
                .enumerate()
                .filter(|(_, proven)| end(proven) == block)
                .map(|(index, _)| index)
                .collect(),
            package: PackageId::new(
                CARGO_ID,
                block.name.clone(),
                block.source().map(cooldown_core::redact::source_host_label),
            ),
            version: Version::new(block.version.clone()),
        })
        .collect()
}

/// The version row of moving the requirements of `members` from the block `from` to the block
/// `to`, or `None` when the two are not two versions of one crate in one registry source.
fn version_move(
    from: &LockPackageId,
    to: &LockPackageId,
    members: BTreeSet<MemberRef>,
    label_sources: &BTreeMap<(&str, String), BTreeSet<&str>>,
) -> Option<LockMove> {
    let source = from.source().filter(|source| is_registry_source(source))?;
    if from.name != to.name || to.source() != Some(source) {
        return None;
    }
    let order = version::parse(&from.version)?.cmp_precedence(&version::parse(&to.version)?);
    if order == Ordering::Equal {
        return None;
    }
    let kind = version::classify_kind(&from.version, &to.version)?;
    let label = cooldown_core::redact::source_label(source);
    let label_shared = label_sources
        .get(&(from.name.as_str(), label.clone()))
        .is_some_and(|sources| sources.len() > 1);
    Some(LockMove {
        package: PackageId::new(CARGO_ID, from.name.clone(), Some(label)),
        from: Version::new(from.version.clone()),
        to: Version::new(to.version.clone()),
        kind,
        downgrade: order == Ordering::Greater,
        label_shared,
        members: members.into_iter().collect(),
    })
}

/// The block every requirement `state` identifies binds.
///
/// A requirement is a sourced dependent's only entry of a crate name, the dependent being a block
/// whose identity occurs once, or a workspace member's declaration in a manifest `state` and
/// `other`, the image it is compared with, both captured ([`declared`]).
/// A path or workspace block's entries alone identify nothing: its name and version do not say
/// which directory it is, so only its manifest does.
fn requirements(
    state: &LockState<'_>,
    other: &LockState<'_>,
    generated: &GeneratedMembers,
    unassigned: &mut BTreeSet<String>,
) -> BTreeMap<Requirement, Bound> {
    let index = EntryIndex::new(state.lock);
    let mut occurrences: BTreeMap<LockPackageId, usize> = BTreeMap::new();
    for id in state.lock.package.iter().filter_map(LockPackage::id) {
        *occurrences.entry(id).or_default() += 1;
    }
    let mut bound = BTreeMap::new();
    let manifests = state
        .manifests
        .iter()
        .filter(|(path, _)| other.manifests.contains_key(*path))
        .map(|(&path, &doc)| (path, doc))
        .collect();
    let workspace = state.manifests.get(Utf8Path::new("Cargo.toml")).copied();
    let mut assigned: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for (member, requirement, binding) in declared::declared_bindings(
        state.lock, &index, &manifests, workspace, generated, unassigned,
    ) {
        assigned
            .entry(member)
            .or_default()
            .insert(binding.target.clone());
        bound.insert(requirement, binding);
    }
    for package in &state.lock.package {
        let dependent = package.id().filter(|id| occurrences.get(id) == Some(&1));
        for (name, targets) in index.entry_targets(package) {
            match (&dependent, targets.as_slice()) {
                (Some(id), [target]) if id.source().is_some() => {
                    let requirement = Requirement::Entry {
                        dependent: id.clone(),
                        name: name.to_owned(),
                    };
                    bound.insert(
                        requirement,
                        Bound {
                            target: target.clone(),
                            member: None,
                        },
                    );
                }
                (Some(id), [_, ..])
                    if id.source().is_none()
                        && assigned.get(package.name.as_str()).is_some_and(|known| {
                            targets.iter().all(|target| known.contains(target))
                        }) => {}
                _ => {
                    unassigned.insert(name.to_owned());
                }
            }
        }
    }
    bound
}

/// Whether a lock `source` is a registry, whose blocks carry a version Cargo orders.
fn is_registry_source(source: &str) -> bool {
    source.starts_with("registry+") || source.starts_with("sparse+")
}

/// The registry sources each `(name, label)` names in either lock.
///
/// Two indexes on one host share a label, so a label alone cannot say which of them a report row
/// means.
fn label_sources<'lock>(
    before: &'lock CargoLock,
    after: &'lock CargoLock,
) -> BTreeMap<(&'lock str, String), BTreeSet<&'lock str>> {
    let mut sources: BTreeMap<(&str, String), BTreeSet<&str>> = BTreeMap::new();
    for package in before.package.iter().chain(&after.package) {
        let Some(source) = package
            .source
            .as_deref()
            .filter(|source| is_registry_source(source))
        else {
            continue;
        };
        let label = cooldown_core::redact::source_label(source);
        sources
            .entry((package.name.as_str(), label))
            .or_default()
            .insert(source);
    }
    sources
}

#[cfg(test)]
mod tests;
