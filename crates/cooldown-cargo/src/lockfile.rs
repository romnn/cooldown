//! Cargo lockfile representation and package-slot projections.

use crate::version;
use cooldown_core::{CoreError, GeneratedMembers, Result, UnjudgedPackage};
use indoc::formatdoc;
use parking_lot::Mutex;
use sha2::{Digest as _, Sha256};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};

/// The `source` string Cargo records for crates.io packages.
pub(crate) const CRATES_IO_SOURCE: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// A source-free package identity used only by compatibility-slot and reference-count projections
/// that Cargo itself expresses by name and version.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct PackageKey {
    /// The crate's package name.
    pub(crate) name: String,
    /// The resolved version.
    pub(crate) version: String,
}

impl PackageKey {
    /// Builds the identity from anything string-like, cloning borrowed inputs.
    pub(crate) fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        PackageKey {
            name: name.into(),
            version: version.into(),
        }
    }
}

/// The equality identity of a Cargo package source.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum SourceIdentity {
    Verbatim(String),
    Git(GitSourceIdentity),
}

/// A parsed git source whose query values are compared without conflating encoded delimiters.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct GitSourceIdentity {
    repository: String,
    query: Vec<(String, Option<String>)>,
    precise: Option<String>,
}

impl SourceIdentity {
    fn from_lock_source(source: &str) -> Self {
        if source.starts_with("git+") {
            SourceIdentity::Git(parse_git_source(source, true))
        } else {
            SourceIdentity::Verbatim(source.to_string())
        }
    }

    fn from_metadata_source(source: &str) -> Self {
        if source.starts_with("git+") {
            SourceIdentity::Git(parse_git_source(source, false))
        } else {
            SourceIdentity::Verbatim(source.to_string())
        }
    }
}

fn parse_git_source(source: &str, decode_lock_query: bool) -> GitSourceIdentity {
    let (without_precise, precise) = source
        .split_once('#')
        .map_or((source, None), |(base, precise)| {
            (base, Some(precise.to_string()))
        });
    let (repository, query) = without_precise
        .split_once('?')
        .map_or((without_precise, ""), |(repository, query)| {
            (repository, query)
        });
    let mut query: Vec<_> = query
        .split('&')
        .filter(|parameter| !parameter.is_empty())
        .map(|parameter| {
            let (key, value) = parameter
                .split_once('=')
                .map_or((parameter, None), |(key, value)| (key, Some(value)));
            let normalize = |value: &str| {
                if decode_lock_query {
                    decode_ascii_percent_escapes(value)
                } else {
                    value.to_string()
                }
            };
            (normalize(key), value.map(normalize))
        })
        .collect();
    query.sort();
    GitSourceIdentity {
        repository: repository.to_string(),
        query,
        precise,
    }
}

fn decode_ascii_percent_escapes(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escaped = bytes
            .get(index..index.saturating_add(3))
            .and_then(|escape| match escape {
                [b'%', high, low] => hex_value(*high)
                    .zip(hex_value(*low))
                    .map(|(high, low)| (high << 4) | low)
                    .filter(u8::is_ascii),
                _ => None,
            });
        if let Some(byte) = escaped {
            decoded.push(byte);
            index += 3;
        } else if let Some(byte) = bytes.get(index) {
            decoded.push(*byte);
            index += 1;
        }
    }
    String::from_utf8(decoded).unwrap_or_else(|_| value.to_string())
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// A `[[package]]` block's complete lockfile identity.
#[derive(Debug, Clone)]
pub struct LockPackageId {
    /// The crate's package name.
    pub name: String,
    /// The resolved version.
    pub version: String,
    /// The package source, absent for path and workspace packages.
    source: Option<String>,
    source_identity: Option<SourceIdentity>,
}

impl LockPackageId {
    /// Builds an identity from a `Cargo.lock` source spelling.
    pub fn new(
        name: impl Into<String>,
        version: impl Into<String>,
        source: Option<impl Into<String>>,
    ) -> Self {
        let source = source.map(Into::into);
        let source_identity = source.as_deref().map(SourceIdentity::from_lock_source);
        LockPackageId {
            name: name.into(),
            version: version.into(),
            source,
            source_identity,
        }
    }

    /// Builds an identity from a `cargo metadata` source spelling.
    pub(crate) fn from_metadata(
        name: impl Into<String>,
        version: impl Into<String>,
        source: Option<impl Into<String>>,
    ) -> Self {
        let source = source.map(Into::into);
        let source_identity = source.as_deref().map(SourceIdentity::from_metadata_source);
        LockPackageId {
            name: name.into(),
            version: version.into(),
            source,
            source_identity,
        }
    }

    /// Returns the source spelling carried by the metadata or lockfile that constructed the ID.
    #[must_use]
    pub fn source(&self) -> Option<&str> {
        self.source.as_deref()
    }
}

impl PartialEq for LockPackageId {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.version == other.version
            && self.source_identity == other.source_identity
    }
}

impl Eq for LockPackageId {}

impl PartialOrd for LockPackageId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for LockPackageId {
    fn cmp(&self, other: &Self) -> Ordering {
        self.name
            .cmp(&other.name)
            .then_with(|| self.version.cmp(&other.version))
            .then_with(|| self.source_identity.cmp(&other.source_identity))
    }
}

impl Hash for LockPackageId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
        self.version.hash(state);
        self.source_identity.hash(state);
    }
}

/// A `(name, major)` compatibility slot in a Cargo lockfile.
pub(crate) type SlotKey = (String, String);

/// Every registry version present in each Cargo compatibility slot.
pub(crate) type LockedSlots = BTreeMap<SlotKey, BTreeSet<String>>;

/// The `Cargo.lock`'s `[[package]]` array, parsed for the before/after version diff and the
/// edge-binding policies.
/// Only the fields those need are read; Cargo owns the canonical format.
#[derive(Clone, Default, serde::Deserialize)]
pub(crate) struct CargoLock {
    #[serde(default)]
    pub(crate) package: Vec<LockPackage>,
}

/// The lockfile fields needed to identify a package and inspect its resolved edges.
#[derive(Clone, serde::Deserialize)]
pub(crate) struct LockPackage {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) version: Option<String>,
    /// The source URL.
    /// Absent for path/workspace members; present for registry and git crates.
    /// Only registry crates have a comparable, fetchable version, so the version diff keeps only
    /// those.
    #[serde(default)]
    pub(crate) source: Option<String>,
    /// The package's resolved dependency entries — `"name"`, `"name x.y.z"` when the lock holds
    /// several versions of the name, or `"name x.y.z (source)"` when several sources coexist.
    /// The version-qualified form is an edge *binding* the edge-policy module inspects and may
    /// rewrite.
    #[serde(default)]
    pub(crate) dependencies: Vec<String>,
}

impl LockPackage {
    /// Returns the package's complete identity when the lock block carries a version.
    pub(crate) fn id(&self) -> Option<LockPackageId> {
        self.version
            .as_ref()
            .map(|version| LockPackageId::new(&self.name, version, self.source.as_deref()))
    }

    /// Whether this locked package came from a registry (crates.io or an alternate registry), the
    /// only source kind whose version the cooldown diff can move and compare.
    /// Git and path/workspace sources are excluded.
    pub(crate) fn is_registry(&self) -> bool {
        self.source
            .as_deref()
            .is_some_and(|source| source.starts_with("registry+"))
    }

    pub(crate) fn is_crates_io(&self) -> bool {
        self.source.as_deref() == Some(CRATES_IO_SOURCE)
    }
}

/// The packages of the lock `content` that come from Git or another registry than crates.io, whose
/// index alone records publish times.
///
/// A package without a source is a workspace member or a path dependency.
pub(crate) fn unjudged(content: &str) -> Result<Vec<UnjudgedPackage>> {
    let lock: CargoLock = toml::from_str(content)
        .map_err(|err| CoreError::LockUnreadable(format!("Cargo.lock: {err}")))?;
    Ok(lock
        .package
        .into_iter()
        .filter(|package| !package.is_crates_io())
        .filter_map(|package| {
            let mut source = package.source?;
            // The path of a private registry can hold a token.
            if !source.starts_with("git+") {
                source = cooldown_core::redact::source_host_label(&source);
            }
            Some(UnjudgedPackage::new(package.name, package.version, &source))
        })
        .collect())
}

/// A source spelling without a git source's `#commit` fragment — the form a dependency entry
/// uses for a git package whose block spells the precise revision.
///
/// Any other source keeps its fragment: Cargo reads only a git source's fragment as the commit,
/// and keeps a registry URL's fragment as part of the URL, so `registry+file:///index#blue` and
/// `registry+file:///index#green` are two registries.
fn without_precise(source: &str) -> &str {
    if !source.starts_with("git+") {
        return source;
    }
    source.split_once('#').map_or(source, |(base, _)| base)
}

/// Whether a dependency entry's `(source)` suffix names a block whose `source` is `block_source`.
///
/// Cargo writes an entry's source without the `#commit` fragment that a git block's `source`
/// carries (`encodable_package_id` encodes `without_precise()`), so both are compared with a git
/// commit stripped.
/// Two blocks that differ only by commit under one base source both match, which leaves the
/// entry ambiguous.
pub(crate) fn entry_source_names(entry_source: &str, block_source: Option<&str>) -> bool {
    block_source.map(without_precise) == Some(without_precise(entry_source))
}

/// Resolves the dependency entries of a lock's packages to the blocks they bind.
///
/// A dependency entry is `"name"` when the name is unique in the lock, `"name x.y.z"` when several
/// versions coexist, and `"name x.y.z (source)"` when several sources do — with a git source
/// spelled *without* the `#commit` the package block carries, so sources are compared with that
/// fragment stripped.
pub(crate) struct EntryIndex<'lock> {
    lock: &'lock CargoLock,
    by_name: HashMap<&'lock str, Vec<usize>>,
}

impl<'lock> EntryIndex<'lock> {
    pub(crate) fn new(lock: &'lock CargoLock) -> Self {
        let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();
        for (index, package) in lock.package.iter().enumerate() {
            by_name
                .entry(package.name.as_str())
                .or_default()
                .push(index);
        }
        EntryIndex { lock, by_name }
    }

    /// The indexes of the blocks `entry` selects.
    ///
    /// A bare entry selects the blocks of its name, a versioned entry those of that name and
    /// version, a source-qualified entry those of that name, version and source.
    fn selected(&self, entry: &str) -> impl Iterator<Item = usize> {
        let (name, remainder) = entry.split_once(' ').unwrap_or((entry, ""));
        let version = remainder
            .split(' ')
            .next()
            .filter(|version| !version.is_empty());
        let source = remainder
            .split_once(" (")
            .and_then(|(_, source)| source.strip_suffix(')'));
        self.by_name
            .get(name)
            .into_iter()
            .flatten()
            .copied()
            .filter(move |&index| {
                self.lock.package.get(index).is_some_and(|package| {
                    version.is_none_or(|version| package.version.as_deref() == Some(version))
                        && source.is_none_or(|source| {
                            entry_source_names(source, package.source.as_deref())
                        })
                })
            })
    }

    /// The index of the one block `entry` selects, or `None` when it selects none or several.
    fn resolve(&self, entry: &str) -> Option<usize> {
        let mut selected = self.selected(entry);
        match (selected.next(), selected.next()) {
            (Some(only), None) => Some(only),
            _ => None,
        }
    }

    /// The blocks `dependent`'s dependency entries select, by crate name, for each name whose
    /// every entry selects exactly one block.
    ///
    /// A name with an entry that selects no block or several is left out, so one resolved entry
    /// beside an ambiguous sibling never reads as the name's only entry.
    pub(crate) fn entry_targets<'dependent>(
        &self,
        dependent: &'dependent LockPackage,
    ) -> BTreeMap<&'dependent str, Vec<LockPackageId>> {
        let mut targets: BTreeMap<&str, Option<Vec<LockPackageId>>> = BTreeMap::new();
        for entry in &dependent.dependencies {
            let name = entry
                .split_once(' ')
                .map_or(entry.as_str(), |(name, _)| name);
            let target = self
                .resolve(entry)
                .and_then(|index| self.lock.package.get(index))
                .and_then(LockPackage::id);
            let selected = targets.entry(name).or_insert_with(|| Some(Vec::new()));
            match (selected.as_mut(), target) {
                (Some(selected), Some(target)) => selected.push(target),
                (_, None) => *selected = None,
                (None, Some(_)) => {}
            }
        }
        targets
            .into_iter()
            .filter_map(|(name, targets)| Some((name, targets?)))
            .collect()
    }
}

/// One resolved dependency edge of a lock.
pub(crate) struct LockEdge<'lock> {
    /// The package whose dependency list carries the entry.
    pub(crate) requirer: &'lock LockPackage,
    /// The block the entry binds.
    pub(crate) endpoint: &'lock LockPackage,
}

/// One dependency an authored local package declares, as the exact node its lock entry binds.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DeclaredEndpoint {
    /// The authored package whose dependency list carries the entry.
    pub(crate) dependent: LockPackageId,
    /// The node the entry binds.
    pub(crate) endpoint: LockPackageId,
}

/// The [`DeclaredEndpoint`]s of one lock (see [`CargoLock::declared_endpoints`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DeclaredEndpoints(BTreeSet<DeclaredEndpoint>);

impl DeclaredEndpoints {
    /// Whether some authored package declares the node `name@version` from the lock `source`.
    pub(crate) fn declares(&self, name: &str, version: &str, source: &str) -> bool {
        let node = LockPackageId::new(name, version, Some(source));
        self.0.iter().any(|declared| declared.endpoint == node)
    }

    /// Whether this lock carries `declared` too: the same dependent binding the same node.
    pub(crate) fn contains(&self, declared: &DeclaredEndpoint) -> bool {
        self.0.contains(declared)
    }

    /// The declarations in their sorted order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &DeclaredEndpoint> {
        self.0.iter()
    }
}

/// The process's recently parsed locks.
static PARSED_LOCKS: ParsedLocks = ParsedLocks::new();

/// Recently parsed locks, keyed by a digest of their text, most recently used last.
///
/// An upgrade parses the same few lock texts over and over: every step reparses the lock it
/// started from, and a refused step restores it byte for byte.
/// A parse is a function of the text alone, so a parsed lock is reused for the same text.
struct ParsedLocks {
    entries: Mutex<VecDeque<ParsedLock>>,
    /// How many texts were parsed rather than reused.
    #[cfg(test)]
    misses: std::sync::atomic::AtomicUsize,
}

struct ParsedLock {
    digest: [u8; 32],
    lock: CargoLock,
}

impl ParsedLocks {
    /// The locks kept; each takes a few megabytes for a large workspace.
    const CAPACITY: usize = 8;

    const fn new() -> Self {
        Self {
            entries: Mutex::new(VecDeque::new()),
            #[cfg(test)]
            misses: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn parse(&self, content: &str) -> Result<CargoLock> {
        let digest: [u8; 32] = Sha256::digest(content.as_bytes()).into();
        {
            let mut entries = self.entries.lock();
            if let Some(position) = entries.iter().position(|entry| entry.digest == digest)
                && let Some(entry) = entries.remove(position)
            {
                let lock = entry.lock.clone();
                entries.push_back(entry);
                return Ok(lock);
            }
        }
        #[cfg(test)]
        self.misses
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let lock: CargoLock = toml::from_str(content)
            .map_err(|err| CoreError::LockUnreadable(format!("Cargo.lock: {err}")))?;
        let mut entries = self.entries.lock();
        if !entries.iter().any(|entry| entry.digest == digest) {
            if entries.len() == Self::CAPACITY {
                entries.pop_front();
            }
            entries.push_back(ParsedLock {
                digest,
                lock: lock.clone(),
            });
        }
        Ok(lock)
    }
}

/// The blocks each walk of [`CargoLock::reachability`] visits, by index into the lock.
struct LockReachability {
    authored: HashSet<usize>,
    generated: HashSet<usize>,
}

impl CargoLock {
    /// Parses the subset of `Cargo.lock` used by the adapter.
    ///
    /// A text parsed earlier in the process is served from [`PARSED_LOCKS`].
    pub(crate) fn parse(content: &str) -> Result<Self> {
        PARSED_LOCKS.parse(content)
    }

    /// Whether the lock carries the crates.io package `name` at exactly `version`.
    pub(crate) fn has_crates_io_package(&self, name: &str, version: &str) -> bool {
        self.package.iter().any(|package| {
            package.name == name
                && package.version.as_deref() == Some(version)
                && package.is_crates_io()
        })
    }

    /// Every dependency the authored local packages declare, each as the exact node its lock entry
    /// binds.
    ///
    /// Every path or workspace package counts except a generated member, whose entries only mirror
    /// what the authored members already reach.
    /// Each entry resolves to one concrete `(name, version, source)`, so a workspace that declares
    /// `syn` 1 while `syn` 2 is only transitive declares the 1.x node alone.
    pub(crate) fn declared_endpoints(&self, generated: &GeneratedMembers) -> DeclaredEndpoints {
        let entries = EntryIndex::new(self);
        let mut endpoints = BTreeSet::new();
        for package in &self.package {
            if package.source.is_some() || generated.contains(&package.name) {
                continue;
            }
            let Some(dependent) = package.id() else {
                continue;
            };
            for entry in &package.dependencies {
                if let Some(endpoint) = entries
                    .resolve(entry)
                    .and_then(|position| self.package.get(position))
                    .and_then(LockPackage::id)
                {
                    endpoints.insert(DeclaredEndpoint {
                        dependent: dependent.clone(),
                        endpoint,
                    });
                }
            }
        }
        DeclaredEndpoints(endpoints)
    }

    /// Every dependency entry of the lock with the block it binds.
    ///
    /// Ambiguous and dangling entries are left out.
    pub(crate) fn edges(&self) -> Vec<LockEdge<'_>> {
        let index = EntryIndex::new(self);
        let entries = &index;
        self.package
            .iter()
            .flat_map(|requirer| {
                requirer.dependencies.iter().filter_map(move |entry| {
                    let endpoint = self.package.get(entries.resolve(entry)?)?;
                    Some(LockEdge { requirer, endpoint })
                })
            })
            .collect()
    }

    /// The lock blocks of the crates.io packages that `later` dropped, from release lines it has no
    /// other version of.
    pub(crate) fn blocks_dropped_by(&self, later: &CargoLock) -> String {
        let kept = later.crates_io_locked_slots();
        let mut blocks = String::new();
        for package in self.package.iter().filter(|package| package.is_crates_io()) {
            let Some(version) = &package.version else {
                continue;
            };
            let slot = (package.name.clone(), version::major_key(version).0);
            if kept.contains_key(&slot) {
                continue;
            }
            let entries: Vec<String> = package
                .dependencies
                .iter()
                .map(|entry| format!(r#""{entry}""#))
                .collect();
            blocks.push_str(&formatdoc! {r#"

                [[package]]
                name = "{name}"
                version = "{version}"
                source = "{CRATES_IO_SOURCE}"
                dependencies = [{entries}]
            "#, name = package.name, entries = entries.join(", ")});
        }
        blocks
    }

    /// Whether the lock is what Cargo made of `candidate` by listing other entries: it has no package
    /// that `candidate` lacks, and every dependency that a package has in both binds the same
    /// packages.
    pub(crate) fn only_completes(&self, candidate: &CargoLock) -> bool {
        let packages = |lock: &CargoLock| -> HashSet<LockPackageId> {
            lock.package.iter().filter_map(LockPackage::id).collect()
        };
        let bindings = |lock: &CargoLock| {
            let mut bindings: HashMap<_, BTreeSet<LockPackageId>> = HashMap::new();
            for LockEdge { requirer, endpoint } in lock.edges() {
                if let (Some(requirer), Some(endpoint)) = (requirer.id(), endpoint.id()) {
                    bindings
                        .entry((requirer, endpoint.name.clone()))
                        .or_default()
                        .insert(endpoint);
                }
            }
            bindings
        };
        let (before, after) = (bindings(candidate), bindings(self));
        packages(self).is_subset(&packages(candidate))
            && before
                .iter()
                .all(|(edge, bound)| after.get(edge).is_none_or(|now| now == bound))
    }

    /// Every crates.io version the lock carries of `name`.
    pub(crate) fn crates_io_versions(&self, name: &str) -> Vec<&str> {
        self.package
            .iter()
            .filter(|package| package.name == name && package.is_crates_io())
            .filter_map(|package| package.version.as_deref())
            .collect()
    }

    /// Returns every registry version grouped by Cargo compatibility slot.
    pub(crate) fn locked_slots(&self) -> LockedSlots {
        self.matching_slots(LockPackage::is_registry)
    }

    /// Returns every crates.io version grouped by Cargo compatibility slot.
    pub(crate) fn crates_io_locked_slots(&self) -> LockedSlots {
        self.matching_slots(LockPackage::is_crates_io)
    }

    /// Returns every crates.io version in each compatibility slot ([`LockedVersions`]).
    pub(crate) fn crates_io_locked_versions(&self) -> LockedVersions {
        LockedVersions(self.crates_io_locked_slots())
    }

    /// The `(name, version)` crates.io packages only the `generated` workspace members reach
    /// along the lock's own dependency lists — the lock-text twin of
    /// [`ResolvedGraph::nodes_reached_only_via_generated`](crate::cargocmd::ResolvedGraph::nodes_reached_only_via_generated),
    /// for judging a mutation against the journaled lock it started from without a graph read.
    /// The walks start from the `authored` and `generated` member identities the graph
    /// established (a source-less block is not necessarily a member: an external path package
    /// is one too, and is only ever an intermediate node here).
    pub(crate) fn reached_only_via(
        &self,
        authored: &[LockPackageId],
        generated: &[LockPackageId],
    ) -> BTreeSet<(String, String)> {
        let walk = self.reachability(authored, generated);
        self.package
            .iter()
            .enumerate()
            .filter(|(index, package)| {
                package.is_crates_io()
                    && !walk.authored.contains(index)
                    && walk.generated.contains(index)
            })
            .filter_map(|(_, package)| {
                package
                    .version
                    .clone()
                    .map(|version| (package.name.clone(), version))
            })
            .collect()
    }

    /// The crates.io versions the authored members reach each crate at, keyed by name — the
    /// lines a projection is meant to mirror.
    pub(crate) fn authored_crates_io_versions(
        &self,
        authored: &[LockPackageId],
        generated: &[LockPackageId],
    ) -> BTreeMap<String, Vec<String>> {
        let walk = self.reachability(authored, generated);
        let mut versions: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (index, package) in self.package.iter().enumerate() {
            if package.is_crates_io()
                && walk.authored.contains(&index)
                && let Some(version) = &package.version
            {
                versions
                    .entry(package.name.clone())
                    .or_default()
                    .push(version.clone());
            }
        }
        versions
    }

    /// Walks the lock's dependency lists twice: from the authored members without stepping
    /// through a generated one, and from the generated members alone.
    fn reachability(
        &self,
        authored: &[LockPackageId],
        generated: &[LockPackageId],
    ) -> LockReachability {
        let entries = EntryIndex::new(self);
        let members_of = |identities: &[LockPackageId]| -> Vec<usize> {
            self.package
                .iter()
                .enumerate()
                .filter(|(_, package)| {
                    package.source.is_none()
                        && identities.iter().any(|id| {
                            id.name == package.name
                                && Some(id.version.as_str()) == package.version.as_deref()
                        })
                })
                .map(|(index, _)| index)
                .collect()
        };
        let generated_indices: HashSet<usize> = members_of(generated).into_iter().collect();
        let walk = |from: Vec<usize>, skip_generated: bool| -> HashSet<usize> {
            let mut seen = HashSet::new();
            let mut queue = from;
            while let Some(index) = queue.pop() {
                let Some(package) = self.package.get(index) else {
                    continue;
                };
                if !seen.insert(index) || (skip_generated && generated_indices.contains(&index)) {
                    continue;
                }
                queue.extend(
                    package
                        .dependencies
                        .iter()
                        .filter_map(|entry| entries.resolve(entry)),
                );
            }
            seen
        };
        LockReachability {
            authored: walk(members_of(authored), true),
            generated: walk(generated_indices.iter().copied().collect(), false),
        }
    }

    fn matching_slots(&self, include: impl Fn(&LockPackage) -> bool) -> LockedSlots {
        let mut slots = BTreeMap::new();
        for package in &self.package {
            let (Some(version), true) = (package.version.as_deref(), include(package)) else {
                continue;
            };
            slots
                .entry((package.name.clone(), version::major_key(version).0))
                .or_insert_with(BTreeSet::new)
                .insert(version.to_string());
        }
        slots
    }
}

/// The crates.io versions a lock holds, by `(name, major_key)` slot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LockedVersions(LockedSlots);

impl LockedVersions {
    /// The highest version in `slot`.
    pub(crate) fn highest(&self, slot: &SlotKey) -> Option<&str> {
        self.0
            .get(slot)?
            .iter()
            .max_by(|left, right| version::compare(left, right))
            .map(String::as_str)
    }

    /// Whether `slot` holds `version`.
    pub(crate) fn holds(&self, slot: &SlotKey, version: &str) -> bool {
        self.0
            .get(slot)
            .is_some_and(|versions| versions.contains(version))
    }

    /// Whether `slot` holds any version.
    pub(crate) fn has_slot(&self, slot: &SlotKey) -> bool {
        self.0.contains_key(slot)
    }
}

/// One planned node move for [`rewrite_planned_nodes`]: the crates.io package `name` currently
/// locked at `from`, to be seeded at `to`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedNodeMove {
    pub(crate) name: String,
    pub(crate) from: String,
    pub(crate) to: String,
}

/// Rewrites each moved node's `[[package]]` block in the raw lock text so a single resolver
/// reconcile can land a co-moving family atomically: the `version` field becomes the target, and
/// the now-wrong `checksum` and stale `dependencies` array are dropped for the resolver to refill
/// from the target's real manifest. Every other byte is preserved.
///
/// Only crates.io blocks are touched, matched by exact `(name, from)`. Returns `None` — atomicity
/// abstains — when any move's block is missing, so a half-rewritten seed never reaches the
/// resolver.
pub(crate) fn rewrite_planned_nodes(lock_text: &str, moves: &[PlannedNodeMove]) -> Option<String> {
    // Parse once to locate each move's block by identity; the surgery itself stays line-based so
    // untouched blocks survive byte-identical.
    let mut remaining: Vec<&PlannedNodeMove> = moves.iter().collect();
    let mut output = String::with_capacity(lock_text.len());
    let mut lines = lock_text.lines().peekable();
    while let Some(line) = lines.next() {
        output.push_str(line);
        output.push('\n');
        if line.trim() != "[[package]]" {
            continue;
        }
        // Collect the block up to the next section header or EOF and decide whether it is a
        // moved node before emitting it. Any `[`-led line ends the block — not just the next
        // `[[package]]`: cargo serializes `[[patch.unused]]` entries (which carry their own
        // `version = "…"` fields) after the last package, and absorbing one into that package's
        // block would let the rewrite below corrupt it.
        let mut block: Vec<&str> = Vec::new();
        while let Some(&next) = lines.peek() {
            if next.trim_start().starts_with('[') {
                break;
            }
            block.push(next);
            lines.next();
        }
        let field = |key: &str| {
            block.iter().find_map(|entry| {
                entry
                    .strip_prefix(&format!(r#"{key} = ""#))
                    .and_then(|rest| rest.strip_suffix('"'))
            })
        };
        let matched = field("name")
            .zip(field("version"))
            .and_then(|(name, version)| {
                (field("source") == Some(CRATES_IO_SOURCE))
                    .then(|| {
                        remaining
                            .iter()
                            .position(|planned| planned.name == name && planned.from == version)
                    })
                    .flatten()
            });
        let Some(index) = matched else {
            for entry in block {
                output.push_str(entry);
                output.push('\n');
            }
            continue;
        };
        let planned = remaining.swap_remove(index);
        let mut in_dependencies = false;
        for entry in block {
            if in_dependencies {
                if entry.trim_start().starts_with(']') {
                    in_dependencies = false;
                }
                continue;
            }
            if entry.starts_with("checksum = ") || entry.trim() == "dependencies = []" {
                continue;
            }
            if entry.starts_with("dependencies = [") {
                in_dependencies = true;
                continue;
            }
            if entry.starts_with(r#"version = ""#) {
                output.push_str(r#"version = ""#);
                output.push_str(&planned.to);
                output.push_str("\"\n");
                continue;
            }
            output.push_str(entry);
            output.push('\n');
        }
    }
    remaining.is_empty().then_some(output)
}

#[cfg(test)]
mod tests {
    use super::LockPackageId;
    use super::{CargoLock, ParsedLocks, PlannedNodeMove, rewrite_planned_nodes};
    use color_eyre::eyre;
    use indoc::{formatdoc, indoc};
    use std::sync::atomic::Ordering;

    /// A Git crate and one from another registry are named with their source, and neither a
    /// workspace member nor a crate from crates.io is.
    #[test]
    fn packages_without_a_known_registry_are_unjudged() -> eyre::Result<()> {
        let lock = indoc::indoc! {r#"
            version = 4

            [[package]]
            name = "app"
            version = "0.1.0"

            [[package]]
            name = "itoa"
            version = "1.0.15"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "kit"
            version = "0.1.0"
            source = "git+https://user:secret@git.example/kit#0123abc"

            [[package]]
            name = "corp"
            version = "2.0.0"
            source = "sparse+https://crates.corp.example/SECRET/index/"
        "#};

        let unjudged = super::unjudged(lock)?;

        let named: Vec<_> = unjudged
            .iter()
            .map(|package| (&*package.name, package.version.as_deref(), &*package.source))
            .collect();
        assert_eq!(
            named,
            [
                ("kit", Some("0.1.0"), "git+https://git.example/kit#REDACTED"),
                ("corp", Some("2.0.0"), "sparse:crates.corp.example"),
            ]
        );
        Ok(())
    }

    /// A lock text parsed before is reused, while a text of the same length that differs in one
    /// version is parsed on its own.
    #[test]
    fn a_parsed_lock_is_reused_for_the_same_text_only() -> eyre::Result<()> {
        let locks = ParsedLocks::new();
        let lock = |version: &str| {
            formatdoc! {r#"
                version = 4

                [[package]]
                name = "dep"
                version = "{version}"
            "#}
        };
        let version = |lock: &CargoLock| {
            lock.package
                .first()
                .and_then(|package| package.version.clone())
        };

        // The same text twice
        let first = locks.parse(&lock("1.0.0"))?;
        let again = locks.parse(&lock("1.0.0"))?;
        assert_eq!(locks.misses.load(Ordering::Relaxed), 1);
        assert_eq!(version(&again), version(&first));

        // Another text of the same length
        let other = locks.parse(&lock("1.0.1"))?;
        assert_eq!(locks.misses.load(Ordering::Relaxed), 2);
        assert_eq!(version(&other).as_deref(), Some("1.0.1"));
        Ok(())
    }

    /// `app → mid → dep 0.14` beside the generated hack's own `dep 0.13`, `dep 0.14`, and
    /// `orphan` entries; an external *path* namesake `hack 0.2.0` and a git `bridge` (qualified
    /// against a registry namesake, and spelled without the block's `#commit`) both still need
    /// `dep 0.13`.
    const HAKARI_LOCK: &str = indoc! {r#"
        version = 4

        [[package]]
        name = "app"
        version = "0.1.0"
        dependencies = [
         "bridge 1.0.0 (git+https://example.com/bridge)",
         "hack 0.1.0",
         "hack 0.2.0",
         "mid",
        ]

        [[package]]
        name = "hack"
        version = "0.1.0"
        dependencies = [
         "dep 0.13.0",
         "dep 0.14.0",
         "orphan",
        ]

        [[package]]
        name = "hack"
        version = "0.2.0"
        dependencies = [
         "dep 0.13.0",
        ]

        [[package]]
        name = "bridge"
        version = "1.0.0"
        source = "git+https://example.com/bridge#abcdef0123456789"
        dependencies = [
         "dep 0.13.0",
        ]

        [[package]]
        name = "bridge"
        version = "1.0.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"

        [[package]]
        name = "mid"
        version = "1.0.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"
        dependencies = [
         "dep 0.14.0",
        ]

        [[package]]
        name = "dep"
        version = "0.13.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"

        [[package]]
        name = "dep"
        version = "0.14.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"

        [[package]]
        name = "orphan"
        version = "2.0.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"
    "#};

    fn member(name: &str, version: &str) -> LockPackageId {
        LockPackageId::new(name, version, None::<&str>)
    }

    /// The lock-text reachability agrees with the graph's: only the orphan is projection-only,
    /// since the path namesake and the git bridge — authored reaches, neither a generated member
    /// — still need `dep 0.13`; both lines are authored; without a generated member nothing is
    /// projection-only. Without those two requirers the hack alone holds `dep 0.13`.
    #[test]
    fn lock_reachability_separates_projection_only_nodes() {
        let lock = CargoLock::parse(HAKARI_LOCK).expect("lock parses");
        let authored = [member("app", "0.1.0")];
        let generated = [member("hack", "0.1.0")];
        let only_via_hack: Vec<(String, String)> = lock
            .reached_only_via(&authored, &generated)
            .into_iter()
            .collect();
        assert_eq!(only_via_hack, [("orphan".to_string(), "2.0.0".to_string())]);
        let lines = lock.authored_crates_io_versions(&authored, &generated);
        assert_eq!(
            lines.get("dep").map(Vec::as_slice),
            Some(["0.13.0".to_string(), "0.14.0".to_string()].as_slice())
        );
        assert!(!lines.contains_key("orphan"));
        assert!(lock.reached_only_via(&authored, &[]).is_empty());

        let pruned = HAKARI_LOCK
            .replace(" \"bridge 1.0.0 (git+https://example.com/bridge)\",\n", "")
            .replace(" \"hack 0.2.0\",\n", "");
        let lock = CargoLock::parse(&pruned).expect("pruned lock parses");
        let only_via_hack: Vec<(String, String)> = lock
            .reached_only_via(&authored, &generated)
            .into_iter()
            .collect();
        assert_eq!(
            only_via_hack,
            [
                ("dep".to_string(), "0.13.0".to_string()),
                ("orphan".to_string(), "2.0.0".to_string()),
            ]
        );
    }

    const FAMILY_LOCK: &str = indoc! {r#"
        version = 4

        [[package]]
        name = "app"
        version = "0.1.0"
        dependencies = [
         "icu_normalizer",
        ]

        [[package]]
        name = "icu_normalizer"
        version = "2.3.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"
        checksum = "aa"
        dependencies = [
         "icu_normalizer_data",
         "icu_provider",
        ]

        [[package]]
        name = "icu_normalizer_data"
        version = "2.3.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"
        checksum = "bb"

        [[package]]
        name = "icu_provider"
        version = "2.3.1"
        source = "registry+https://github.com/rust-lang/crates.io-index"
        checksum = "cc"
        dependencies = []
    "#};

    /// The atomic seed: every moved node's version is rewritten while its stale checksum and
    /// dependency edges are dropped for the reconcile to refill; untouched blocks (the `app`
    /// workspace member here) survive byte-identical.
    #[test]
    fn rewrite_planned_nodes_seeds_targets_and_drops_stale_fields() {
        let moves = [
            PlannedNodeMove {
                name: "icu_normalizer".to_string(),
                from: "2.3.0".to_string(),
                to: "2.2.0".to_string(),
            },
            PlannedNodeMove {
                name: "icu_normalizer_data".to_string(),
                from: "2.3.0".to_string(),
                to: "2.2.0".to_string(),
            },
            PlannedNodeMove {
                name: "icu_provider".to_string(),
                from: "2.3.1".to_string(),
                to: "2.2.0".to_string(),
            },
        ];

        let seeded = rewrite_planned_nodes(FAMILY_LOCK, &moves).expect("all moves present");

        let expected = indoc! {r#"
            version = 4

            [[package]]
            name = "app"
            version = "0.1.0"
            dependencies = [
             "icu_normalizer",
            ]

            [[package]]
            name = "icu_normalizer"
            version = "2.2.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "icu_normalizer_data"
            version = "2.2.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "icu_provider"
            version = "2.2.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"
        "#};
        assert_eq!(seeded, expected);
    }

    /// A `[[patch.unused]]` tail (cargo serializes it after the last package, with its own
    /// `version` field) must not be absorbed into the preceding package's block: when that
    /// package is a seeded move, absorption would rewrite the patch record's version too.
    #[test]
    fn rewrite_planned_nodes_leaves_trailing_sections_untouched() {
        let lock = indoc! {r#"
            version = 4

            [[package]]
            name = "icu_provider"
            version = "2.3.1"
            source = "registry+https://github.com/rust-lang/crates.io-index"
            checksum = "cc"

            [[patch.unused]]
            name = "shadow"
            version = "9.9.9"
        "#};
        let moves = [PlannedNodeMove {
            name: "icu_provider".to_string(),
            from: "2.3.1".to_string(),
            to: "2.2.0".to_string(),
        }];

        let seeded = rewrite_planned_nodes(lock, &moves).expect("the move is present");

        let expected = indoc! {r#"
            version = 4

            [[package]]
            name = "icu_provider"
            version = "2.2.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[patch.unused]]
            name = "shadow"
            version = "9.9.9"
        "#};
        assert_eq!(seeded, expected);
    }

    /// A move whose node is absent aborts the whole seed: a partially seeded family handed to the
    /// resolver would be indistinguishable from a legitimate half-landed state.
    #[test]
    fn rewrite_planned_nodes_abstains_when_a_move_is_missing() {
        let moves = [PlannedNodeMove {
            name: "icu_normalizer".to_string(),
            from: "9.9.9".to_string(),
            to: "2.2.0".to_string(),
        }];
        assert_eq!(rewrite_planned_nodes(FAMILY_LOCK, &moves), None);
    }

    /// Only crates.io blocks are seeded; a same-name node from another source never matches.
    #[test]
    fn rewrite_planned_nodes_ignores_non_registry_blocks() {
        let lock = indoc! {r#"
            version = 4

            [[package]]
            name = "twin"
            version = "1.0.0"
            source = "git+https://example.com/twin#abcdef"
        "#};
        let moves = [PlannedNodeMove {
            name: "twin".to_string(),
            from: "1.0.0".to_string(),
            to: "0.9.0".to_string(),
        }];
        assert_eq!(rewrite_planned_nodes(lock, &moves), None);
    }

    /// A lock of `app`, whose entries are `app`, and the crates.io `packages` given as
    /// `(name, version, entries)`.
    fn lock_of(app: &[&str], packages: &[(&str, &str, &[&str])]) -> eyre::Result<CargoLock> {
        let entries = |entries: &[&str]| -> String {
            let quoted: Vec<_> = entries
                .iter()
                .map(|entry| format!(r#""{entry}""#))
                .collect();
            quoted.join(", ")
        };
        let mut text = formatdoc! {r#"
            version = 4

            [[package]]
            name = "app"
            version = "0.1.0"
            dependencies = [{}]
        "#, entries(app)};
        for (name, version, dependencies) in packages {
            text.push_str(&formatdoc! {r#"

                [[package]]
                name = "{name}"
                version = "{version}"
                source = "registry+https://github.com/rust-lang/crates.io-index"
                dependencies = [{}]
            "#, entries(dependencies)});
        }
        Ok(CargoLock::parse(&text)?)
    }

    /// Only a release line that the later lock has no version of is offered back, so a package that
    /// moved within its line is not.
    #[test]
    fn a_dropped_release_line_keeps_its_block() -> eyre::Result<()> {
        let before = lock_of(
            &["derive 0.28.1", "moved"],
            &[
                ("derive", "0.26.4", &[]),
                ("derive", "0.28.1", &["syn"]),
                ("moved", "1.0.0", &[]),
                ("syn", "2.0.0", &[]),
            ],
        )?;
        let after = lock_of(
            &["derive", "moved"],
            &[
                ("derive", "0.26.4", &[]),
                ("moved", "1.1.0", &[]),
                ("syn", "2.0.0", &[]),
            ],
        )?;
        assert_eq!(
            before.blocks_dropped_by(&after),
            indoc! {r#"

                [[package]]
                name = "derive"
                version = "0.28.1"
                source = "registry+https://github.com/rust-lang/crates.io-index"
                dependencies = ["syn"]
            "#}
        );
        Ok(())
    }

    /// Cargo may list other entries where a binding changes the features of a package, but not bind
    /// an entry elsewhere or bring a package of its own.
    #[test]
    fn a_completed_lock_moves_no_binding_and_brings_no_package() -> eyre::Result<()> {
        let nix = |older: &'static [&'static str], newer: &'static [&'static str], extra| {
            let mut packages: Vec<(&str, &str, &[&str])> = vec![
                ("nix", "0.30.1", older),
                ("nix", "0.32.0", newer),
                ("memoffset", "0.9.1", &[]),
                ("wide", "1.0.0", &["nix 0.32.0"]),
            ];
            packages.extend(extra);
            packages
        };
        let app = ["nix 0.30.1", "wide"];
        let candidate = lock_of(&app, &nix(&["memoffset"], &[], None))?;
        let completed = lock_of(&app, &nix(&[], &["memoffset"], None))?;
        assert!(completed.only_completes(&candidate));

        let rebound = lock_of(&["nix 0.32.0", "wide"], &nix(&[], &["memoffset"], None))?;
        assert!(!rebound.only_completes(&candidate));
        let young: (&str, &str, &[&str]) = ("young", "1.0.0", &[]);
        let grown = lock_of(&app, &nix(&[], &["memoffset", "young"], Some(young)))?;
        assert!(!grown.only_completes(&candidate));
        Ok(())
    }

    #[test]
    fn git_source_identity_joins_metadata_and_lock_spellings() {
        let metadata = LockPackageId::from_metadata(
            "ort",
            "1.0.0",
            Some("git+https://example.com/ort?branch=chore/ort-rc-12#abcdef"),
        );
        let lock = LockPackageId::new(
            "ort",
            "1.0.0",
            Some("git+https://example.com/ort?branch=chore%2Fort-rc-12#abcdef"),
        );

        assert_eq!(metadata, lock);
        assert_eq!(
            lock.source(),
            Some("git+https://example.com/ort?branch=chore%2Fort-rc-12#abcdef")
        );
    }

    #[test]
    fn git_source_identity_decodes_only_the_lock_query_representation() {
        let metadata = LockPackageId::from_metadata(
            "ort",
            "1.0.0",
            Some("git+https://example.com/ort?branch=foo%2Fbar&rev=a%26b%3Dc#abcdef"),
        );
        let lock = LockPackageId::new(
            "ort",
            "1.0.0",
            Some("git+https://example.com/ort?branch=foo%252Fbar&rev=a%2526b%253Dc#abcdef"),
        );

        assert_eq!(metadata, lock);
        assert_ne!(
            metadata,
            LockPackageId::new(
                "ort",
                "1.0.0",
                Some("git+https://example.com/ort?branch=foo%2Fbar&rev=a%26b%3Dc#abcdef"),
            ),
            "a lock spelling is decoded exactly once"
        );
    }

    #[test]
    fn source_distinct_packages_remain_distinct() {
        let registry = LockPackageId::new(
            "twin",
            "1.0.0",
            Some("registry+https://github.com/rust-lang/crates.io-index"),
        );
        let git = LockPackageId::new("twin", "1.0.0", Some("git+https://example.com/twin#abcdef"));

        assert_ne!(registry, git);
    }
}
