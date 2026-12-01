//! The comparison of two images of a `pnpm-lock.yaml`: the moves each proven by a requirement
//! both images hold, and the release records one image holds and the other does not.
//!
//! A requirement is the record that holds it, a workspace importer or one peer context of a
//! resolved package, with the dependency group it is listed under and its declared key.
//! A move is claimed only where one requirement binds one release record of a package in the
//! earlier lock and another release record of that package, from the same origin, in the later
//! one.
//! A resolved package holds the same requirement in both locks only when its `resolution` is
//! equal in both, since a package replaced under the same key may require anything.
//! Pairing departing copies with arriving ones by name, newest version, or count would invent
//! moves between unrelated copies.
//! A release record is a `snapshots:` entry, one peer or patch context of a package, with the
//! `resolution` of its `packages:` entry, or a `packages:` entry no snapshot holds a context of.

use super::bindings::split_snapshot_key;
use super::yarn::tarball_registry;
use super::{
    DIRECT_GROUPS, NodeLock as _, Pnpm, PnpmImporter, PnpmLockDocument, PnpmResolution,
    PnpmSnapshotsDocument, is_workspace_relative, parse_pnpm_document_strict, parse_pnpm_yaml,
    snapshot_edge_target, strip_pnpm_peer_suffixes,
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
    fn member(&self, manifests: &FileImages) -> Option<MemberRef> {
        let Holder::Importer(path) = &self.holder else {
            return None;
        };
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

/// A real package as one origin serves it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Source {
    name: String,
    origin: Origin,
}

/// One release a lock records: a `packages:` entry whose resolution establishes its origin.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Release {
    source: Source,
    version: String,
}

/// The release record a requirement binds: its release and the `snapshots:` key of the peer
/// context it binds.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Record {
    release: Release,
    locator: String,
}

/// The requirements of one pnpm lock and the releases it records.
struct Image {
    /// Each requirement bound to a record the lock records with an established origin.
    bound: BTreeMap<Requirement, Record>,
    /// The `resolution` of each `packages:` entry that has one, by the entry's key.
    resolutions: BTreeMap<String, PnpmResolution>,
    /// Every release the lock records with an established origin.
    releases: BTreeSet<Release>,
    /// Every release record by its locator, the `snapshots:` key of one context of a package or
    /// the key of a `packages:` entry no snapshot holds a context of, with the record's
    /// `resolution`.
    records: BTreeMap<String, Option<PnpmResolution>>,
}

impl Image {
    /// Reads the requirements of `content` ([`listed`]) and the releases it records.
    ///
    /// A requirement binds a record only when its value names a registry version whose
    /// `packages:` entry establishes an origin, and whose value with peer context names a
    /// `snapshots:` entry.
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
        let resolutions: BTreeMap<String, PnpmResolution> = document
            .packages
            .entries()
            .filter_map(|(key, package)| {
                let resolution = package.known()?.resolution.clone()?;
                Some((key.to_owned(), resolution))
            })
            .collect();
        let snapshot_keys: BTreeSet<&str> = snapshots.snapshots.keys().collect();

        // The record each requirement binds
        let mut bound = BTreeMap::new();
        for (requirement, value) in listed(&document, &snapshots) {
            let Some(target) = target(&requirement.key, value) else {
                continue;
            };
            // The `packages:` entry is the release's record, and a `snapshots:` entry the record
            // of one peer context of it, so a peer-suffixed locator needs its own snapshot.
            let base = format!("{}@{}", target.name, target.version);
            if target.locator != base && !snapshot_keys.contains(target.locator.as_str()) {
                continue;
            }
            let Some(origin) = resolutions
                .get(&base)
                .and_then(|resolution| origin(&base, resolution))
            else {
                continue;
            };
            let record = Record {
                release: Release {
                    source: Source {
                        name: target.name,
                        origin,
                    },
                    version: target.version,
                },
                locator: target.locator,
            };
            bound.insert(requirement, record);
        }

        let releases = resolutions
            .iter()
            .filter_map(|(key, resolution)| {
                let (name, version) = split_snapshot_key(key)?;
                Some(Release {
                    source: Source {
                        name: name.to_string(),
                        origin: origin(key, resolution)?,
                    },
                    version: version.to_string(),
                })
            })
            .collect();

        // Every peer or patch context is a record, and so is a package no context names.
        let mut records: BTreeMap<String, Option<PnpmResolution>> = snapshot_keys
            .iter()
            .map(|key| {
                let resolution = resolutions.get(strip_pnpm_peer_suffixes(key)).cloned();
                ((*key).to_owned(), resolution)
            })
            .collect();
        let contexts: BTreeSet<&str> = snapshot_keys
            .iter()
            .map(|key| strip_pnpm_peer_suffixes(key))
            .collect();
        for (key, package) in document.packages.entries() {
            if !contexts.contains(key) {
                let resolution = package
                    .known()
                    .and_then(|package| package.resolution.clone());
                records.insert(key.to_owned(), resolution);
            }
        }
        Ok(Self {
            bound,
            resolutions,
            releases,
            records,
        })
    }

    /// The `resolution` of the package whose snapshot `key` is, peer suffix stripped.
    fn holder_resolution(&self, key: &str) -> Option<&PnpmResolution> {
        self.resolutions.get(strip_pnpm_peer_suffixes(key))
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

/// Every requirement entry of a lock, each importer's direct entries and each snapshot's
/// `dependencies` and `optionalDependencies`, with its value.
///
/// Each requirement occurs once, since [`Image::read`] refuses a lock that lists a key twice.
fn listed<'a>(
    document: &'a PnpmLockDocument,
    snapshots: &'a PnpmSnapshotsDocument,
) -> Vec<(Requirement, &'a str)> {
    let mut listed = Vec::new();
    for (path, importer) in document.importers.entries() {
        let Some(importer) = importer.known() else {
            continue;
        };
        if !is_workspace_relative(path) {
            continue;
        }
        for (group, entries) in DIRECT_GROUPS.into_iter().zip(importer.groups()) {
            for (key, entry) in entries.entries() {
                let Some(value) = entry.known().and_then(|entry| entry.version.as_deref()) else {
                    continue;
                };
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
                let Some(value) = value.known() else {
                    continue;
                };
                let requirement = Requirement {
                    holder: Holder::Snapshot(snapshot_key.to_string()),
                    group,
                    key: key.to_string(),
                };
                listed.push((requirement, value.as_str()));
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

/// Whether `from` and `to` are one origin, or `None` when the lock cannot tell: one is the
/// configured registry, which the lock does not name, and the other an explicit registry.
///
/// The configured registry on both sides counts as one origin, so a scope routed to another
/// registry between the two locks goes unnoticed.
fn same_origin(from: &Origin, to: &Origin) -> Option<bool> {
    match (from, to) {
        (Origin::ConfiguredRegistry, Origin::ConfiguredRegistry) => Some(true),
        (Origin::Registry(from), Origin::Registry(to)) => Some(from == to),
        (Origin::ConfiguredRegistry, Origin::Registry(_))
        | (Origin::Registry(_), Origin::ConfiguredRegistry) => None,
    }
}

/// The registry release a requirement value names.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    /// The real package, the alias target for an aliased key.
    name: String,
    /// The bound version, peer suffix stripped.
    version: String,
    /// The bound record as the `snapshots:` section keys it, peer suffix included.
    locator: String,
}

/// The registry release the requirement `key: value` names, or `None` for a value that is no
/// registry version.
fn target(key: &str, value: &str) -> Option<Target> {
    let (name, version) = snapshot_edge_target(key, value)?;
    // An aliased value spells the real package itself (`real@1.2.3`); any other value is the
    // version of the key's own package.
    let locator = if strip_pnpm_peer_suffixes(value) == version {
        format!("{key}@{value}")
    } else {
        value.to_string()
    };
    Some(Target {
        name,
        version,
        locator,
    })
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

/// Compares the pnpm lock `before` with the lock `after`, the moves sorted by package, origin,
/// versions and peer context.
///
/// One move gathers every requirement both locks hold, under the same record, group and key, that
/// bound one record before and another record after, of the same real package from the same
/// origin, at versions npm semver orders apart.
/// A record whose key changed, such as a package whose peer context or version moved, holds no
/// requirement of the other lock; an alias retargeted onto another package, a move between two
/// explicit registries, and a change of peer context or build metadata alone move nothing.
/// Neither does a requirement the locks do not prove the same requirement of the same origin:
/// its holder's `resolution` differs or is missing, or one side names its registry and the other
/// does not.
/// Each peer context of a release is its own record, so the moves of two contexts stay apart.
/// A move names the importers among its requirements by the `package.json` that `manifests`
/// captured for each.
///
/// Every record one lock holds and the other does not, by its locator and `resolution`, is a
/// departed or arrived release, labelled `npm` where its resolution establishes a registry origin
/// and unlabelled otherwise.
/// An empty lock, as a lock captured absent is read, holds no record.
///
/// # Errors
///
/// Returns the lock parse error of either side, and [`CoreError::LockUnreadable`] for a lock
/// that lists a key twice ([`lists_a_key_twice`]), or whose record that left or entered the lock
/// names no npm version, such as one a URL or a path keys.
pub(crate) fn compare_lock(
    before: &str,
    after: &str,
    manifests: &FileImages,
) -> Result<LockComparison> {
    let before = Image::read(before)?;
    let after = Image::read(after)?;

    // Group the continuing requirements by the records they moved between
    let mut grouped: BTreeMap<Endpoints<'_>, BTreeSet<MemberRef>> = BTreeMap::new();
    for (requirement, from) in &before.bound {
        let Some(to) = after.bound.get(requirement) else {
            continue;
        };
        if from.release.source.name != to.release.source.name
            || step(&from.release.version, &to.release.version).is_none()
        {
            continue;
        }
        let holder_continues = match &requirement.holder {
            Holder::Importer(_) => true,
            Holder::Snapshot(key) => before
                .holder_resolution(key)
                .is_some_and(|resolution| after.holder_resolution(key) == Some(resolution)),
        };
        // Another explicit registry serves another source, and an unnamed registry beside a
        // named one may too, so only one known origin proves a move.
        if holder_continues
            && same_origin(&from.release.source.origin, &to.release.source.origin) == Some(true)
        {
            grouped
                .entry(Endpoints { from, to })
                .or_default()
                .extend(requirement.member(manifests));
        }
    }

    // Report rows label every origin `npm`, so a package served from two origins shares a label
    let mut origins: BTreeMap<&str, BTreeSet<&Origin>> = BTreeMap::new();
    for Release { source, .. } in before.releases.iter().chain(&after.releases) {
        origins
            .entry(source.name.as_str())
            .or_default()
            .insert(&source.origin);
    }

    let mut ends: Vec<Endpoints<'_>> = Vec::new();
    let mut moves = Vec::new();
    for (endpoints, members) in grouped {
        let Endpoints { from, to } = endpoints;
        let Some(Step { kind, downgrade }) = step(&from.release.version, &to.release.version)
        else {
            continue;
        };
        let name = &from.release.source.name;
        moves.push(LockMove {
            package: PackageId::new(Pnpm::ID, name.clone(), Some(NPM.to_string())),
            from: Version::new(from.release.version.clone()),
            to: Version::new(to.release.version.clone()),
            kind,
            downgrade,
            label_shared: origins
                .get(name.as_str())
                .is_some_and(|origins| origins.len() > 1),
            members: members.into_iter().collect(),
        });
        ends.push(endpoints);
    }
    Ok(LockComparison {
        departed: releases(&before, &after, &ends, |ends| ends.from)?,
        arrived: releases(&after, &before, &ends, |ends| ends.to)?,
        moves,
    })
}

/// The records `image` holds and `other` does not, by locator and `resolution`, each with the
/// indices of the moves in `ends` whose `end` it is.
///
/// # Errors
///
/// Returns [`CoreError::LockUnreadable`] for such a record whose locator names no npm version.
fn releases<'image>(
    image: &Image,
    other: &Image,
    ends: &[Endpoints<'image>],
    end: impl Fn(&Endpoints<'image>) -> &'image Record,
) -> Result<Vec<LockRelease>> {
    let mut releases = Vec::new();
    for (locator, resolution) in &image.records {
        if other.records.get(locator) == Some(resolution) {
            continue;
        }
        let base = strip_pnpm_peer_suffixes(locator);
        // The message quotes nothing from the lock, whose keys may carry credentials.
        let Some((name, version)) =
            split_snapshot_key(base).filter(|(_, version)| version::parse(version).is_some())
        else {
            return Err(CoreError::LockUnreadable(format!(
                "{}: a package that left or entered the lock has no version",
                Pnpm::LOCKFILE
            )));
        };
        let origin = resolution
            .as_ref()
            .and_then(|resolution| origin(base, resolution));
        releases.push(LockRelease {
            package: PackageId::new(Pnpm::ID, name, origin.map(|_| NPM.to_string())),
            version: Version::new(version),
            moves: ends
                .iter()
                .enumerate()
                .filter(|(_, ends)| end(ends).locator == *locator)
                .map(|(index, _)| index)
                .collect(),
        });
    }
    Ok(releases)
}

#[cfg(test)]
mod tests;
