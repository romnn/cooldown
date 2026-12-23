//! The comparison of two images of a `pnpm-lock.yaml`: the moves each proven by a requirement
//! both images prove to be one, and the releases one image holds and the other does not.
//!
//! A requirement is the record that holds it, a workspace importer or one peer context of a
//! resolved package, with the dependency group it is listed under and its declared key.
//! A move is claimed only where one requirement binds one release record of a package in the
//! earlier lock and another release record of that package, from the same origin, in the later
//! one.
//! Which requirement of the later lock an earlier one went on as is proven from the importers down
//! ([`continuations`]), so a holder that took another version or peer context keeps its
//! requirements.
//! Pairing departing copies with arriving ones by name, newest version, or count would invent
//! moves between unrelated copies.
//!
//! A release one image holds and the other does not is a `packages:` entry with the patch a
//! context applies to it, told apart by the entry's `resolution`.
//! Its peer contexts are no part of it, so a package that only changed which peers it binds
//! neither left nor entered the lock.

mod continuations;
mod copies;

pub(crate) use copies::CopyLanding;
pub use copies::CopyLedger;
#[cfg(all(test, unix))]
pub(crate) use copies::tests as copy_tests;

use self::continuations::{Continuation, Outcome, continuations};
use super::bindings::split_snapshot_key;
use super::yarn::tarball_registry;
use super::{
    DIRECT_GROUPS, NodeLock as _, Pnpm, PnpmImporter, PnpmLockDocument, PnpmResolution,
    PnpmSnapshotsDocument, Tolerant, is_url_resolution, is_workspace_relative,
    parse_pnpm_document_strict, parse_pnpm_yaml, strip_pnpm_peer_suffixes, trailing_group_start,
};
use crate::registry::NPM;
use crate::version;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{
    CoreError, FileImages, LockComparison, LockMove, LockRelease, MemberRef, PackageId, Result,
    UpdateKind, Version,
};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

/// The record holding one requirement of a pnpm lock.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Holder {
    /// A workspace importer, by its workspace-relative path.
    Importer(String),
    /// A resolved package's `snapshots:` entry, by its full key, peer suffix included, so each
    /// peer context of one package version stays its own record.
    Snapshot(String),
}

impl Holder {
    /// The record the value `reference` names where `self` lists it under `key`, whether or not
    /// the lock holds that record.
    ///
    /// pnpm writes one of two forms as an importer's `version:` and as a snapshot's dependency
    /// alike, and reads them back as this does (`refToRelative` in its `deps/path` package):
    ///
    /// - `link:<path>` names the importer at `<path>`, which is relative to the importer that
    ///   lists it, and to the lock's directory where a snapshot does.
    /// - Any other value names a snapshot.
    ///   Under an aliased key it spells the snapshot's whole key (`real@1.2.3`), and otherwise
    ///   the part after `key@`: a registry version, a `file:` path, a git or tarball URL or a
    ///   `runtime:` version, with the patch, peer and hashed peer groups the key ends in.
    fn named(&self, key: &str, reference: &str) -> Self {
        if let Some(path) = reference.strip_prefix("link:") {
            let base = match self {
                Self::Importer(importer) => importer.as_str(),
                Self::Snapshot(_) => ".",
            };
            return Self::Importer(importer_path(base, path));
        }
        // An aliased value spells its package before the first `:` of a source and the first `(`
        // of a peer group, either of which can hold an `@` of its own.
        let aliased = reference.starts_with('@')
            || reference.find('@').is_some_and(|at| {
                reference
                    .find([':', '('])
                    .is_none_or(|source_or_group| at < source_or_group)
            });
        Self::Snapshot(if aliased {
            reference.to_owned()
        } else {
            format!("{key}@{reference}")
        })
    }
}

/// The path of the importer that `target` names from the importer at `base`, with `.` and `..`
/// folded the way pnpm writes an importer's path.
///
/// A target that climbs out of the lock's directory keeps the `..` it climbs by, so it never reads
/// as a path inside it.
fn importer_path(base: &str, target: &str) -> String {
    // A lock separates path segments with `/` on every platform.
    let mut segments: Vec<&str> = Vec::new();
    for segment in base.split('/').chain(target.split('/')) {
        match segment {
            "" | "." => {}
            ".." if segments.last().is_some_and(|last| *last != "..") => {
                segments.pop();
            }
            segment => segments.push(segment),
        }
    }
    if segments.is_empty() {
        ".".to_owned()
    } else {
        segments.join("/")
    }
}

/// One requirement of a pnpm lock: the record that holds it, the dependency group it is listed
/// under, and its declared key, an npm alias's own key included.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Requirement {
    holder: Holder,
    group: &'static str,
    key: String,
}

impl Requirement {
    /// The importer whose declaration this is, named by its `package.json` in `manifests` and by
    /// its path where that manifest was not captured or names nothing.
    /// An importer outside the workspace is no member of it.
    fn member(&self, manifests: &FileImages) -> Option<MemberRef> {
        let Holder::Importer(path) = &self.holder else {
            return None;
        };
        if !is_workspace_relative(path) {
            return None;
        }
        Some(MemberRef {
            name: manifest_name(manifests, path).unwrap_or_else(|| path.clone()),
            path: path.clone(),
        })
    }
}

/// The `name` the captured `package.json` of the importer at `path` declares.
fn manifest_name(manifests: &FileImages, path: &str) -> Option<String> {
    let manifest = if path == "." {
        Utf8PathBuf::from("package.json")
    } else {
        Utf8Path::new(path).join("package.json")
    };
    let bytes = manifests.get(&manifest)?.as_deref()?;
    let document: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let name = document.get("name")?.as_str()?;
    (!name.is_empty()).then(|| name.to_owned())
}

/// Where a release record says its artifact came from.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Origin {
    /// The integrity alone, which pnpm writes for an artifact the registry configured for the
    /// package's scope served by name; the lock does not say which registry that is.
    ConfiguredRegistry,
    /// A registry tarball URL, by the registry it names ([`tarball_registry`]).
    Registry(String),
}

/// A requirement's registry target and the origin evidence the lock holds for it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Record {
    name: String,
    origin: Option<Origin>,
    version: String,
    locator: String,
}

impl Record {
    /// Two known origins must agree, since a named registry and an unnamed one may differ.
    /// Two configured registries count as one origin, since the lock cannot identify either.
    fn same_package(&self, other: &Self) -> bool {
        self.name == other.name
            && self
                .origin
                .as_ref()
                .is_some_and(|origin| other.origin.as_ref() == Some(origin))
    }
}

/// What a requirement's value names.
struct Bound {
    /// The record ([`Holder::named`]), which the lock need not hold, and `None` for a value that
    /// could not be read.
    holder: Option<Holder>,
    /// The registry release, if the record is a snapshot of one.
    release: Option<Record>,
}

/// The requirements and package resolutions of one pnpm lock.
struct Image {
    /// Every importer and snapshot, those that list no requirement included.
    holders: BTreeSet<Holder>,
    /// Each listed requirement, with what its value names.
    bindings: BTreeMap<Requirement, Bound>,
    /// The key of every `packages:` entry.
    entries: BTreeSet<String>,
    /// The `resolution` of each `packages:` entry that has one, by the entry's key.
    resolutions: BTreeMap<String, PnpmResolution>,
}

/// A parsed pnpm lock that [`Image::of`] reads moves from and [`Inventory::of`] reads releases
/// from.
struct ParsedLock {
    document: PnpmLockDocument,
    snapshots: PnpmSnapshotsDocument,
}

impl ParsedLock {
    /// Parses `content`.
    ///
    /// # Errors
    ///
    /// Returns the lock parse error, and [`CoreError::LockUnreadable`] for a lock that lists a key
    /// twice in a mapping a requirement is read from, since no single entry then says which
    /// record it is, or holds an importer or snapshot whose requirements cannot be read.
    fn read(content: &str) -> Result<Self> {
        let document = parse_pnpm_document_strict(content)?;
        let snapshots: PnpmSnapshotsDocument = parse_pnpm_yaml(content)?;
        // The message quotes nothing from the lock, whose keys and URLs may carry credentials.
        if lists_a_key_twice(&document, &snapshots) {
            return Err(CoreError::LockUnreadable(format!(
                "{}: a mapping lists one key twice",
                Pnpm::LOCKFILE
            )));
        }
        if hides_a_holder(&document, &snapshots) {
            return Err(CoreError::LockUnreadable(format!(
                "{}: an importer or snapshot cannot be read",
                Pnpm::LOCKFILE
            )));
        }
        Ok(Self {
            document,
            snapshots,
        })
    }
}

/// The releases of one pnpm lock, as its comparison with another lists those that changed.
struct Inventory {
    /// The key of every `packages:` entry.
    entries: BTreeSet<String>,
    /// Every member of the lock with what the lock records of it.
    members: BTreeMap<Member, Entry>,
}

/// A release as the inventory of a lock tells it apart: a `packages:` entry and the patch a
/// context of it applies, its peer contexts folded.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Member {
    /// The `packages:` entry's key.
    entry: String,
    /// The `(patch_hash=…)` groups of a patched context, in key order.
    patch: Option<String>,
}

/// What a lock records of a [`Member`]'s `packages:` entry.
#[derive(Clone, Default, PartialEq)]
struct Entry {
    /// The entry's `resolution`, which tells two artifacts under one key apart.
    resolution: Option<PnpmResolution>,
    /// The version pnpm records for an entry whose key spells no version.
    version: Option<String>,
}

impl Image {
    /// The requirements of `lock` ([`listed`]) and the package resolutions it records.
    ///
    /// A registry target has proof of origin when its `packages:` entry establishes the origin
    /// and any peer context it names exists in `snapshots:`.
    fn of(lock: &ParsedLock) -> Self {
        let ParsedLock {
            document,
            snapshots,
        } = lock;
        let resolutions: BTreeMap<String, PnpmResolution> = document
            .packages
            .entries()
            .filter_map(|(key, package)| {
                let resolution = package.known()?.resolution.clone()?;
                Some((key.to_owned(), resolution))
            })
            .collect();
        let entries: BTreeSet<String> = document.packages.keys().map(str::to_owned).collect();
        let snapshot_keys: BTreeSet<&str> = snapshots.snapshots.keys().collect();

        // What each requirement's value names
        let mut bindings = BTreeMap::new();
        for (requirement, value) in listed(document, snapshots) {
            let holder = value.map(|value| requirement.holder.named(&requirement.key, value));
            let release = match &holder {
                Some(Holder::Snapshot(locator)) => {
                    // The key carries its peer context, which is no part of the release.
                    let release = member_of(locator, &entries).entry;
                    // A peer context needs its own snapshot in addition to the release.
                    let recorded = *locator == release || snapshot_keys.contains(locator.as_str());
                    // A key that spells a source in place of a version names no registry release.
                    split_snapshot_key(&release)
                        .filter(|(_, version)| !is_url_resolution(version))
                        .map(|(name, version)| Record {
                            name: name.to_owned(),
                            origin: resolutions
                                .get(&release)
                                .filter(|_| recorded)
                                .and_then(|resolution| origin(&release, resolution)),
                            version: version.to_owned(),
                            locator: locator.clone(),
                        })
                }
                _ => None,
            };
            bindings.insert(requirement, Bound { holder, release });
        }

        let holders = document
            .importers
            .keys()
            .map(|path| Holder::Importer(path.to_owned()))
            .chain(
                snapshot_keys
                    .into_iter()
                    .map(|key| Holder::Snapshot(key.to_owned())),
            )
            .collect();
        Self {
            holders,
            bindings,
            entries,
            resolutions,
        }
    }

    /// The `resolution` of the package whose snapshot `key` is.
    fn holder_resolution(&self, key: &str) -> Option<&PnpmResolution> {
        self.resolutions.get(&member_of(key, &self.entries).entry)
    }
}

impl Inventory {
    /// The members of `lock`: the member of each `snapshots:` key, and each `packages:` entry no
    /// snapshot is a context of, with what the lock records of its entry.
    fn of(lock: &ParsedLock) -> Self {
        let ParsedLock {
            document,
            snapshots,
        } = lock;
        let entries: BTreeSet<String> = document.packages.keys().map(str::to_owned).collect();
        let recorded: BTreeMap<&str, Entry> = document
            .packages
            .entries()
            .map(|(key, package)| {
                let package = package.known();
                let entry = Entry {
                    resolution: package.and_then(|package| package.resolution.clone()),
                    version: package
                        .and_then(|package| package.version.as_ref())
                        .and_then(Tolerant::known)
                        .cloned(),
                };
                (key, entry)
            })
            .collect();
        let mut members: BTreeMap<Member, Entry> = snapshots
            .snapshots
            .keys()
            .map(|key| {
                let member = member_of(key, &entries);
                let entry = recorded
                    .get(member.entry.as_str())
                    .cloned()
                    .unwrap_or_default();
                (member, entry)
            })
            .collect();
        let contexts: BTreeSet<String> =
            members.keys().map(|member| member.entry.clone()).collect();
        for (key, entry) in recorded {
            if !contexts.contains(key) {
                let member = Member {
                    entry: key.to_owned(),
                    patch: None,
                };
                members.insert(member, entry);
            }
        }
        Self { entries, members }
    }

    /// The indices of the moves in `proven` whose `end` is a context of each member.
    fn ends<'image>(
        &self,
        proven: &[Proven<'image>],
        end: impl Fn(&Endpoints<'image>) -> &'image Record,
    ) -> BTreeMap<Member, Vec<usize>> {
        let mut ends: BTreeMap<Member, Vec<usize>> = BTreeMap::new();
        for (index, proven) in proven.iter().enumerate() {
            let member = member_of(&end(&proven.ends).locator, &self.entries);
            ends.entry(member).or_default().push(index);
        }
        ends
    }
}

/// The member the record `locator` is a context of: the `packages:` entry left once its trailing
/// groups are stripped, each a peer context, a hashed peer context or a patch, with the patch
/// groups among them.
/// A locator no entry of `entries` matches at any length names the entry its groups leave.
fn member_of(locator: &str, entries: &BTreeSet<String>) -> Member {
    let mut entry = locator;
    let mut patch = String::new();
    while !entries.contains(entry) {
        let Some((rest, group)) = entry
            .ends_with(')')
            .then(|| trailing_group_start(entry))
            .flatten()
            .and_then(|open| entry.get(..open).zip(entry.get(open..)))
        else {
            break;
        };
        if group.starts_with("(patch_hash=") {
            patch.insert_str(0, group);
        }
        entry = rest;
    }
    Member {
        entry: entry.to_owned(),
        patch: (!patch.is_empty()).then_some(patch),
    }
}

/// Whether a mapping a requirement is read from lists one key twice: the importers, `packages:`,
/// `snapshots:`, or one dependency group of an importer or snapshot.
///
/// Every occurrence counts, whether or not its value decodes.
fn lists_a_key_twice(document: &PnpmLockDocument, snapshots: &PnpmSnapshotsDocument) -> bool {
    repeats(document.importers.keys())
        || repeats(document.packages.keys())
        || repeats(snapshots.snapshots.keys())
        || document
            .importers
            .entries()
            .filter_map(|(_, importer)| importer.known())
            .flat_map(PnpmImporter::groups)
            .any(|group| repeats(group.keys()))
        || snapshots
            .snapshots
            .entries()
            .filter_map(|(_, snapshot)| snapshot.known())
            .flat_map(|snapshot| [&snapshot.dependencies, &snapshot.optional_dependencies])
            .any(|group| repeats(group.keys()))
}

/// Whether an importer or snapshot does not decode, as one listing a dependency group twice does,
/// so the requirements it holds would go unread.
fn hides_a_holder(document: &PnpmLockDocument, snapshots: &PnpmSnapshotsDocument) -> bool {
    document
        .importers
        .entries()
        .any(|(_, importer)| importer.known().is_none())
        || snapshots
            .snapshots
            .entries()
            .any(|(_, snapshot)| snapshot.known().is_none())
}

/// Whether `keys` lists one key twice.
fn repeats<'a>(mut keys: impl Iterator<Item = &'a str>) -> bool {
    let mut seen = BTreeSet::new();
    keys.any(|key| !seen.insert(key))
}

/// Every requirement entry of a lock, including entries whose values could not be read.
///
/// Each requirement occurs once, since [`ParsedLock::read`] refuses a lock that lists a key twice.
fn listed<'a>(
    document: &'a PnpmLockDocument,
    snapshots: &'a PnpmSnapshotsDocument,
) -> Vec<(Requirement, Option<&'a str>)> {
    let mut listed = Vec::new();
    for (path, importer) in document.importers.entries() {
        let Some(importer) = importer.known() else {
            continue;
        };
        for (group, entries) in DIRECT_GROUPS.into_iter().zip(importer.groups()) {
            for (key, entry) in entries.entries() {
                let value = entry.known().and_then(|entry| entry.version.as_deref());
                let requirement = Requirement {
                    holder: Holder::Importer(path.to_string()),
                    group,
                    key: key.to_string(),
                };
                listed.push((requirement, value));
            }
        }
    }
    for (snapshot_key, snapshot) in snapshots.snapshots.entries() {
        let Some(snapshot) = snapshot.known() else {
            continue;
        };
        let groups = [
            ("dependencies", &snapshot.dependencies),
            ("optionalDependencies", &snapshot.optional_dependencies),
        ];
        for (group, entries) in groups {
            for (key, value) in entries.entries() {
                let value = value.known().map(String::as_str);
                let requirement = Requirement {
                    holder: Holder::Snapshot(snapshot_key.to_string()),
                    group,
                    key: key.to_string(),
                };
                listed.push((requirement, value));
            }
        }
    }
    listed
}

/// The origin the `packages:` entry `key` with `resolution` establishes: the integrity alone, or
/// the integrity with a registry tarball URL of the entry's own release, and `None` for any other
/// resolution.
fn origin(key: &str, resolution: &PnpmResolution) -> Option<Origin> {
    if resolution.is_registry() {
        return Some(Origin::ConfiguredRegistry);
    }
    let (name, version) = split_snapshot_key(key)?;
    tarball_registry(name, version, resolution.tarball()?).map(Origin::Registry)
}

/// The package name and version or source reference a snapshot's key spells, peer context stripped.
fn snapshot_package(holder: &Holder) -> Option<(&str, &str)> {
    let Holder::Snapshot(key) = holder else {
        return None;
    };
    split_snapshot_key(strip_pnpm_peer_suffixes(key))
}

/// The two records a group of requirements moved between.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Endpoints<'a> {
    from: &'a Record,
    to: &'a Record,
}

/// What one pair of endpoints is under npm semver precedence.
struct Step {
    kind: UpdateKind,
    downgrade: bool,
}

/// The step from `from` to `to` under npm semver precedence, which ignores build metadata, or
/// `None` when the two are equal or either is no version.
fn step(from: &str, to: &str) -> Option<Step> {
    let order = version::parse(from)?.cmp_precedence(&version::parse(to)?);
    if order == Ordering::Equal {
        return None;
    }
    Some(Step {
        kind: version::classify_kind(from, to)?,
        downgrade: order == Ordering::Greater,
    })
}

/// A move two images of a lock prove, with the records it moved between.
struct Proven<'image> {
    moved: LockMove,
    ends: Endpoints<'image>,
}

/// The moves from the pnpm lock `before` to the lock `after`, as [`compare_lock`] reports them.
///
/// # Errors
///
/// Returns the lock parse error of either side, and [`CoreError::LockUnreadable`] for a lock
/// that lists a key twice ([`lists_a_key_twice`]).
pub(crate) fn lock_moves(
    before: &str,
    after: &str,
    manifests: &FileImages,
) -> Result<Vec<LockMove>> {
    let before = Image::of(&ParsedLock::read(before)?);
    let after = Image::of(&ParsedLock::read(after)?);
    Ok(prove(&before, &after, manifests)
        .into_iter()
        .map(|proven| proven.moved)
        .collect())
}

/// Compares the pnpm lock `before` with the lock `after`: the moves ([`prove`]), and the
/// releases one lock holds and the other does not.
///
/// A release is a [`Member`], the `packages:` entry and patch of a record, and it changed when
/// its entry's `resolution` or recorded version did.
/// A change of peer context alone changes no release.
/// Each is labelled `npm` where its resolution establishes a registry origin and unlabelled
/// otherwise.
/// An empty lock, as a lock captured absent is read, holds no release.
///
/// # Errors
///
/// Returns the lock parse error of either side, and [`CoreError::LockUnreadable`] for a lock
/// that lists a key twice ([`lists_a_key_twice`]), or holds a changed release that names no npm
/// version in its key or its entry, such as one a git URL keys without a `version`.
pub(crate) fn compare_lock(
    before: &str,
    after: &str,
    manifests: &FileImages,
) -> Result<LockComparison> {
    let (first, last) = (ParsedLock::read(before)?, ParsedLock::read(after)?);
    let (earlier, later) = (Image::of(&first), Image::of(&last));
    let proven = prove(&earlier, &later, manifests);
    let (held_first, held_last) = (Inventory::of(&first), Inventory::of(&last));
    let (departing, arriving) = (
        held_first.ends(&proven, |ends| ends.from),
        held_last.ends(&proven, |ends| ends.to),
    );
    Ok(LockComparison {
        departed: releases(&held_first, &held_last, &departing)?,
        arrived: releases(&held_last, &held_first, &arriving)?,
        moves: proven.into_iter().map(|proven| proven.moved).collect(),
    })
}

/// The moves from the image `before` to the image `after`, sorted by package, origin, versions
/// and peer context.
///
/// One move gathers every requirement that provably went on ([`continuations`]) and bound one
/// record before and another record after, of the same real package from the same origin, at
/// versions npm semver orders apart.
/// An alias retargeted onto another package, a move between two explicit registries, and a change
/// of peer context or build metadata alone move nothing.
/// Neither does a requirement whose holder no record provably continues, or one whose origin the
/// locks do not prove the same, such as when one side names its registry and the other does not.
/// Each peer context of a release is its own record, so the moves of two contexts stay apart.
/// A move names the importers among its requirements by the `package.json` that `manifests`
/// captured for each.
fn prove<'image>(
    before: &'image Image,
    after: &'image Image,
    manifests: &FileImages,
) -> Vec<Proven<'image>> {
    // Group the continuing requirements by the records they moved between
    let mut grouped: BTreeMap<Endpoints<'_>, BTreeSet<MemberRef>> = BTreeMap::new();
    for Continuation {
        requirement,
        from,
        outcome,
    } in continuations(before, after)
    {
        let Outcome::Proven(_, Some(to)) = outcome else {
            continue;
        };
        if !from.same_package(to) || step(&from.version, &to.version).is_none() {
            continue;
        }
        grouped
            .entry(Endpoints { from, to })
            .or_default()
            .extend(requirement.member(manifests));
    }

    // Report rows label every origin `npm`, so a package served from two origins shares a label
    let mut origins: BTreeMap<&str, BTreeSet<Origin>> = BTreeMap::new();
    for (key, resolution) in before.resolutions.iter().chain(&after.resolutions) {
        if let (Some((name, _)), Some(origin)) = (split_snapshot_key(key), origin(key, resolution))
        {
            origins.entry(name).or_default().insert(origin);
        }
    }

    grouped
        .into_iter()
        .filter_map(|(ends, members)| {
            let Endpoints { from, to } = ends;
            let Step { kind, downgrade } = step(&from.version, &to.version)?;
            let name = &from.name;
            let moved = LockMove {
                package: PackageId::new(Pnpm::ID, name.clone(), Some(NPM.to_string())),
                from: Version::new(from.version.clone()),
                to: Version::new(to.version.clone()),
                kind,
                downgrade,
                label_shared: origins
                    .get(name.as_str())
                    .is_some_and(|origins| origins.len() > 1),
                members: members.into_iter().collect(),
            };
            Some(Proven { moved, ends })
        })
        .collect()
}

/// The members `image` holds and `other` does not, or records otherwise, each with the indices
/// of the moves `ends` lists for it ([`Inventory::ends`]).
///
/// # Errors
///
/// Returns [`CoreError::LockUnreadable`] for such a member that names no npm version.
fn releases(
    image: &Inventory,
    other: &Inventory,
    ends: &BTreeMap<Member, Vec<usize>>,
) -> Result<Vec<LockRelease>> {
    let mut releases = Vec::new();
    for (member, entry) in &image.members {
        if other.members.get(member) == Some(entry) {
            continue;
        }
        // The message quotes nothing from the lock, whose keys may carry credentials.
        let Some((name, version)) = named(&member.entry, entry.version.as_deref()) else {
            return Err(CoreError::LockUnreadable(format!(
                "{}: a package that left or entered the lock has no version",
                Pnpm::LOCKFILE
            )));
        };
        let origin = entry
            .resolution
            .as_ref()
            .and_then(|resolution| origin(&member.entry, resolution));
        releases.push(LockRelease {
            package: PackageId::new(Pnpm::ID, name, origin.map(|_| NPM.to_string())),
            version: Version::new(version),
            moves: ends.get(member).cloned().unwrap_or_default(),
        });
    }
    Ok(releases)
}

/// The name and version of the `packages:` entry `key`: the version its key spells, or else the
/// version the entry records, as pnpm does for an entry a URL, a path or a git reference keys.
fn named<'entry>(
    key: &'entry str,
    recorded: Option<&'entry str>,
) -> Option<(&'entry str, &'entry str)> {
    let (name, reference) = split_snapshot_key(key)?;
    [Some(reference), recorded]
        .into_iter()
        .flatten()
        .find(|version| version::parse(version).is_some())
        .map(|version| (name, version))
}

#[cfg(test)]
mod tests;
