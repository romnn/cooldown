//! The moves between two images of a `Cargo.lock`, each proven by a requirement both images
//! identify.
//!
//! A version row claims that a package moved from one version to another.
//! The lock records which block each dependent's entry binds, not which block of one lock
//! continues which block of the other, so a move is claimed only where one requirement binds a
//! block in the earlier lock and another block in the later one.
//! A requirement is a dependent's only entry of a crate name
//! ([`CargoLock::requirement_slots`]), or a workspace member's declaration in a manifest both
//! images captured ([`declared`]).
//! Pairing departures with arrivals by version line, rank or count would invent moves between
//! unrelated blocks, and chaining versions across steps would merge unrelated copies.

mod declared;

use crate::CARGO_ID;
use crate::lockfile::{CargoLock, EntryIndex, LockPackage, LockPackageId};
use crate::version;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{
    GeneratedMembers, LockBinding, LockComparison, LockMove, MemberRef, PackageId, RequirementId,
    Version,
};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use toml_edit::DocumentMut;

/// One image of a `Cargo.lock` and of the manifests captured beside it, keyed by their
/// project-relative paths.
pub(crate) struct LockState<'image> {
    pub(crate) lock: &'image CargoLock,
    pub(crate) manifests: &'image BTreeMap<Utf8PathBuf, DocumentMut>,
}

/// The block one requirement binds in one image, the block holding the requirement, and the
/// authored member whose declaration it is.
struct Bound {
    target: LockPackageId,
    dependent: LockPackageId,
    member: Option<MemberRef>,
}

/// What one image says about its requirements.
struct Requirements {
    /// The block each requirement the image identifies binds.
    bound: BTreeMap<RequirementId, Bound>,
    /// The blocks whose entries could select each block, identified requirements or not.
    holders: HashMap<LockPackageId, HashSet<LockPackageId>>,
}

/// The comparison of the lock `before` with the lock `after`, its moves sorted by package,
/// registry and source version.
///
/// One move gathers every requirement whose binding went from exactly one block to exactly
/// another of the same crate.
/// Only a move within one registry source between two versions of different precedence is
/// representable as a version row; a move to another source or a git revision is left out.
pub(crate) fn compare(
    before: &LockState<'_>,
    after: &LockState<'_>,
    generated: &GeneratedMembers,
) -> LockComparison {
    let Requirements {
        bound: before_bound,
        holders,
    } = requirements(before, after, generated);
    let after_bound = requirements(after, before, generated).bound;
    let mut origins: HashMap<&LockPackageId, Origin<'_>> = HashMap::new();
    for bound in before_bound.values() {
        let origin = origins.entry(&bound.target).or_default();
        origin.requirements += 1;
        origin.holders.insert(&bound.dependent);
    }
    let whole = |from: &LockPackageId, moved: usize| {
        origins.get(from).is_some_and(|origin| {
            origin.requirements == moved
                && holders.get(from).is_none_or(|holders| {
                    holders.iter().all(|holder| origin.holders.contains(holder))
                })
        })
    };
    let mut rebound: BTreeMap<(&LockPackageId, &LockPackageId), Vec<LockBinding>> = BTreeMap::new();
    for (requirement, from) in &before_bound {
        if let Some(to) = after_bound.get(requirement)
            && from.target != to.target
        {
            rebound
                .entry((&from.target, &to.target))
                .or_default()
                .push(LockBinding {
                    requirement: requirement.clone(),
                    member: to.member.clone(),
                });
        }
    }
    let label_sources = label_sources(before.lock, after.lock);
    let mut paired: HashSet<&LockPackageId> = HashSet::new();
    let mut moves: Vec<LockMove> = Vec::new();
    for ((from, to), bindings) in rebound {
        let whole = whole(from, bindings.len());
        let Some(version_row) = version_move(from, to, bindings, whole, &label_sources) else {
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
    LockComparison {
        unpaired: has_unpaired_change(before.lock, after.lock, &paired),
        moves,
    }
}

/// The identified requirements that bound one block in the earlier image.
#[derive(Default)]
struct Origin<'image> {
    requirements: usize,
    holders: HashSet<&'image LockPackageId>,
}

/// The version row `bindings` make of moving from the block `from` to the block `to`, or `None`
/// when the two are not two versions of one crate in one registry source.
///
/// The move is `whole` when every requirement that bound `from` moved with it: each block
/// whose entry selected `from` holds only identified requirements, and all of them are among
/// `bindings`.
fn version_move(
    from: &LockPackageId,
    to: &LockPackageId,
    mut bindings: Vec<LockBinding>,
    whole: bool,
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
    bindings.sort_by(|a, b| a.requirement.cmp(&b.requirement));
    Some(LockMove {
        package: PackageId::new(CARGO_ID, from.name.clone(), Some(label)),
        from: Version::new(from.version.clone()),
        to: Version::new(to.version.clone()),
        kind,
        downgrade: order == Ordering::Greater,
        whole,
        label_shared,
        bindings,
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
) -> Requirements {
    let index = EntryIndex::new(state.lock);
    let mut occurrences: HashMap<LockPackageId, usize> = HashMap::new();
    for id in state.lock.package.iter().filter_map(LockPackage::id) {
        *occurrences.entry(id).or_default() += 1;
    }
    let mut bound = BTreeMap::new();
    let mut holders: HashMap<LockPackageId, HashSet<LockPackageId>> = HashMap::new();
    for package in &state.lock.package {
        let Some(dependent) = package.id() else {
            continue;
        };
        // An ambiguous entry may hold any block it could select.
        for entry in &package.dependencies {
            for target in index.candidates(entry) {
                holders.entry(target).or_default().insert(dependent.clone());
            }
        }
        let targets = index.entry_targets(package);
        if dependent.source().is_none() || occurrences.get(&dependent) != Some(&1) {
            continue;
        }
        for (name, targets) in targets {
            if let [target] = targets.as_slice() {
                let requirement = RequirementId::lock_entry(
                    &dependent.name,
                    &dependent.version,
                    dependent.source(),
                    name,
                );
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
    Requirements { bound, holders }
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
    let (before, after) = (registry_blocks(before), registry_blocks(after));
    let departed: Vec<&LockPackageId> = before.difference(&after).collect();
    let arrived: Vec<&LockPackageId> = after.difference(&before).collect();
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
