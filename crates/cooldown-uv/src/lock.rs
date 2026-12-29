//! `uv.lock` parsing. Modern uv.lock (revision ≥ 3) records an `upload-time` per wheel/sdist, so
//! the lock itself usually supplies the publish instant — `PyPI` is only a fallback for older locks,
//! non-registry sources, and indexes that omit the field.

use crate::artifact::{artifact_id_from_url, newest_or_none, published_at_for_artifacts};
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{ArtifactId, CoreError, PackageId, RawArtifact, UnjudgedPackage};
use jiff::Timestamp;
use std::collections::{BTreeMap, HashMap, HashSet};

/// The `[package.source]` table — where uv resolved a package from.
///
/// Each variant field is the URL or path for one source kind; at most one is set
/// for a given package. A registry source is an installable PyPI-style index;
/// the `virtual`/`editable` markers identify the workspace root project itself.
///
/// Two sources are equal when every recorded field is, which is how a dependency entry's
/// `source` names the package it binds.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize)]
pub struct Source {
    /// The index URL when the package comes from a package registry (e.g. PyPI).
    #[serde(default)]
    pub registry: Option<String>,
    /// The marker for a `virtual` workspace member (the root project, not installed).
    #[serde(default, rename = "virtual")]
    pub r#virtual: Option<String>,
    /// The path for an `editable` install (the root project in editable mode).
    #[serde(default)]
    pub editable: Option<String>,
    /// The path for a local directory source.
    #[serde(default)]
    pub directory: Option<String>,
    /// The path for a local archive source — a wheel or sdist file rather than a directory.
    #[serde(default)]
    pub path: Option<String>,
    /// The repository URL for a git source.
    #[serde(default)]
    pub git: Option<String>,
    /// The archive URL for a direct URL source.
    #[serde(default)]
    pub url: Option<String>,
    /// The directory within a direct URL source's archive that holds the package.
    #[serde(default)]
    pub subdirectory: Option<String>,
}

impl Source {
    /// Returns `true` if the package was resolved from a package registry.
    ///
    /// Only registry packages have a meaningful PyPI publish time, so this gates
    /// which dependencies the adapter considers for a cooldown verdict.
    #[must_use]
    pub fn is_registry(&self) -> bool {
        self.registry.is_some()
    }

    /// Returns `true` if this source marks the workspace root project.
    ///
    /// The root is either a `virtual` member or an `editable` install; it is
    /// never a cooldown candidate but its dependency list defines the direct set.
    #[must_use]
    pub fn is_root(&self) -> bool {
        self.r#virtual.is_some() || self.editable.is_some()
    }

    /// Returns `true` if this source is the *project's own* package — its `virtual`/`editable` path
    /// points at `.`. Distinguishes the project from local path dependencies, which are also
    /// `editable` but point at sibling directories (`../other`). Used to name the project package.
    #[must_use]
    pub fn is_project_root(&self) -> bool {
        let at_dot = |path: &Option<String>| {
            path.as_deref()
                .is_some_and(|value| value == "." || value.is_empty())
        };
        at_dot(&self.r#virtual) || at_dot(&self.editable)
    }
}

/// A single distribution file (a wheel or sdist) recorded under a [`Package`].
///
/// The URL is parsed to derive a stable artifact identity, and the publish instant is parsed for
/// cooldown evaluation. Other recorded file metadata remains ignored.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct File {
    /// The file URL recorded in the lock, used to derive a stable artifact identity.
    #[serde(default)]
    pub url: Option<String>,
    /// The `upload-time` field (RFC 3339), present in uv.lock revision ≥ 3.
    ///
    /// `None` for older locks or indexes that omit it; parsed lazily by
    /// [`Package::newest_upload_time`].
    #[serde(default, rename = "upload-time")]
    pub upload_time: Option<String>,
    /// The file's content hash (`sha256:…`), which tells a rebuilt archive at an unchanged path
    /// or URL from the one it replaced.
    #[serde(default)]
    pub hash: Option<String>,
}

/// A single entry in a package's dependency list: a reference to the locked package it binds, and
/// what the entry requires of it.
///
/// uv writes the reference's `version` and `source` only when the name alone does not identify
/// one locked package, as when a package is locked at one version per fork.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Dep {
    /// The depended-on package name, PEP 503-normalised by uv.
    pub name: String,
    /// The referenced package's version, when the name alone does not identify it.
    #[serde(default)]
    pub version: Option<String>,
    /// The referenced package's source, when the name alone does not identify it.
    #[serde(default)]
    pub source: Option<Source>,
    /// The extras of the referenced package the entry requests.
    #[serde(default)]
    pub extra: Vec<String>,
    /// The environment marker gating the entry, as uv recorded it.
    #[serde(default)]
    pub marker: Option<String>,
}

/// A `[package.metadata] requires-dist` entry: a declared requirement *with* its version specifier —
/// the constraint the package author wrote (e.g. `protobuf==6.33.5`). Distinct from [`Dep`], the
/// resolved graph edge, which records only the name (the specifier is dropped post-resolution).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct DepSpec {
    /// The depended-on package name, PEP 503-normalised by uv.
    pub name: String,
    /// The declared version specifier (e.g. `"==6.33.5"`, `">=1,<2"`); `None` when unconstrained.
    #[serde(default)]
    pub specifier: Option<String>,
    /// The environment marker gating the requirement (`sys_platform == 'darwin'`), verbatim, when
    /// the author wrote one.
    #[serde(default)]
    pub marker: Option<String>,
}

/// A package's `[package.metadata]` table. Carries `requires-dist`, the declared requirements whose
/// version specifiers the resolved [`dependencies`](Package::dependencies) edges drop — the only
/// place the lock records that, say, a requirer pinned a transitive dep `==`.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct Metadata {
    /// `requires-dist` — the package's declared dependencies with their version specifiers.
    #[serde(default, rename = "requires-dist")]
    pub requires_dist: Vec<DepSpec>,
}

/// One `[[package]]` entry in `uv.lock` — a resolved node in the dependency graph.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Package {
    /// The PEP 503-normalised package name.
    pub name: String,
    /// The resolved version; `None` for some non-registry sources (e.g. the root).
    #[serde(default)]
    pub version: Option<String>,
    /// Where uv resolved this package from; `None` is treated as non-registry.
    #[serde(default)]
    pub source: Option<Source>,
    /// `resolution-markers`: the forks of the resolution this package was locked in, empty for a
    /// package locked once for every fork.
    #[serde(default, rename = "resolution-markers")]
    pub resolution_markers: Vec<String>,
    /// The package's runtime dependency edges (`[[package.dependencies]]`).
    #[serde(default)]
    pub dependencies: Vec<Dep>,
    /// `[package.dev-dependencies]` — PEP 735 groups (e.g. `dev = [...]`), keyed by group name.
    #[serde(default, rename = "dev-dependencies")]
    pub dev_dependencies: std::collections::HashMap<String, Vec<Dep>>,
    /// `[package.optional-dependencies]` — extras, keyed by extra name.
    #[serde(default, rename = "optional-dependencies")]
    pub optional_dependencies: std::collections::HashMap<String, Vec<Dep>>,
    /// `[package.metadata]` — the declared requirements (with version specifiers), the source for
    /// the graph *ceiling* that the resolved `dependencies` edges cannot express.
    #[serde(default)]
    pub metadata: Option<Metadata>,
    /// The source distribution, if the resolution includes one.
    #[serde(default)]
    pub sdist: Option<File>,
    /// The resolved wheel files (one per selected platform/Python tag).
    #[serde(default)]
    pub wheels: Vec<File>,
}

pub(crate) fn alternate_index(source: Option<&Source>) -> Option<&str> {
    source?
        .registry
        .as_deref()
        .filter(|url| !crate::pypi::is_pypi_index(url))
}

impl Package {
    pub(crate) fn alternate_index(&self) -> Option<&str> {
        alternate_index(self.source.as_ref())
    }

    pub(crate) fn registry_id(&self) -> PackageId {
        PackageId::new(crate::UV_ID, &self.name, Some(crate::pypi::PYPI.to_owned()))
            .with_index(self.alternate_index())
    }

    pub(crate) fn registry_version(&self) -> Option<&str> {
        self.source.as_ref()?.registry.as_ref()?;
        self.version.as_deref()
    }

    /// Whether an index serves this release without any upload time.
    ///
    /// A local folder is no such index: uv applies no cutoff to its files.
    pub(crate) fn undated(&self) -> bool {
        let served = (self.source.as_ref())
            .and_then(|source| source.registry.as_deref())
            .is_some_and(|index| index.starts_with("https://") || index.starts_with("http://"));
        let mut files = self.sdist.iter().chain(&self.wheels).peekable();
        served && files.peek().is_some() && files.all(|file| file.upload_time.is_none())
    }

    /// Yields every declared direct dependency: normal + dev-group + optional-extra.
    pub(crate) fn declared(&self) -> impl Iterator<Item = &Dep> {
        self.dependencies
            .iter()
            .chain(self.dev_dependencies.values().flatten())
            .chain(self.optional_dependencies.values().flatten())
    }
}

impl Package {
    /// The locked artifact identities this package resolved to in the current environment.
    ///
    /// When uv records wheels, they represent the environment-specific install set, so they take
    /// precedence over the sdist fallback. Only when no wheels are present do we fall back to the
    /// sdist identity.
    #[must_use]
    pub fn artifact_ids(&self) -> Vec<ArtifactId> {
        let mut ids = Vec::new();
        for artifact in self.selected_raw_artifacts() {
            if !ids.contains(&artifact.id) {
                ids.push(artifact.id);
            }
        }
        ids
    }

    /// The locked artifacts recorded for this package, each with its upload time when known.
    #[must_use]
    pub fn raw_artifacts(&self) -> Vec<RawArtifact> {
        self.file_artifacts().collect()
    }

    /// Newest upload time across this package's files, or `None` if any selected file lacks one
    /// (conservative — a partially-known release is never treated as mature).
    #[must_use]
    pub fn newest_upload_time(&self) -> Option<Timestamp> {
        newest_or_none(self.file_artifacts().map(|artifact| artifact.published_at))
    }

    /// Newest upload time across the selected artifact identities, or across all files when
    /// `artifacts` is empty.
    ///
    /// `None` when `artifacts` names an identity this package does not record.
    #[must_use]
    pub fn published_at_for_artifacts(&self, artifacts: &[ArtifactId]) -> Option<Timestamp> {
        published_at_for_artifacts(&self.raw_artifacts(), artifacts)
    }

    fn selected_raw_artifacts(&self) -> impl Iterator<Item = RawArtifact> + '_ {
        self.selected_files().filter_map(File::raw_artifact)
    }

    fn selected_files(&self) -> Box<dyn Iterator<Item = &File> + '_> {
        if self.wheels.is_empty() {
            Box::new(self.sdist.iter())
        } else {
            Box::new(self.wheels.iter())
        }
    }

    fn file_artifacts(&self) -> impl Iterator<Item = RawArtifact> + '_ {
        self.sdist
            .iter()
            .chain(self.wheels.iter())
            .filter_map(File::raw_artifact)
    }
}

impl File {
    fn raw_artifact(&self) -> Option<RawArtifact> {
        let id = self.url.as_deref().and_then(artifact_id_from_url)?;
        Some(RawArtifact {
            id,
            published_at: parse_time(self.upload_time.as_deref()),
            markers: Vec::new(),
        })
    }
}

fn parse_time(s: Option<&str>) -> Option<Timestamp> {
    s.and_then(|x| x.parse::<Timestamp>().ok())
}

/// From this revision on, every `uv.lock` has the upload times that the index gives.
///
/// Some locks of revision 2 have them too, but not all under this name.
const DATED_REVISION: u32 = 3;

#[derive(Debug, serde::Deserialize)]
struct UvLockToml {
    #[serde(default)]
    revision: u32,
    #[serde(default)]
    package: Vec<Package>,
    #[serde(default, rename = "requires-python")]
    requires_python: Option<String>,
    #[serde(default, rename = "resolution-markers")]
    resolution_markers: Vec<String>,
    #[serde(default, rename = "supported-markers")]
    supported_markers: Vec<String>,
    #[serde(default)]
    conflicts: Vec<serde::de::IgnoredAny>,
    #[serde(default)]
    manifest: Manifest,
}

/// The context a lock was resolved for, which uv simplifies every marker it records against.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Resolution {
    /// `requires-python`: the Python versions the lock covers.
    pub requires_python: Option<String>,
    /// `resolution-markers`: the forks the resolution split into.
    pub forks: Vec<String>,
    /// `supported-markers`: the environments `tool.uv.environments` limits the resolution to.
    pub environments: Vec<String>,
}

/// The lock's `[manifest]` table: the workspace the resolution was made for.
#[derive(Debug, Default, serde::Deserialize)]
struct Manifest {
    #[serde(default)]
    members: Vec<String>,
}

/// A parsed `uv.lock` file: the flat list of resolved packages.
///
/// uv stores the resolution as a flat array of [`Package`] nodes plus their
/// dependency edges; this type wraps that array and offers the queries the
/// adapter needs (direct set, graph floors, lookup by name+version).
///
/// The default is the lock of nothing, as a lock captured absent reads.
#[derive(Default)]
pub struct UvLock {
    /// Every resolved `[[package]]` entry, including the root project.
    pub packages: Vec<Package>,
    /// The context the lock was resolved for.
    pub resolution: Resolution,
    /// The names of the workspace members `[manifest] members` lists; empty for the lock of a
    /// single project, whose root is its only member.
    pub members: Vec<String>,
    /// Whether the lock declares `conflicts`: extras or groups that cannot be installed together.
    pub declares_conflicts: bool,
    /// Whether the lock has every upload time that the index gave.
    records_dates: bool,
}

impl UvLock {
    /// The packages that come from Git or a URL, which no index dates.
    #[must_use]
    pub fn unjudged(&self) -> Vec<UnjudgedPackage> {
        self.packages
            .iter()
            .filter_map(|package| {
                let source = package.source.as_ref()?;
                let from = source.git.as_ref().or(source.url.as_ref())?;
                Some(UnjudgedPackage::new(
                    package.name.clone(),
                    package.version.clone(),
                    from,
                ))
            })
            .collect()
    }

    /// The locked copies of each package.
    pub(crate) fn copies(&self) -> BTreeMap<&str, Vec<&Package>> {
        let mut copies: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for package in &self.packages {
            copies
                .entry(package.name.as_str())
                .or_default()
                .push(package);
        }
        copies
    }

    /// The locked copies of each package that has a copy without upload times.
    ///
    /// Under a cutoff, uv finds no release for that copy, not even the locked one.
    pub(crate) fn undated(&self) -> BTreeMap<&str, Vec<&Package>> {
        let mut copies = self.copies();
        copies.retain(|_, copies| self.records_dates && copies.iter().any(|copy| copy.undated()));
        copies
    }

    /// Parses the TOML contents of a `uv.lock` file.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::LockUnreadable`] if `content` is not valid `uv.lock`
    /// TOML (malformed syntax or a shape that does not match the expected schema).
    pub fn parse(content: &str) -> Result<Self, CoreError> {
        let raw: UvLockToml = toml::from_str(content)
            .map_err(|e| CoreError::LockUnreadable(format!("uv.lock: {e}")))?;
        Ok(UvLock {
            packages: raw.package,
            resolution: Resolution {
                requires_python: raw.requires_python,
                forks: raw.resolution_markers,
                environments: raw.supported_markers,
            },
            members: raw.manifest.members,
            declares_conflicts: !raw.conflicts.is_empty(),
            records_dates: raw.revision >= DATED_REVISION,
        })
    }

    /// The manifests of the project and its workspace members, relative to the lock's directory.
    #[must_use]
    pub fn manifests(&self) -> Vec<Utf8PathBuf> {
        let manifest = "pyproject.toml";
        let members = self.packages.iter().filter_map(|package| {
            let source = package.source.as_ref()?;
            let directory = source
                .editable
                .as_ref()
                .or(source.r#virtual.as_ref())
                .or(source.directory.as_ref())?;
            (self.members.contains(&package.name) && !source.is_project_root())
                .then(|| Utf8Path::new(directory).join(manifest))
        });
        std::iter::once(Utf8PathBuf::from(manifest))
            .chain(members)
            .collect()
    }

    /// The root project's direct dependency names — normal + dev groups + optional extras (PEP 503
    /// normalised by uv already).
    #[must_use]
    pub fn direct_names(&self) -> HashSet<&str> {
        let entries = self.declared_entries();
        entries.map(|entry| entry.name.as_str()).collect()
    }

    /// The locked packages that the root project's dependency entries mean.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::LockUnreadable`] for an entry that names no single locked package.
    pub fn declared(&self) -> Result<Vec<&Package>, CoreError> {
        let copies = self.copies();
        let package = |entry: &Dep| {
            resolve(&copies, entry).ok_or_else(|| {
                let name = &entry.name;
                CoreError::LockUnreadable(format!("uv.lock: no single package is meant by {name}"))
            })
        };
        self.declared_entries().map(package).collect()
    }

    fn declared_entries(&self) -> impl Iterator<Item = &Dep> {
        self.packages
            .iter()
            .filter(|p| p.source.as_ref().is_some_and(Source::is_root))
            .flat_map(Package::declared)
    }

    /// The MVS-like floor: a package required by a non-root package is held by the graph.
    #[must_use]
    pub fn graph_floors(&self) -> HashMap<String, String> {
        let mut floors = HashMap::new();
        for pkg in &self.packages {
            let is_root = pkg.source.as_ref().is_some_and(Source::is_root);
            if is_root {
                continue;
            }
            for dep in &pkg.dependencies {
                // The resolved version of the dep is the lock's single entry for that name.
                if let Some(resolved) = self
                    .packages
                    .iter()
                    .find(|p| p.name == dep.name)
                    .and_then(|p| p.version.clone())
                {
                    floors.insert(dep.name.clone(), resolved);
                }
            }
        }
        floors
    }

    /// The graph ceiling candidates: every exact (`==X`) version some *requirer* pins each dependency
    /// to in its `requires-dist` — the upgrade-direction mirror of [`graph_floors`](Self::graph_floors).
    /// Open or merely upper-capped specifiers (`>=`, `<7`, `~=`) impose no nameable exact ceiling and
    /// are skipped (the conservative default — they remain freely upgradable). A name maps to *all*
    /// distinct exact pins, not a single one: requirers may disagree (e.g. one pin gated by an inactive
    /// marker), and the consumer picks the pin equal to the resolved version. Collapsing to one value
    /// (last-write-wins) could let an inactive pin overwrite and drop the real cap.
    #[must_use]
    pub fn graph_ceilings(&self) -> HashMap<String, Vec<String>> {
        let mut ceilings: HashMap<String, Vec<String>> = HashMap::new();
        for pkg in &self.packages {
            let Some(metadata) = &pkg.metadata else {
                continue;
            };
            for req in &metadata.requires_dist {
                if let Some(version) = exact_pin(req.specifier.as_deref()) {
                    let versions = ceilings.entry(req.name.clone()).or_default();
                    if !versions.iter().any(|v| v == version) {
                        versions.push(version.to_string());
                    }
                }
            }
        }
        ceilings
    }

    /// The most restrictive explicit upper-bound specifier declared by root/workspace packages for
    /// each dependency.
    #[must_use]
    pub fn declared_bounds(&self) -> HashMap<String, String> {
        let mut by_name: HashMap<String, Vec<String>> = HashMap::new();
        for package in &self.packages {
            if !package.source.as_ref().is_some_and(Source::is_root) {
                continue;
            }
            let Some(metadata) = &package.metadata else {
                continue;
            };
            for requirement in &metadata.requires_dist {
                if let Some(specifier) = &requirement.specifier {
                    by_name
                        .entry(requirement.name.clone())
                        .or_default()
                        .push(specifier.clone());
                }
            }
        }
        by_name
            .into_iter()
            .filter_map(|(name, specifiers)| {
                crate::version::most_restrictive_declared_bound(specifiers)
                    .map(|specifier| (name, specifier))
            })
            .collect()
    }

    pub(crate) fn find(&self, id: &PackageId, version: &str) -> Option<&Package> {
        self.packages.iter().find(|p| {
            p.name == id.name
                && p.alternate_index() == id.index()
                && p.registry_version()
                    .is_some_and(|v| crate::version::same_version(v, version))
        })
    }
}

/// The one locked package the entry `dep` names under uv's own rules, or `None` when it names
/// none or several.
///
/// An entry may leave out its package's source only where the name alone names one package, and
/// its version only then too, or when its source is a project directory, whose package may have
/// no version.
pub(crate) fn resolve<'lock>(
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

/// The version from a lone exact specifier (`==X` or the arbitrary-equality `===X`), or `None` for
/// anything else — unconstrained, a range, a compound specifier (`>=6,<7`), or a prefix wildcard
/// (`==1.2.*`). Only a single exact operator names a ceiling without consulting the available-version
/// set, so that is all this recognises. `===` is tried before `==` so it does not leave a stray `=`.
fn exact_pin(specifier: Option<&str>) -> Option<&str> {
    let spec = specifier?.trim();
    if spec.contains(',') {
        return None;
    }
    let version = spec
        .strip_prefix("===")
        .or_else(|| spec.strip_prefix("=="))?
        .trim();
    if version.is_empty() || version.contains('*') {
        return None;
    }
    Some(version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::{formatdoc, indoc};

    #[test]
    fn is_project_root_distinguishes_self_from_path_deps() {
        // The project's own package points at `.`; a local path dependency is also `editable` but
        // points at a sibling directory — it must not be mistaken for the project package.
        let own = Source {
            registry: None,
            r#virtual: None,
            editable: Some(".".to_string()),
            directory: None,
            path: None,
            git: None,
            url: None,
            subdirectory: None,
        };
        let path_dep = Source {
            registry: None,
            r#virtual: None,
            editable: Some("../acme-common".to_string()),
            directory: None,
            path: None,
            git: None,
            url: None,
            subdirectory: None,
        };
        assert!(own.is_project_root());
        assert!(!path_dep.is_project_root());
        // Both still count as "root-ish" for the direct-set computation.
        assert!(own.is_root() && path_dep.is_root());
    }

    const SAMPLE: &str = indoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"

        [[package]]
        name = "demo"
        version = "0.1.0"
        source = { virtual = "." }
        dependencies = [{ name = "requests" }]

        [[package]]
        name = "requests"
        version = "2.34.2"
        source = { registry = "https://pypi.org/simple" }
        dependencies = [{ name = "idna" }]
        sdist = { url = "https://x/requests-2.34.2.tar.gz", upload-time = "2026-05-14T19:25:27.735Z" }
        wheels = [{ url = "https://x/requests-2.34.2-py3-none-any.whl", upload-time = "2026-05-14T19:25:26.443Z" }]

        [[package]]
        name = "idna"
        version = "3.10"
        source = { registry = "https://pypi.org/simple" }
        wheels = [{ url = "https://x/idna-3.10-py3-none-any.whl", upload-time = "2024-09-15T18:07:39.349Z" }]
    "#};

    #[test]
    fn parses_and_derives_direct() {
        let lock = UvLock::parse(SAMPLE).unwrap();
        assert_eq!(lock.packages.len(), 3);
        assert_eq!(declared(&lock), ["requests 2.34.2"]);
    }

    /// A path dependency is no member, so its manifest is not the project's to edit.
    #[test]
    fn manifests_are_those_of_the_project_and_its_members() {
        let lock = UvLock::parse(indoc! {r#"
            version = 1

            [manifest]
            members = ["app", "lib", "root"]

            [[package]]
            name = "app"
            version = "0.1.0"
            source = { editable = "packages/app" }

            [[package]]
            name = "lib"
            version = "0.1.0"
            source = { directory = "packages/lib" }

            [[package]]
            name = "other"
            version = "0.1.0"
            source = { editable = "../other" }

            [[package]]
            name = "root"
            version = "0.1.0"
            source = { virtual = "." }
        "#})
        .unwrap();
        assert_eq!(
            lock.manifests(),
            [
                "pyproject.toml",
                "packages/app/pyproject.toml",
                "packages/lib/pyproject.toml",
            ]
        );
    }

    #[test]
    fn newest_upload_time_picks_latest() {
        let lock = UvLock::parse(SAMPLE).unwrap();
        let req = lock
            .find(&PackageId::new(crate::UV_ID, "requests", None), "2.34.2")
            .unwrap();
        // Newest of the sdist (19:25:27) and wheel (19:25:26).
        assert_eq!(
            req.newest_upload_time().unwrap().to_string(),
            "2026-05-14T19:25:27.735Z"
        );
    }

    #[test]
    fn artifact_ids_normalize_wheels_and_sdist() {
        let lock = UvLock::parse(SAMPLE).unwrap();
        let req = lock
            .find(&PackageId::new(crate::UV_ID, "requests", None), "2.34.2")
            .unwrap();
        let mut artifacts = req.artifact_ids();
        artifacts.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            artifacts
                .into_iter()
                .map(|artifact| artifact.0)
                .collect::<Vec<_>>(),
            vec!["wheel:py3-none-any".to_string()]
        );
    }

    /// Mirrors the real monorepo shape: a path package (`globex-common`) pins `protobuf` exactly and
    /// lower-bounds `structlog`, so a downstream project gets protobuf transitively capped at the pin.
    const CEILING_SAMPLE: &str = indoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"

        [[package]]
        name = "demo"
        version = "0.1.0"
        source = { virtual = "." }
        dependencies = [{ name = "globex-common" }]

        [[package]]
        name = "globex-common"
        version = "0.1.0"
        source = { editable = "../globex-common" }
        dependencies = [{ name = "protobuf" }, { name = "structlog" }]

        [package.metadata]
        requires-dist = [
            { name = "protobuf", specifier = "==6.33.5" },
            { name = "structlog", specifier = ">=25.5.0" },
        ]

        [[package]]
        name = "protobuf"
        version = "6.33.5"
        source = { registry = "https://pypi.org/simple" }

        [[package]]
        name = "structlog"
        version = "25.6.0"
        source = { registry = "https://pypi.org/simple" }
    "#};

    #[test]
    fn graph_ceilings_records_only_exact_pins_from_requirers() {
        let lock = UvLock::parse(CEILING_SAMPLE).unwrap();
        let ceilings = lock.graph_ceilings();
        // A requirer pins `protobuf==6.33.5`, so it cannot be upgraded past that.
        assert_eq!(
            ceilings.get("protobuf").map(Vec::as_slice),
            Some(["6.33.5".to_string()].as_slice())
        );
        // `structlog` is only lower-bounded (`>=25.5.0`) — no exact ceiling, freely upgradable.
        assert_eq!(ceilings.get("structlog"), None);
        // `graph_floors` skips editable/path packages, so a dep pulled only by `globex-common` has no
        // floor — the ceiling is the *only* graph constraint that catches such a transitive pin.
        assert_eq!(lock.graph_floors().get("protobuf"), None);
    }

    #[test]
    fn exact_pin_recognises_only_a_lone_double_equals() {
        assert_eq!(exact_pin(Some("==6.33.5")), Some("6.33.5"));
        assert_eq!(exact_pin(Some(" == 6.33.5 ")), Some("6.33.5"));
        assert_eq!(exact_pin(Some("===6.33.5")), Some("6.33.5")); // PEP 440 arbitrary equality
        assert_eq!(exact_pin(Some(">=6.30,<7")), None); // compound range, no nameable ceiling
        assert_eq!(exact_pin(Some(">=6.33.5")), None); // lower bound only
        assert_eq!(exact_pin(Some("<7")), None); // upper cap, but not an exact version
        assert_eq!(exact_pin(Some("==1.2.*")), None); // prefix match, not exact
        assert_eq!(exact_pin(None), None);
    }

    #[test]
    fn artifact_ids_fall_back_to_sdist_when_no_wheels_are_recorded() {
        let lock = UvLock::parse(indoc! {r#"
            [[package]]
            name = "demo"
            version = "0.1.0"
            source = { virtual = "." }
            dependencies = [{ name = "requests" }]

            [[package]]
            name = "requests"
            version = "2.34.2"
            source = { registry = "https://pypi.org/simple" }
            sdist = { url = "https://x/requests-2.34.2.tar.gz", upload-time = "2026-05-14T19:25:27.735Z" }
        "#})
        .unwrap();
        let req = lock
            .find(&PackageId::new(crate::UV_ID, "requests", None), "2.34.2")
            .unwrap();
        assert_eq!(
            req.artifact_ids()
                .into_iter()
                .map(|artifact| artifact.0)
                .collect::<Vec<_>>(),
            vec!["sdist".to_string()]
        );
    }

    /// The names and versions of what the project declares.
    fn declared(lock: &UvLock) -> Vec<String> {
        let version = |package: &Package| package.version.clone().unwrap_or_default();
        let declared = lock.declared().unwrap().into_iter();
        declared
            .map(|package| format!("{} {}", package.name, version(package)))
            .collect()
    }

    /// Normal, dev and optional dependencies are declared. Of a package with several copies, only
    /// the one that an entry of the project refers to is.
    #[test]
    fn declared_packages_are_told_apart_by_copy() {
        let pypi = r#"source = { registry = "https://pypi.org/simple" }"#;
        let lock = formatdoc! {r#"
            [[package]]
            name = "demo"
            version = "0.1.0"
            source = {{ virtual = "." }}
            dependencies = [
                {{ name = "idna", version = "3.6", {pypi} }},
                {{ name = "requests" }},
            ]

            [package.dev-dependencies]
            dev = [{{ name = "ruff" }}]

            [package.optional-dependencies]
            http2 = [{{ name = "httpx" }}]

            [[package]]
            name = "idna"
            version = "3.6"
            {pypi}

            [[package]]
            name = "idna"
            version = "3.7"
            {pypi}

            [[package]]
            name = "requests"
            version = "2.32.3"
            {pypi}
            dependencies = [{{ name = "idna", version = "3.7", {pypi} }}]

            [[package]]
            name = "ruff"
            version = "0.1.0"
            {pypi}

            [[package]]
            name = "httpx"
            version = "0.27.0"
            {pypi}
        "#};
        let lock = UvLock::parse(&lock).unwrap();
        let expected = ["idna 3.6", "requests 2.32.3", "ruff 0.1.0", "httpx 0.27.0"];
        assert_eq!(declared(&lock), expected);
        let names = HashSet::from(["idna", "requests", "ruff", "httpx"]);
        assert_eq!(lock.direct_names(), names);
    }

    #[test]
    fn graph_floor_marks_transitive() {
        let lock = UvLock::parse(SAMPLE).unwrap();
        let floors = lock.graph_floors();
        // idna is required by requests (non-root) → held at 3.10.
        assert_eq!(floors.get("idna").map(String::as_str), Some("3.10"));
        // requests is required only by the root → not graph-held.
        assert!(!floors.contains_key("requests"));
    }
}
