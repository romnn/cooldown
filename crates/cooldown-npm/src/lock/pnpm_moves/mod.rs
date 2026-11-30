//! The comparison of two images of a `pnpm-lock.yaml`: the moves each proven by a requirement
//! both images hold, and whether a package changed versions in a way no proven move accounts for.
//!
//! A requirement is the record that holds it, a workspace importer or one peer context of a
//! resolved package, with the dependency group it is listed under and its declared key.
//! A move is claimed only where one requirement binds one release record of a package in the
//! earlier lock and another release record of that package, from the same origin, in the later
//! one.
//! Pairing departing copies with arriving ones by name, newest version, or count would invent
//! moves between unrelated copies.

use super::bindings::split_snapshot_key;
use super::yarn::tarball_registry;
use super::{
    NodeLock as _, Pnpm, PnpmImporterEntry, PnpmLockDocument, PnpmPackage, PnpmSnapshotsDocument,
    Tolerant, is_workspace_relative, parse_pnpm_document_strict, parse_pnpm_yaml,
    snapshot_edge_target, strip_pnpm_peer_suffixes, yaml::YamlEntries,
};
use crate::registry::NPM;
use crate::version;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{
    FileImages, LockBinding, LockComparison, LockMove, MemberRef, PackageId, RequirementId, Result,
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
    /// The requirement's identity in a report.
    ///
    /// The holder is spelled `importer <path>` or `snapshot <key>`, so an importer path can never
    /// read as a snapshot key, and the slot `<group> <key>`, whose group never holds a space.
    fn id(&self) -> RequirementId {
        let holder = match &self.holder {
            Holder::Importer(path) => format!("importer {path}"),
            Holder::Snapshot(key) => format!("snapshot {key}"),
        };
        RequirementId {
            holder,
            slot: format!("{} {}", self.group, self.key),
        }
    }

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
    /// Each requirement that the lock lists once, under a holder it lists once, bound to a record
    /// the lock lists once.
    bound: BTreeMap<Requirement, Record>,
    /// How many requirement entries spell each locator, ambiguous ones included.
    binders: BTreeMap<String, usize>,
    /// Every release the lock records with an established origin.
    releases: BTreeSet<Release>,
}

impl Image {
    /// Reads the requirements of `content` ([`listed`]) and the releases it records.
    ///
    /// A requirement binds a record only when its value names a registry version whose
    /// `packages:` entry appears exactly once, with an established origin, and whose `snapshots:`
    /// entry, peer context included, appears once, or for a value without peer context not at all.
    /// A requirement listed twice, or under a holder listed twice, binds nothing, since no single
    /// entry answers which record it binds.
    fn read(content: &str) -> Result<Self> {
        let document = parse_pnpm_document_strict(content)?;
        let snapshots: PnpmSnapshotsDocument = parse_pnpm_yaml(content)?;
        let mut origins: BTreeMap<&str, Vec<Option<Origin>>> = BTreeMap::new();
        for (key, package) in document.packages.entries() {
            origins.entry(key).or_default().push(origin(key, package));
        }
        let snapshot_counts = counts(snapshots.snapshots.keys());
        let importer_counts = counts(document.importers.keys());

        // The record each unambiguous requirement binds
        let mut bound = BTreeMap::new();
        let mut binders: BTreeMap<String, usize> = BTreeMap::new();
        for (requirement, values) in listed(&document, &snapshots) {
            let holder_count = match &requirement.holder {
                Holder::Importer(path) => importer_counts.get(path.as_str()),
                Holder::Snapshot(key) => snapshot_counts.get(key.as_str()),
            };
            let targets: Vec<Target> = values
                .iter()
                .filter_map(|value| target(&requirement.key, value))
                .collect();
            for target in &targets {
                *binders.entry(target.locator.clone()).or_default() += 1;
            }
            let ([target], [_], Some(1)) =
                (targets.as_slice(), values.as_slice(), holder_count.copied())
            else {
                continue;
            };
            // The `packages:` entry is the release's record, and a `snapshots:` entry the record
            // of one peer context of it, so a peer-suffixed locator needs its own snapshot.
            let base = format!("{}@{}", target.name, target.version);
            let snapshot_count = snapshot_counts.get(target.locator.as_str()).copied();
            let peer_context = target.locator != base;
            if !matches!((snapshot_count, peer_context), (None, false) | (Some(1), _)) {
                continue;
            }
            let Some([Some(origin)]) = origins.get(base.as_str()).map(Vec::as_slice) else {
                continue;
            };
            let record = Record {
                release: Release {
                    source: Source {
                        name: target.name.clone(),
                        origin: origin.clone(),
                    },
                    version: target.version.clone(),
                },
                locator: target.locator.clone(),
            };
            bound.insert(requirement, record);
        }

        let releases = origins
            .iter()
            .flat_map(|(key, origins)| {
                origins.iter().flatten().filter_map(|origin| {
                    let (name, version) = split_snapshot_key(key)?;
                    Some(Release {
                        source: Source {
                            name: name.to_string(),
                            origin: origin.clone(),
                        },
                        version: version.to_string(),
                    })
                })
            })
            .collect();
        Ok(Self {
            bound,
            binders,
            releases,
        })
    }
}

/// Every requirement entry of a lock, each importer's direct entries and each snapshot's
/// `dependencies` and `optionalDependencies`, with the values its occurrences list.
fn listed<'a>(
    document: &'a PnpmLockDocument,
    snapshots: &'a PnpmSnapshotsDocument,
) -> BTreeMap<Requirement, Vec<&'a str>> {
    let mut listed: BTreeMap<Requirement, Vec<&str>> = BTreeMap::new();
    for (path, importer) in document.importers.entries() {
        let Some(importer) = importer.known() else {
            continue;
        };
        if !is_workspace_relative(path) {
            continue;
        }
        let groups: [(&'static str, &YamlEntries<Tolerant<PnpmImporterEntry>>); 4] = [
            ("dependencies", &importer.dependencies),
            ("devDependencies", &importer.dev_dependencies),
            ("optionalDependencies", &importer.optional_dependencies),
            ("peerDependencies", &importer.peer_dependencies),
        ];
        for (group, entries) in groups {
            for (key, entry) in entries.entries() {
                let Some(value) = entry.known().and_then(|entry| entry.version.as_deref()) else {
                    continue;
                };
                let requirement = Requirement {
                    holder: Holder::Importer(path.to_string()),
                    group,
                    key: key.to_string(),
                };
                listed.entry(requirement).or_default().push(value);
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
                listed.entry(requirement).or_default().push(value);
            }
        }
    }
    listed
}

/// How many times each of `keys` occurs.
fn counts<'a>(keys: impl Iterator<Item = &'a str>) -> BTreeMap<&'a str, usize> {
    let mut counts = BTreeMap::new();
    for key in keys {
        *counts.entry(key).or_default() += 1;
    }
    counts
}

/// The origin the `packages:` entry `key` establishes: the integrity alone, or the integrity with
/// a registry tarball URL of the entry's own release, and `None` for any other resolution.
fn origin(key: &str, package: &Tolerant<PnpmPackage>) -> Option<Origin> {
    let resolution = package.known()?.resolution.as_ref()?;
    if resolution.is_registry() {
        return Some(Origin::ConfiguredRegistry);
    }
    let (name, version) = split_snapshot_key(key)?;
    tarball_registry(name, version, resolution.tarball()?).map(Origin::Registry)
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
/// requirement of the other lock; an alias retargeted onto another package, a change of registry,
/// and a change of peer context or build metadata alone move nothing.
/// Each peer context of a release is its own record, so the moves of two contexts stay apart.
/// An importer's binding names its member by the `package.json` that `manifests` captured for it.
///
/// The comparison is `unpaired` when, for some package from one origin, a release left the lock
/// and another arrived, and one of them is no endpoint of a move.
///
/// # Errors
///
/// Returns the lock parse error of either side.
pub(crate) fn compare_lock(
    before: &str,
    after: &str,
    manifests: &FileImages,
) -> Result<LockComparison> {
    let before = Image::read(before)?;
    let after = Image::read(after)?;

    // Group the continuing requirements by the records they moved between
    let mut grouped: BTreeMap<Endpoints<'_>, Vec<&Requirement>> = BTreeMap::new();
    for (requirement, from) in &before.bound {
        let Some(to) = after.bound.get(requirement) else {
            continue;
        };
        if from.release.source == to.release.source
            && step(&from.release.version, &to.release.version).is_some()
        {
            grouped
                .entry(Endpoints { from, to })
                .or_default()
                .push(requirement);
        }
    }

    // Whether any package moved in a way the moves do not account for
    let endpoints: BTreeSet<&Release> = grouped
        .keys()
        .flat_map(|Endpoints { from, to }| [&from.release, &to.release])
        .collect();
    let departed: BTreeSet<&Release> = before.releases.difference(&after.releases).collect();
    let arrived: BTreeSet<&Release> = after.releases.difference(&before.releases).collect();
    let replaced = |source: &Source| {
        departed.iter().any(|release| &release.source == source)
            && arrived.iter().any(|release| &release.source == source)
    };
    let unpaired = departed
        .iter()
        .chain(&arrived)
        .any(|release| replaced(&release.source) && !endpoints.contains(release));

    // Report rows label every origin `npm`, so a package served from two origins shares a label
    let mut origins: BTreeMap<&str, BTreeSet<&Origin>> = BTreeMap::new();
    for Release { source, .. } in before.releases.iter().chain(&after.releases) {
        origins
            .entry(source.name.as_str())
            .or_default()
            .insert(&source.origin);
    }

    let moves = grouped
        .into_iter()
        .filter_map(|(Endpoints { from, to }, requirements)| {
            let Step { kind, downgrade } = step(&from.release.version, &to.release.version)?;
            let name = &from.release.source.name;
            let mut bindings: Vec<LockBinding> = requirements
                .iter()
                .map(|requirement| LockBinding {
                    requirement: requirement.id(),
                    member: requirement.member(manifests),
                })
                .collect();
            bindings.sort_by(|left, right| left.requirement.cmp(&right.requirement));
            Some(LockMove {
                package: PackageId::new(Pnpm::ID, name.clone(), Some(NPM.to_string())),
                from: Version::new(from.release.version.clone()),
                to: Version::new(to.release.version.clone()),
                kind,
                downgrade,
                whole: before.binders.get(&from.locator) == Some(&bindings.len()),
                label_shared: origins
                    .get(name.as_str())
                    .is_some_and(|origins| origins.len() > 1),
                bindings,
            })
        })
        .collect();
    Ok(LockComparison { moves, unpaired })
}

#[cfg(test)]
mod tests;
