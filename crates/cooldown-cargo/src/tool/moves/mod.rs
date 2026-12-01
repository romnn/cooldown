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
use crate::edges::{LockEdgeView, UnforcedChange, multiset_difference, unforced_changes};
use crate::lockfile::{CargoLock, EntryIndex, LockPackage, LockPackageId};
use crate::version;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{GeneratedMembers, LockComparison, LockMove, MemberRef, PackageId, Version};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use toml_edit::DocumentMut;

/// One image of a `Cargo.lock` and of the manifests captured beside it, keyed by their
/// project-relative paths.
pub(crate) struct LockState<'image> {
    pub(crate) lock: &'image CargoLock,
    pub(crate) manifests: &'image BTreeMap<Utf8PathBuf, DocumentMut>,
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

/// The block one requirement binds in one image, the block holding the requirement, and the
/// authored member whose declaration it is.
struct Bound {
    target: LockPackageId,
    dependent: LockPackageId,
    member: Option<MemberRef>,
}

/// The comparison of the lock `before` with the lock `after`, its moves sorted by package,
/// registry and source version.
///
/// One move gathers every requirement whose binding went from exactly one block to exactly
/// another of the same crate.
/// Only a move within one registry source between two versions of different precedence is
/// representable as a version row; a move to another source or a git revision is left out.
/// So is a rebind between two blocks both locks hold, which the edge audit reports.
pub(crate) fn compare(
    before: &LockState<'_>,
    after: &LockState<'_>,
    generated: &GeneratedMembers,
) -> LockComparison {
    let before_bound = requirements(before, after, generated);
    let after_bound = requirements(after, before, generated);
    let mut rebound: BTreeMap<(&LockPackageId, &LockPackageId), BTreeSet<MemberRef>> =
        BTreeMap::new();
    for (requirement, from) in &before_bound {
        if let Some(to) = after_bound.get(requirement)
            && from.target != to.target
        {
            rebound
                .entry((&from.target, &to.target))
                .or_default()
                .extend(to.member.clone());
        }
    }
    let blocks = |lock: &CargoLock| -> HashSet<LockPackageId> {
        lock.package.iter().filter_map(LockPackage::id).collect()
    };
    let (before_blocks, after_blocks) = (blocks(before.lock), blocks(after.lock));
    let label_sources = label_sources(before.lock, after.lock);
    let mut paired: HashSet<&LockPackageId> = HashSet::new();
    let mut moves: Vec<LockMove> = Vec::new();
    for ((from, to), members) in rebound {
        // A rebind between two blocks both locks hold is the edge audit's, never a version row:
        // the exact complement of the observation in `edges::binding_changes`.
        if after_blocks.contains(from) && before_blocks.contains(to) {
            continue;
        }
        let Some(version_row) = version_move(from, to, members, &label_sources) else {
            continue;
        };
        paired.extend([from, to]);
        moves.push(version_row);
    }
    moves.sort_by(|a, b| {
        a.package
            .name
            .cmp(&b.package.name)
            .then_with(|| a.package.registry.cmp(&b.package.registry))
            .then_with(|| version::compare(a.from.as_str(), b.from.as_str()))
            .then_with(|| version::compare(a.to.as_str(), b.to.as_str()))
    });
    // Entries of one dependent that moved in a way the lock alone cannot pair can hide a version
    // move, unless every block they bind stays in both locks, which moves only bindings the edge
    // audit reports, or the dependent's declarations account for every entry that moved.
    let (before_view, after_view) = (
        LockEdgeView::from_lock(before.lock),
        LockEdgeView::from_lock(after.lock),
    );
    LockComparison {
        unpaired: has_unpaired_change(before.lock, after.lock, &paired)
            || unforced_changes(&before_view, &after_view)
                .iter()
                .any(|change| {
                    !change.coexists(&before_view, &after_view)
                        && !explained(change, &before_bound, &after_bound)
                }),
        moves,
        locked: registry_versions(after.lock),
    }
}

/// Every version `lock` holds of each crate in a registry source, the crate labeled as a move
/// labels it.
fn registry_versions(lock: &CargoLock) -> HashMap<PackageId, HashSet<Version>> {
    let mut locked: HashMap<PackageId, HashSet<Version>> = HashMap::new();
    for package in &lock.package {
        let (Some(source), Some(version)) = (package.source.as_deref(), &package.version) else {
            continue;
        };
        if !is_registry_source(source) {
            continue;
        }
        let label = cooldown_core::redact::source_label(source);
        locked
            .entry(PackageId::new(CARGO_ID, package.name.clone(), Some(label)))
            .or_default()
            .insert(Version::new(version.clone()));
    }
    locked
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
) -> BTreeMap<Requirement, Bound> {
    let index = EntryIndex::new(state.lock);
    let mut occurrences: BTreeMap<LockPackageId, usize> = BTreeMap::new();
    for id in state.lock.package.iter().filter_map(LockPackage::id) {
        *occurrences.entry(id).or_default() += 1;
    }
    let mut bound = BTreeMap::new();
    for package in &state.lock.package {
        let Some(dependent) = package.id() else {
            continue;
        };
        if dependent.source().is_none() || occurrences.get(&dependent) != Some(&1) {
            continue;
        }
        for (name, targets) in index.entry_targets(package) {
            if let [target] = targets.as_slice() {
                let requirement = Requirement::Entry {
                    dependent: dependent.clone(),
                    name: name.to_owned(),
                };
                let bound_to = Bound {
                    target: target.clone(),
                    dependent: dependent.clone(),
                    member: None,
                };
                bound.insert(requirement, bound_to);
            }
        }
    }
    let manifests: BTreeMap<&Utf8Path, &DocumentMut> = state
        .manifests
        .iter()
        .filter(|(path, _)| other.manifests.contains_key(*path))
        .map(|(path, doc)| (path.as_path(), doc))
        .collect();
    let workspace = state.manifests.get(Utf8Path::new("Cargo.toml"));
    bound.extend(declared::declared_bindings(
        state.lock, &index, &manifests, workspace, generated,
    ));
    bound
}

/// Whether a crate in one registry source lost a version and gained another that the paired
/// moves, whose endpoint blocks `paired` holds, do not account for.
fn has_unpaired_change(
    before: &CargoLock,
    after: &CargoLock,
    paired: &HashSet<&LockPackageId>,
) -> bool {
    let registry_blocks = |lock: &CargoLock| -> HashSet<LockPackageId> {
        lock.package
            .iter()
            .filter(|package| package.source.as_deref().is_some_and(is_registry_source))
            .filter_map(LockPackage::id)
            .collect()
    };
    let (before_blocks, after_blocks) = (registry_blocks(before), registry_blocks(after));
    let departed: Vec<&LockPackageId> = before_blocks.difference(&after_blocks).collect();
    let arrived: Vec<&LockPackageId> = after_blocks.difference(&before_blocks).collect();
    let same_crate =
        |a: &LockPackageId, b: &LockPackageId| a.name == b.name && a.source() == b.source();
    departed.iter().any(|left| {
        let replacements: Vec<&&LockPackageId> = arrived
            .iter()
            .filter(|came| same_crate(left, came))
            .collect();
        !replacements.is_empty()
            && (!paired.contains(*left) || replacements.iter().any(|came| !paired.contains(**came)))
    })
}

/// Whether the requirements both images identify account for `change`, entries of one dependent
/// that moved in a way no matching of the entries alone pairs, as a member's declarations can:
/// the entries no continuing requirement of the dependent binds are the same in both images, so
/// every entry that moved is a requirement's, and the requirements pair it.
fn explained(
    change: &UnforcedChange,
    before: &BTreeMap<Requirement, Bound>,
    after: &BTreeMap<Requirement, Bound>,
) -> bool {
    let unbound = |entries: &[Option<LockPackageId>],
                   image: &BTreeMap<Requirement, Bound>,
                   other: &BTreeMap<Requirement, Bound>| {
        let bound: Vec<Option<LockPackageId>> = image
            .iter()
            .filter(|(requirement, bound)| {
                other.contains_key(*requirement)
                    && bound.dependent == change.dependent
                    && bound.target.name == change.dependency
            })
            .map(|(_, bound)| Some(bound.target.clone()))
            .collect();
        multiset_difference(entries, &bound)
    };
    let (left, right) = (
        unbound(&change.before, before, after),
        unbound(&change.after, after, before),
    );
    multiset_difference(&left, &right).is_empty() && multiset_difference(&right, &left).is_empty()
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
