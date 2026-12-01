//! The comparison of two images of a `uv.lock`: the moves each proven by a requirement both images
//! hold, and whether a requirement changed in a way no proven move accounts for.
//!
//! A requirement is one dependency entry of a holder: a workspace member, by its
//! workspace-relative path, or another locked package, by its full identity and the forks it was
//! locked in.
//! Within its holder, the entry is identified by the section it is listed under, the dependency's
//! name, the extras it requests and the marker uv recorded, which uv simplifies against the lock's
//! `requires-python`.
//! A move is claimed only where one requirement both images hold binds a registry release in the
//! earlier lock and another release of the same package from the same index in the later one.
//!
//! Every other change of what a requirement binds is classified by what the two images prove.
//! A requirement that joined or left, a switch to another source or index, and a rebind between
//! two releases both images record move nothing; any other change is unexplained and makes the
//! comparison unpaired.
//! Only where no requirement says what bound a release does the comparison fall back to the
//! releases each image records.

use crate::lock::{Dep, Package, Source, UvLock};
use crate::pypi::PYPI;
use crate::tool::UV_ID;
use crate::version;
use cooldown_core::{LockComparison, LockMove, MemberRef, PackageId, UpdateKind, Version};
use std::cmp::Ordering;
use std::collections::btree_map::Entry as Slot;
use std::collections::{BTreeMap, BTreeSet};

/// What holds a requirement, as both images name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Owner<'lock> {
    /// A workspace member, by its workspace-relative path, `.` for the root.
    Member(&'lock str),
    /// A locked package that is no workspace member, by its name.
    Package(&'lock str),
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

/// The requirements one owner lists for one dependency under one section with the same extras.
///
/// They differ only in the holder's full identity and the marker, so a fork split, a rewritten
/// marker or a replaced holder turns requirements of one family into one another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Family<'lock> {
    owner: Owner<'lock>,
    section: Section<'lock>,
    /// The dependency's name.
    name: &'lock str,
    /// The extras of the dependency the entries request.
    extras: &'lock [String],
}

/// One requirement within its family.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Instance<'lock> {
    /// The holding package's identity; `None` for a workspace member, which its path names.
    holder: Option<Identity<'lock>>,
    /// The marker uv recorded for the entry.
    marker: Option<&'lock str>,
}

/// A locked package's identity beyond its name, so a holder whose version, source, fork or
/// rebuilt archive changed is another holder.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Identity<'lock> {
    version: Option<&'lock str>,
    source: Option<&'lock Source>,
    forks: &'lock [String],
    /// The content hashes of an archive at a fixed local path or URL, which can be rebuilt under
    /// the same path and version; empty for other sources, whose version or commit names their
    /// content.
    archives: Vec<&'lock str>,
}

impl<'lock> Identity<'lock> {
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
        Identity {
            version: package.version.as_deref(),
            source,
            forks: &package.resolution_markers,
            archives,
        }
    }
}

/// A locked package as either image names it: its name, version and source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Locked<'lock> {
    name: &'lock str,
    version: Option<&'lock str>,
    source: Option<&'lock Source>,
}

impl<'lock> Locked<'lock> {
    fn of(package: &'lock Package) -> Self {
        Locked {
            name: &package.name,
            version: package.version.as_deref(),
            source: package.source.as_ref(),
        }
    }

    /// The registry release this is, or `None` for a package from another source.
    fn release(self) -> Option<Release<'lock>> {
        Some(Release {
            name: self.name,
            index: self.source?.registry.as_deref()?,
            version: self.version?,
        })
    }
}

/// What one requirement binds in one image, and the workspace member holding it.
struct Bound<'lock> {
    /// The one package the entry names; `None` when it names none or several, or when its
    /// holder lists the requirement twice.
    target: Option<Locked<'lock>>,
    member: Option<MemberRef>,
}

/// A registry release a lock records: a package, the index serving it, and its version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Release<'lock> {
    name: &'lock str,
    index: &'lock str,
    version: &'lock str,
}

/// The requirements of one uv lock and the packages it records.
struct Image<'lock> {
    /// Every requirement, unresolved and repeated ones included, by family and instance.
    requirements: BTreeMap<Family<'lock>, BTreeMap<Instance<'lock>, Bound<'lock>>>,
    /// The locked packages of each name.
    by_name: BTreeMap<&'lock str, Vec<&'lock Package>>,
    /// Every registry release the lock records.
    releases: BTreeSet<Release<'lock>>,
    /// The registry releases some requirement binds.
    bound: BTreeSet<Release<'lock>>,
}

impl<'lock> Image<'lock> {
    /// Reads the requirements of `lock` and the packages it records.
    fn read(lock: &'lock UvLock) -> Self {
        let mut by_name: BTreeMap<&str, Vec<&Package>> = BTreeMap::new();
        for package in &lock.packages {
            by_name
                .entry(package.name.as_str())
                .or_default()
                .push(package);
        }
        let mut requirements: BTreeMap<Family<'_>, BTreeMap<Instance<'_>, Bound<'_>>> =
            BTreeMap::new();
        for package in &lock.packages {
            let path = member_path(lock, package);
            let owner = path.map_or(Owner::Package(&package.name), Owner::Member);
            let holder = path.is_none().then(|| Identity::of(package));
            let member = path.map(|path| MemberRef {
                name: package.name.clone(),
                path: path.to_owned(),
            });
            for (section, dep) in sections(package) {
                let family = Family {
                    owner,
                    section,
                    name: &dep.name,
                    extras: &dep.extra,
                };
                let instance = Instance {
                    holder: holder.clone(),
                    marker: dep.marker.as_deref(),
                };
                let bound = Bound {
                    target: resolve(&by_name, dep).map(Locked::of),
                    member: member.clone(),
                };
                match requirements.entry(family).or_default().entry(instance) {
                    Slot::Vacant(slot) => {
                        slot.insert(bound);
                    }
                    Slot::Occupied(mut slot) => slot.get_mut().target = None,
                }
            }
        }
        let bound = requirements
            .values()
            .flat_map(BTreeMap::values)
            .filter_map(|bound| bound.target?.release())
            .collect();
        Image {
            requirements,
            by_name,
            releases: lock
                .packages
                .iter()
                .filter_map(|package| Locked::of(package).release())
                .collect(),
            bound,
        }
    }

    /// The packages of `name` the lock records.
    fn locked(&self, name: &str) -> BTreeSet<Locked<'lock>> {
        self.by_name
            .get(name)
            .into_iter()
            .flatten()
            .copied()
            .map(Locked::of)
            .collect()
    }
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Endpoints<'lock> {
    from: Release<'lock>,
    to: Release<'lock>,
}

/// What a requirement that bound `from` and binds `to` did, as the two images show it.
enum Verdict<'lock> {
    /// It binds the same release, moved to another source or index, or rebound between two
    /// releases both images record: no version moved.
    NoMove,
    /// It moved between two releases of one package from one index that PEP 440 orders apart.
    Move(Endpoints<'lock>),
    /// It moved between two releases of one package from one index that PEP 440 does not order.
    Unordered,
}

/// The verdict on a requirement that bound `from` in `earlier` and binds `to` in `later`.
fn verdict<'lock>(
    earlier: &Image<'lock>,
    later: &Image<'lock>,
    from: Locked<'lock>,
    to: Locked<'lock>,
) -> Verdict<'lock> {
    let (Some(from), Some(to)) = (from.release(), to.release()) else {
        return Verdict::NoMove;
    };
    let coexisting = later.releases.contains(&from) && earlier.releases.contains(&to);
    if from == to || from.index != to.index || coexisting {
        return Verdict::NoMove;
    }
    if step(from.version, to.version).is_none() {
        return Verdict::Unordered;
    }
    Verdict::Move(Endpoints { from, to })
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

/// The packages the bindings of `bounds` name, or `None` when one names none.
fn targets<'lock>(bounds: &[&Bound<'lock>]) -> Option<BTreeSet<Locked<'lock>>> {
    bounds.iter().map(|bound| bound.target).collect()
}

/// The only package of `packages`, or `None` when it holds several.
fn only<'lock>(packages: &BTreeSet<Locked<'lock>>) -> Option<Locked<'lock>> {
    let mut packages = packages.iter();
    let (Some(only), None) = (packages.next(), packages.next()) else {
        return None;
    };
    Some(*only)
}

/// Compares the uv lock `before` with the lock `after`, the moves sorted by package, index and
/// version text.
///
/// One move gathers every requirement both locks hold that bound one registry release before and
/// another release of the same package from the same index after, at versions PEP 440 orders
/// apart; it names the workspace members among their holders, by their names in the later lock.
///
/// The comparison is unpaired when a requirement changed in a way the images cannot classify:
///
/// - one both hold moved between versions PEP 440 does not order, or names no single package in
///   one image while the packages of its name changed;
/// - one only the earlier image holds turned into one only the later image holds, as a fork split,
///   a rewritten marker or a replaced holder turns it, and bound something else, unless a package
///   holds it, both ends name one package each, and a proven move joins the same two releases;
/// - a release no requirement binds left or arrived while its package stayed.
pub(crate) fn compare(before: &UvLock, after: &UvLock) -> LockComparison {
    let earlier = Image::read(before);
    let later = Image::read(after);
    // uv records every marker simplified against `requires-python`, so under another one no entry
    // is known to be the requirement it was.
    let markers_continue = before.requires_python == after.requires_python;
    // A requirement that names no single package moved nothing only if its package did not.
    let packages_changed = |name: &str| earlier.locked(name) != later.locked(name);

    let mut proven: BTreeMap<Endpoints<'_>, BTreeSet<MemberRef>> = BTreeMap::new();
    let mut replaced: Vec<Endpoints<'_>> = Vec::new();
    let mut unexplained = false;
    let none = BTreeMap::new();
    let families: BTreeSet<&Family<'_>> = earlier
        .requirements
        .keys()
        .chain(later.requirements.keys())
        .collect();
    for family in families {
        let was = earlier.requirements.get(family).unwrap_or(&none);
        let now = later.requirements.get(family).unwrap_or(&none);
        let continues = |instance: &Instance<'_>| {
            markers_continue && was.contains_key(instance) && now.contains_key(instance)
        };

        // Requirements both images hold
        for (instance, before_bound) in was {
            let Some(after_bound) = now.get(instance).filter(|_| continues(instance)) else {
                continue;
            };
            let (Some(from), Some(to)) = (before_bound.target, after_bound.target) else {
                unexplained |= packages_changed(family.name);
                continue;
            };
            match verdict(&earlier, &later, from, to) {
                Verdict::NoMove => {}
                Verdict::Move(endpoints) => proven
                    .entry(endpoints)
                    .or_default()
                    .extend(after_bound.member.clone()),
                Verdict::Unordered => unexplained = true,
            }
        }

        // Requirements one image holds alone: one that joined or left, or one turned into another
        let left: Vec<&Bound<'_>> = was
            .iter()
            .filter(|(instance, _)| !continues(instance))
            .map(|(_, bound)| bound)
            .collect();
        let joined: Vec<&Bound<'_>> = now
            .iter()
            .filter(|(instance, _)| !continues(instance))
            .map(|(_, bound)| bound)
            .collect();
        if left.is_empty() || joined.is_empty() {
            continue;
        }
        let (Some(was_targets), Some(now_targets)) = (targets(&left), targets(&joined)) else {
            unexplained |= packages_changed(family.name);
            continue;
        };
        if was_targets == now_targets {
            continue;
        }
        let (Some(from), Some(to)) = (only(&was_targets), only(&now_targets)) else {
            unexplained = true;
            continue;
        };
        match verdict(&earlier, &later, from, to) {
            Verdict::NoMove => {}
            // A package holds no member, so a proven move between the same releases reports all
            // this move says.
            Verdict::Move(endpoints) if matches!(family.owner, Owner::Package(_)) => {
                replaced.push(endpoints);
            }
            // A member's declaration that did not continue would be missing from the members of
            // any move it joined.
            Verdict::Move(_) | Verdict::Unordered => unexplained = true,
        }
    }
    unexplained |= replaced
        .iter()
        .any(|endpoints| !proven.contains_key(endpoints));

    // A release no requirement binds, such as one only a workspace root without a project
    // declares, left or arrived where only the releases each image records say so.
    let unbound_churn = |image: &Image<'_>, other: &Image<'_>| {
        image.releases.iter().any(|release| {
            !image.bound.contains(release)
                && !other.releases.contains(release)
                && other.by_name.contains_key(release.name)
        })
    };
    unexplained |= unbound_churn(&earlier, &later) || unbound_churn(&later, &earlier);

    LockComparison {
        moves: moves(proven, &earlier, &later),
        unpaired: unexplained,
    }
}

/// The rows of the `proven` moves between `earlier` and `later`, each with its members.
fn moves<'lock>(
    proven: BTreeMap<Endpoints<'lock>, BTreeSet<MemberRef>>,
    earlier: &Image<'lock>,
    later: &Image<'lock>,
) -> Vec<LockMove> {
    // Report rows label every index `pypi`, so a package two indexes serve shares a label
    let mut indexes: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for release in earlier.releases.iter().chain(&later.releases) {
        indexes
            .entry(release.name)
            .or_default()
            .insert(release.index);
    }
    proven
        .into_iter()
        .filter_map(|(Endpoints { from, to }, members)| {
            let Step { kind, downgrade } = step(from.version, to.version)?;
            Some(LockMove {
                package: PackageId::new(UV_ID, from.name, Some(PYPI.to_owned())),
                from: Version::new(from.version),
                to: Version::new(to.version),
                kind,
                downgrade,
                label_shared: indexes
                    .get(from.name)
                    .is_some_and(|indexes| indexes.len() > 1),
                members: members.into_iter().collect(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
