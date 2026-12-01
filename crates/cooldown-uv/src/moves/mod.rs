//! The comparison of two images of a `uv.lock`: the moves each proven by a requirement both images
//! hold, and whether any locked package changed without such a move to account for it.
//!
//! A requirement is one dependency entry of a holder: a workspace member, by its
//! workspace-relative path, or another locked package, by its full identity and the forks it was
//! locked in.
//! Within its holder, the entry is identified by the section it is listed under, the dependency's
//! name, the extras it requests and the marker uv recorded.
//! A move is claimed only where one requirement both images hold binds a registry release in the
//! earlier lock and another release of the same package from the same index in the later one.
//!
//! uv records every marker relative to the lock's resolution context, so under another context no
//! requirement continues.
//! uv 0.11.25 and later also record an entry's marker relative to where its holder's base,
//! extra or group can be installed, which the lock does not say.
//! `uv lock` requests every member with all its extras and groups, so a member's entries hold
//! everywhere; a package's base entries continue only where a chain of runtime entries without a
//! marker reaches the package from a member's own runtime entries in both images, and its extra
//! and group entries never do.
//! Under declared `conflicts`, uv also drops a conflict predicate that every path into the
//! entry's holder implies, and the paths into a member's extra can differ between images, so
//! there a member's extra and group entries prove no move either.
//!
//! The comparison fails closed: it is unpaired whenever a locked package appeared or
//! disappeared, by its version, source or archive, without being an end of a move.

use crate::lock::{Dep, Package, Source, UvLock};
use crate::pypi::PYPI;
use crate::tool::UV_ID;
use crate::version;
use cooldown_core::{
    CoreError, LockComparison, LockMove, MemberRef, PackageId, Result, UpdateKind, Version,
};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// A locked package as either image names it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Sourced<'lock> {
    name: &'lock str,
    version: Option<&'lock str>,
    source: Option<&'lock Source>,
    /// The content hashes of an archive at a fixed local path or URL, which can be rebuilt under
    /// the same path and version; empty for other sources, whose version or commit names their
    /// content.
    archives: Vec<&'lock str>,
}

impl<'lock> Sourced<'lock> {
    fn of(package: &'lock Package) -> Self {
        let source = package.source.as_ref();
        let archives = if source.is_some_and(|source| source.path.is_some() || source.url.is_some())
        {
            package
                .sdist
                .iter()
                .chain(&package.wheels)
                .filter_map(|file| file.hash.as_deref())
                .collect()
        } else {
            Vec::new()
        };
        Sourced {
            name: &package.name,
            version: package.version.as_deref(),
            source,
            archives,
        }
    }

    /// The registry index this package comes from, if it is a registry release.
    fn index(&self) -> Option<&'lock str> {
        self.source?.registry.as_deref()
    }
}

/// A locked package as uv tells it apart from the others: by name, by version under PEP 440
/// equality, so `1.0` is `1.0.0`, and by source.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Identity<'lock> {
    name: &'lock str,
    version: Option<VersionKey<'lock>>,
    source: Option<&'lock Source>,
}

impl<'lock> Identity<'lock> {
    fn of(package: &'lock Package) -> Self {
        let version = package.version.as_deref().map(|spelled| {
            version::parse(spelled).map_or(VersionKey::Spelled(spelled), VersionKey::Pep440)
        });
        Identity {
            name: &package.name,
            version,
            source: package.source.as_ref(),
        }
    }
}

/// A version as uv compares it: by PEP 440 where it parses, else by its spelling.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum VersionKey<'lock> {
    Pep440(pep440_rs::Version),
    Spelled(&'lock str),
}

/// The record holding one requirement of a uv lock.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Holder<'lock> {
    /// A workspace member, by its workspace-relative path, `.` for the root.
    Member(&'lock str),
    /// A locked package that is no workspace member, by its identity and the forks it was locked
    /// in, so a holder whose version, source, archive or fork changed is another holder.
    Package {
        package: Sourced<'lock>,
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
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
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
    target: Sourced<'lock>,
    member: Option<MemberRef>,
}

/// The requirements of one uv lock and the packages it records.
struct Image<'lock> {
    requirements: BTreeMap<Requirement<'lock>, Bound<'lock>>,
    /// The packages a chain of runtime entries without a marker reaches from a workspace member.
    unconditional: BTreeSet<Sourced<'lock>>,
    /// Whether the lock declares `conflicts`.
    conflicts: bool,
    /// Every package the lock records.
    inventory: BTreeSet<Sourced<'lock>>,
}

impl<'lock> Image<'lock> {
    /// Reads the requirements of `lock` and the packages it records.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::LockUnreadable`] for a lock uv itself refuses to read: one that
    /// records a package twice, or whose entry names no single locked package.
    /// It does so as well for a holder that lists one requirement twice, since neither entry is
    /// then that requirement's alone.
    fn read(lock: &'lock UvLock) -> Result<Self> {
        let mut by_name: BTreeMap<&str, Vec<&Package>> = BTreeMap::new();
        let mut identities = BTreeSet::new();
        for package in &lock.packages {
            if !identities.insert(Identity::of(package)) {
                return Err(unreadable("a package is locked twice"));
            }
            by_name
                .entry(package.name.as_str())
                .or_default()
                .push(package);
        }

        let mut requirements = BTreeMap::new();
        for package in &lock.packages {
            let path = member_path(lock, package);
            let holder = path.map_or_else(
                || Holder::Package {
                    package: Sourced::of(package),
                    forks: &package.resolution_markers,
                },
                Holder::Member,
            );
            let member = path.map(|path| MemberRef {
                name: package.name.clone(),
                path: path.to_owned(),
            });
            for (section, dep) in sections(package) {
                let target = resolve(&by_name, dep)
                    .ok_or_else(|| unreadable("an entry names no single locked package"))?;
                let requirement = Requirement {
                    holder: holder.clone(),
                    section,
                    name: &dep.name,
                    extras: &dep.extra,
                    marker: dep.marker.as_deref(),
                };
                let bound = Bound {
                    target: Sourced::of(target),
                    member: member.clone(),
                };
                if requirements.insert(requirement, bound).is_some() {
                    return Err(unreadable("a package lists one entry twice"));
                }
            }
        }

        // A member is installed wherever the resolution applies, and so is every package such a
        // package requires through a runtime entry without a marker. An extra or group is
        // installed only where something requests it, and under declared conflicts a path
        // through one can drop the marker of every entry below it.
        let mut unconditional = BTreeSet::new();
        let mut reached: Vec<&Package> = lock
            .packages
            .iter()
            .filter(|package| member_path(lock, package).is_some())
            .collect();
        while let Some(package) = reached.pop() {
            for (section, dep) in sections(package) {
                if dep.marker.is_some() || section != Section::Runtime {
                    continue;
                }
                if let Some(target) = resolve(&by_name, dep)
                    && unconditional.insert(Sourced::of(target))
                {
                    reached.push(target);
                }
            }
        }

        Ok(Image {
            requirements,
            unconditional,
            conflicts: lock.declares_conflicts,
            inventory: lock.packages.iter().map(Sourced::of).collect(),
        })
    }

    /// Whether uv recorded the marker of `requirement` relative to the whole resolution.
    fn standalone(&self, requirement: &Requirement<'_>) -> bool {
        match (&requirement.holder, requirement.section) {
            (Holder::Member(_), Section::Runtime) => true,
            (Holder::Member(_), Section::Extra(_) | Section::Group(_)) => !self.conflicts,
            (Holder::Package { package, .. }, Section::Runtime) => {
                self.unconditional.contains(package)
            }
            (Holder::Package { .. }, Section::Extra(_) | Section::Group(_)) => false,
        }
    }
}

/// The error for a `uv.lock` image that cannot be read for `reason`, a fixed phrase that quotes
/// nothing from the lock.
fn unreadable(reason: &str) -> CoreError {
    CoreError::LockUnreadable(format!("uv.lock: {reason}"))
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
        .flat_map(|(extra, deps)| deps.iter().map(move |dep| (Section::Extra(extra), dep)));
    let groups = package
        .dev_dependencies
        .iter()
        .flat_map(|(group, deps)| deps.iter().map(move |dep| (Section::Group(group), dep)));
    runtime.chain(extras).chain(groups)
}

/// The one locked package the entry `dep` names under uv's own rules, or `None` when it names
/// none or several.
///
/// An entry may leave out its package's source only where the name alone names one package, and
/// its version only then too, or when its source is a project directory, whose package may have
/// no version.
fn resolve<'lock>(
    by_name: &BTreeMap<&str, Vec<&'lock Package>>,
    dep: &Dep,
) -> Option<&'lock Package> {
    let packages = by_name.get(dep.name.as_str())?;
    let only = match packages.as_slice() {
        [only] => Some(*only),
        _ => None,
    };
    let source = match (&dep.source, only) {
        (Some(source), _) => Some(source),
        (None, Some(only)) => only.source.as_ref(),
        (None, None) => return None,
    };
    let version = match (&dep.version, only) {
        (Some(version), _) => Some(version),
        (None, Some(only)) => only.version.as_ref(),
        (None, None) if source.is_some_and(is_project_directory) => None,
        (None, None) => return None,
    };
    let mut matching = packages
        .iter()
        .copied()
        .filter(|package| package.source.as_ref() == source && package.version.as_ref() == version);
    let (Some(package), None) = (matching.next(), matching.next()) else {
        return None;
    };
    Some(package)
}

/// Whether `source` is a directory uv builds the package from: a path, editable or virtual one.
fn is_project_directory(source: &Source) -> bool {
    source.directory.is_some() || source.editable.is_some() || source.r#virtual.is_some()
}

/// The two releases a group of requirements moved between.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Endpoints<'lock> {
    from: Sourced<'lock>,
    to: Sourced<'lock>,
}

/// The move of a requirement that bound `from` in `earlier` and binds `to` in `later`, if it went
/// between two releases of one package from one registry index.
///
/// A move to another source or index is no version move, and neither is a rebind between two
/// releases both images record.
fn move_between<'lock>(
    earlier: &Image<'lock>,
    later: &Image<'lock>,
    from: &Sourced<'lock>,
    to: &Sourced<'lock>,
) -> Option<Endpoints<'lock>> {
    from.index()?;
    let coexisting = later.inventory.contains(from) && earlier.inventory.contains(to);
    if from == to || from.source != to.source || coexisting {
        return None;
    }
    Some(Endpoints {
        from: from.clone(),
        to: to.clone(),
    })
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
/// apart; it names the workspace members among their holders, by their names in the later lock.
/// No requirement continues when the two locks were resolved for different contexts
/// ([`Resolution`](crate::lock::Resolution)), and an entry of a package continues only where both images reach the package
/// through entries without a marker.
///
/// The comparison is unpaired when a package one lock records and the other does not is no end of
/// a move, so a package the run added or dropped counts too.
///
/// # Errors
///
/// Returns [`CoreError::LockUnreadable`] for an image uv itself refuses to read
/// ([`Image::read`]).
pub(crate) fn compare(before: &UvLock, after: &UvLock) -> Result<LockComparison> {
    let earlier = Image::read(before)?;
    let later = Image::read(after)?;

    // Group the continuing requirements by the releases they moved between
    let mut proven: BTreeMap<Endpoints<'_>, BTreeSet<MemberRef>> = BTreeMap::new();
    if before.resolution == after.resolution {
        for (requirement, was) in &earlier.requirements {
            let Some(now) = later.requirements.get(requirement) else {
                continue;
            };
            if !earlier.standalone(requirement) || !later.standalone(requirement) {
                continue;
            }
            if let Some(endpoints) = move_between(&earlier, &later, &was.target, &now.target) {
                proven
                    .entry(endpoints)
                    .or_default()
                    .extend(now.member.clone());
            }
        }
    }

    // Report rows label every index `pypi`, so a package two indexes serve shares a label
    let mut indexes: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for package in earlier.inventory.iter().chain(&later.inventory) {
        if let Some(index) = package.index() {
            indexes.entry(package.name).or_default().insert(index);
        }
    }

    // Each pair of endpoints is classified once, however many requirements prove it
    let mut ends: BTreeSet<Sourced<'_>> = BTreeSet::new();
    let mut moves = Vec::new();
    for (Endpoints { from, to }, members) in proven {
        let (Some(from_version), Some(to_version)) = (from.version, to.version) else {
            continue;
        };
        let Some(Step { kind, downgrade }) = step(from_version, to_version) else {
            continue;
        };
        moves.push(LockMove {
            package: PackageId::new(UV_ID, from.name, Some(PYPI.to_owned())),
            from: Version::new(from_version),
            to: Version::new(to_version),
            kind,
            downgrade,
            label_shared: indexes
                .get(from.name)
                .is_some_and(|indexes| indexes.len() > 1),
            members: members.into_iter().collect(),
        });
        ends.extend([from, to]);
    }

    let unpaired = earlier
        .inventory
        .symmetric_difference(&later.inventory)
        .any(|package| !ends.contains(package));

    let mut locked: HashMap<PackageId, HashSet<Version>> = HashMap::new();
    for package in &later.inventory {
        if let (Some(_), Some(version)) = (package.index(), package.version) {
            locked
                .entry(PackageId::new(UV_ID, package.name, Some(PYPI.to_owned())))
                .or_default()
                .insert(Version::new(version));
        }
    }
    Ok(LockComparison {
        moves,
        unpaired,
        locked,
    })
}

#[cfg(test)]
mod tests;
