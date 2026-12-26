//! The Deno [`Tool`](cooldown_core::Tool): detection by
//! `deno.lock`, the resolved graph read from that lock, and publish
//! times routed per dependency to the registry that owns it.
//! Unlike npm/pnpm/yarn/bun, a Deno project mixes two registries — `jsr:` specifiers
//! resolve from [`JsrRegistry`] and `npm:` specifiers from [`NpmRegistry`] — so this
//! adapter carries both clients and dispatches on each dependency's recorded registry.
//! Both registries speak `SemVer`, so the version model is shared.

use crate::jsr::{JSR, JsrRegistry};
use crate::manifest::{bump_range, remove_entries, replace_declared_range};
use crate::nodecmd::{EnvOverride, NodeCmd};
use crate::registry::{NPM, NpmRegistry, copy_artifact};
use crate::tool::{build_releases, classify_quality};
use crate::version::{self, RangeMatch};
use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_adapter_util::{canonical_path, outside_project, supervised_output};
use cooldown_core::{
    ApplyAttempt, ApplyObserver, ApplyReport, ArtifactId, CandidateScope, Capabilities, Change,
    CoreError, DepScope, Dependency, FetchContext, LockStatus, LockVerifyReport, NativePolicyLayer,
    PackageId, PackageRegistry, Plan, PreparedMutation, Project, ProjectMarker,
    ProjectMutationFile, ProjectMutationJournal, ProjectMutationState, Release, ReleaseFetcher,
    ReleaseOrder, Result, RewriteMode, SkipReason, Skipped, ToolId, ToolRead, ToolWrite,
    UnjudgedPackage, UpdateKind, VerifyReport, Version, failure_detail,
};
use cooldown_registry::SharedHttp;
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};

/// The [`ToolId`] for the Deno adapter (`"deno"`).
pub const DENO_ID: ToolId = ToolId("deno");

/// The Deno implementation of the [`Tool`](cooldown_core::Tool) port.
///
/// It reads `deno.lock` (the `workspace.dependencies` list for the direct set, the `jsr`/`npm`
/// maps for the resolved graph) and resolves each dependency's releases from the registry named on
/// its [`PackageId`]. Deno has no in-manifest cooldown field, so [`native_policy`] is always empty.
///
/// [`native_policy`]: ToolRead::native_policy
pub struct DenoTool {
    npm: NpmRegistry,
    jsr: JsrRegistry,
    cmd: NodeCmd,
}

impl DenoTool {
    /// Creates the adapter from the npm and JSR registry clients.
    #[must_use]
    pub fn new(npm: NpmRegistry, jsr: JsrRegistry) -> Self {
        DenoTool {
            npm,
            jsr,
            cmd: NodeCmd::new("deno"),
        }
    }

    /// Creates the adapter from a shared HTTP client, building both registry clients.
    #[must_use]
    pub fn from_http(http: SharedHttp) -> Self {
        DenoTool::new(NpmRegistry::new(http.clone()), JsrRegistry::new(http))
    }

    /// Dispatches a release listing to the registry that owns `dep`: `jsr:` deps to JSR, everything
    /// else (the default) to npm.
    async fn raw_releases(&self, dep: &Dependency) -> Result<Vec<cooldown_core::RawRelease>> {
        if dep.package.registry.as_deref() == Some(JSR) {
            self.jsr.releases(&dep.package, &dep.current).await
        } else {
            Ok(self.npm.packument(dep, None).await?.releases)
        }
    }

    async fn locked_published_at(&self, dep: &Dependency) -> Result<Option<jiff::Timestamp>> {
        if dep.package.registry.as_deref() == Some(JSR) {
            self.jsr.published_at(&dep.package, &dep.current, &[]).await
        } else {
            self.npm
                .locked_published_at(&dep.package, &dep.current, &dep.artifacts, None)
                .await
        }
    }
}

/// A package by the registry it comes from.
type Package = (&'static str, String);

/// A specifier of a package on a registry, such as `jsr:@std/fmt@^1.0.0/colors`.
#[derive(Debug, PartialEq)]
struct Specifier<'a> {
    registry: &'static str,
    /// The package name, with a scope's leading `@`.
    name: &'a str,
    /// Everything up to the version requirement.
    before: &'a str,
    /// The version requirement.
    range: &'a str,
    /// The path inside the package, with its leading slash, or nothing.
    subpath: &'a str,
}

impl<'a> Specifier<'a> {
    /// Reads `text`, or returns `None` when it names no registry package or no version.
    fn parse(text: &'a str) -> Option<Self> {
        let (scheme, path) = text.split_once(':')?;
        let registry = match scheme {
            "npm" => NPM,
            "jsr" => JSR,
            _ => return None,
        };
        // An import that maps a directory spells the package `jsr:/@std/path@1/`.
        let (name, rest) = split_package(path.strip_prefix('/').unwrap_or(path))?;
        let (range, subpath) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        Some(Specifier {
            registry,
            name,
            before: text.strip_suffix(rest)?,
            range,
            subpath,
        })
    }

    fn with_range(&self, range: &str) -> String {
        format!("{}{range}{}", self.before, self.subpath)
    }

    fn package(&self) -> Package {
        (self.registry, self.name.to_string())
    }

    /// The specifier as a lock has it, without a path.
    fn requirement(&self) -> String {
        format!("{}:{}@{}", self.registry, self.name, self.range)
    }
}

/// Splits `name@rest` at the `@` that ends the name, which may start with a scope.
fn split_package(text: &str) -> Option<(&str, &str)> {
    let scope = if text.starts_with('@') {
        text.find('/')? + 1
    } else {
        0
    };
    let end = scope + text.get(scope..)?.find(['@', '/'])?;
    Some((text.get(..end)?, text.get(end..)?.strip_prefix('@')?))
}

/// The version of a locked release, without the peers Deno resolved it with
/// (`18.3.1_react@18.3.1`).
fn without_peers(version: &str) -> &str {
    version
        .split_once('_')
        .map_or(version, |(version, _)| version)
}

/// Parses the text of a `deno.lock`.
///
/// # Errors
///
/// Returns [`CoreError::LockUnreadable`] when it is not JSON or has a version other than the ones
/// Deno 2 writes, whose packages sit elsewhere in the document.
fn parse_lock(content: &str) -> Result<serde_json::Value> {
    let lock: serde_json::Value = serde_json::from_str(content)
        .map_err(|error| CoreError::LockUnreadable(format!("deno.lock: {error}")))?;
    match lock.get("version").and_then(serde_json::Value::as_str) {
        Some("4" | "5") => Ok(lock),
        version => Err(CoreError::LockUnreadable(format!(
            "deno.lock has version {}, which cooldown does not read; delete it and run \
             `deno install` to write a current one",
            version.unwrap_or("none")
        ))),
    }
}

/// The versions a `deno.lock` holds.
#[derive(Default)]
struct Locked {
    /// Every version of each package.
    versions: HashMap<Package, Vec<String>>,
    /// What the project's own imports resolve to.
    imports: Vec<LockedImport>,
}

/// An import of the project as `deno.lock` has it.
struct LockedImport {
    package: Package,
    /// The version requirement, which Deno can spell shorter than the project does, such as `1` for
    /// `^1.0.0`.
    range: String,
    version: String,
}

/// The specifiers of the project's imports in `lock`.
///
/// Deno records a workspace member's imports under the member, and the root's own beside them.
fn project_imports(lock: &serde_json::Value) -> impl Iterator<Item = &str> {
    let members = lock
        .pointer("/workspace/members")
        .and_then(serde_json::Value::as_object);
    lock.get("workspace")
        .into_iter()
        .chain(members.into_iter().flat_map(serde_json::Map::values))
        .filter_map(|importer| importer.get("dependencies")?.as_array())
        .flatten()
        .filter_map(serde_json::Value::as_str)
}

impl Locked {
    /// Reads `lock`.
    fn read(lock: &serde_json::Value) -> Self {
        let mut locked = Locked::default();
        for registry in [JSR, NPM] {
            let section = lock.get(registry).and_then(serde_json::Value::as_object);
            for key in section.into_iter().flat_map(serde_json::Map::keys) {
                if let Some((name, version)) = split_package(key) {
                    let versions = locked
                        .versions
                        .entry((registry, name.to_string()))
                        .or_default();
                    // Deno locks a version once for each set of peers.
                    let version = without_peers(version).to_string();
                    if !versions.contains(&version) {
                        versions.push(version);
                    }
                }
            }
        }
        for specifier in project_imports(lock) {
            let resolved = lock
                .get("specifiers")
                .and_then(|specifiers| specifiers.get(specifier)?.as_str());
            if let (Some(import), Some(version)) = (Specifier::parse(specifier), resolved) {
                locked.imports.push(LockedImport {
                    package: import.package(),
                    range: import.range.to_string(),
                    version: without_peers(version).to_string(),
                });
            }
        }
        locked
    }

    /// The version that the project's `import` resolves to.
    ///
    /// An import whose range the lock spells in another way gets the newest version it admits of
    /// those that the project imports.
    fn resolved(&self, import: &Specifier<'_>) -> Option<&str> {
        let package = import.package();
        let imports = || {
            self.imports
                .iter()
                .filter(|locked| locked.package == package)
        };
        let spelled = imports().find(|locked| locked.range == import.range);
        let admitted = || {
            imports()
                .filter(|locked| version::version_in_range(import.range, &locked.version))
                .max_by(|a, b| version::compare(&a.version, &b.version))
        };
        spelled
            .or_else(admitted)
            .map(|locked| locked.version.as_str())
    }

    /// The versions of `change`'s package that the change is about: what the project's imports
    /// resolve to, or for a transitive all that are locked.
    fn versions_of(&self, change: &Change) -> Vec<&str> {
        let Some(package) = package_of(change) else {
            return Vec::new();
        };
        if change.direct {
            let imports = self.imports.iter();
            return imports
                .filter(|locked| locked.package == package)
                .map(|locked| locked.version.as_str())
                .collect();
        }
        let versions = self.versions.get(&package).into_iter().flatten();
        versions.map(String::as_str).collect()
    }

    /// Whether `change`'s package left the version it starts from and landed at its target.
    ///
    /// Only the window moves a transitive, so it can land beyond its target too.
    fn reached(&self, change: &Change) -> bool {
        let beyond = if change.downgrade {
            Ordering::Less
        } else {
            Ordering::Greater
        };
        let versions = self.versions_of(change);
        let left = versions
            .iter()
            .all(|version| version::compare(version, change.from.as_str()).is_ne());
        let landed = versions.iter().any(|version| {
            let ordering = version::compare(version, change.to.as_str());
            ordering.is_eq() || (!change.direct && ordering == beyond)
        });
        left && landed
    }
}

/// The package `change` moves, or `None` when its registry is not one of Deno's.
fn package_of(change: &Change) -> Option<Package> {
    let registry = match change.package.registry.as_deref() {
        Some(JSR) => JSR,
        Some(NPM) | None => NPM,
        Some(_) => return None,
    };
    Some((registry, change.package.name.clone()))
}

/// A net version change `apply` derived from the before/after lock diff for a package the plan did
/// not itself name — collateral movement the whole-graph re-resolve forced. Reported so no package's
/// version change is ever silent: a transitive the window pulled forward or back to keep the lock
/// consistent surfaces as its own report row, tagged with the registry it resolved from.
fn collateral_change(registry: &'static str, name: &str, from: &str, to: &str) -> Change {
    Change {
        package: PackageId::new(DENO_ID, name.to_string(), Some(registry.to_string())),
        from: Version::new(from.to_string()),
        to: Version::new(to.to_string()),
        // A collateral move is transitive consistency churn, not a directly-declared bump; its update
        // kind is informational only and `Minor` is the neutral label the renderer shows.
        kind: UpdateKind::Minor,
        downgrade: version::compare(to, from).is_lt(),
        direct: false,
        members: Vec::new(),
    }
}

/// The net version changes of the before/after lock diff that `applied` does not already report,
/// as sorted collateral rows.
///
/// Exclusion is by landing spot — an applied row for the same name whose target semantically
/// equals the movement's destination — not by planned package name: a planned candidate the
/// resolve *held* can still have been floated off its baseline, and that real movement must
/// surface beside its held skip row instead of being silently dropped. An applied row claiming a
/// *different* landing (a directional overshoot the executor re-verifies into a skip) does not
/// suppress the movement row either. Matching the destination rather than the exact `(from, to)`
/// pair keeps a candidate planned off a stale duplicate copy from double-reporting its move.
///
/// A package locked at several versions on either side is left out, since its versions alone do not
/// say which one became which; the lock comparison lists them as added and removed.
fn collateral_changes(before: &Locked, after: &Locked, applied: &[Change]) -> Vec<Change> {
    let reported = |package: &Package, to: &str| {
        applied.iter().any(|change| {
            package_of(change).as_ref() == Some(package)
                && version::compare(change.to.as_str(), to).is_eq()
        })
    };
    let mut changes: Vec<Change> = before
        .versions
        .iter()
        .filter_map(|(package, from)| {
            let ([from], [to]) = (from.as_slice(), after.versions.get(package)?.as_slice()) else {
                return None;
            };
            let (registry, name) = package;
            (version::compare(from, to).is_ne() && !reported(package, to))
                .then(|| collateral_change(registry, name, from, to))
        })
        .collect();
    changes.sort_by(|a, b| a.package.name.cmp(&b.package.name));
    changes
}

/// The hold for a planned candidate the resolve did not land at its target.
///
/// Nothing names a requirement that caps it, so it is a resolver conflict that says what the
/// resolve left instead.
fn unreached_hold(change: &Change, after: &Locked) -> Skipped {
    let to = &change.to;
    let versions = after.versions_of(change);
    let landed = versions.iter().max_by(|a, b| version::compare(a, b));
    let detail = match landed {
        Some(landed) => format!("requested {to}, resolved {landed}"),
        None => format!("requested {to}, which the resolve did not land"),
    };
    Skipped {
        change: change.clone(),
        reason: SkipReason::ResolverConflict,
        offending: None,
        detail: Some(detail),
    }
}

/// Deno's `--minimum-dependency-age` value for cooldown's resolution window. An absolute RFC3339
/// freeze instant is handed to deno verbatim — deno treats it as the publish-date cutoff (exclude
/// everything published after it), exactly as uv consumes `--exclude-newer`, so the whole graph is
/// windowed natively. A relative age span (`"14 days"`, `"36 hours"`) is converted to whole minutes,
/// which deno also accepts. `None` (a `Latest`/opt-out window) omits the flag so nothing is excluded.
fn deno_cutoff_arg(cutoff: Option<&str>) -> Option<String> {
    let cutoff = cutoff?.trim();
    if cutoff.parse::<jiff::Timestamp>().is_ok() {
        return Some(cutoff.to_string());
    }
    let (count, unit) = cutoff.split_once(' ')?;
    let count: i64 = count.parse().ok()?;
    let minutes = match unit.trim_end_matches('s') {
        "day" => count.checked_mul(24 * 60)?,
        "hour" => count.checked_mul(60)?,
        "minute" => count,
        // A second-granularity window rounds up to a whole minute so a sub-minute age still excludes
        // the just-published release rather than silently disabling the cooldown.
        "second" => count.checked_add(59)? / 60,
        _ => return None,
    };
    (minutes > 0).then(|| minutes.to_string())
}

/// Every import of a `deno.json` that names a registry package, as its alias and specifier.
///
/// A `deno.jsonc` with comments is not plain JSON and gives none, which leaves its imports to the
/// cutoff.
fn registry_imports(manifest: &str) -> Vec<(String, String)> {
    let manifest: serde_json::Value = serde_json::from_str(manifest).unwrap_or_default();
    manifest
        .get("imports")
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(alias, specifier)| Some((alias.clone(), specifier.as_str()?.to_string())))
        .filter(|(_, specifier)| Specifier::parse(specifier).is_some())
        .collect()
}

/// `manifest` with the version requirement of every import that `changes` move replaced by what
/// `range` makes of it and the target, and nothing else changed.
///
/// A change moves the imports that `before` resolves to the version it starts from.
fn move_imports(
    manifest: &str,
    changes: &[Change],
    before: &Locked,
    range: &dyn Fn(&str, &str) -> String,
) -> String {
    let mut moved = manifest.to_string();
    for (alias, specifier) in registry_imports(manifest) {
        let Some(import) = Specifier::parse(&specifier) else {
            continue;
        };
        let package = import.package();
        let from = before.resolved(&import);
        let change = changes.iter().find(|change| {
            package_of(change).as_ref() == Some(&package) && Some(change.from.as_str()) == from
        });
        let edited = change.and_then(|change| {
            let next = import.with_range(&range(import.range, change.to.as_str()));
            replace_declared_range(&moved, "imports", &alias, &specifier, &next)
        });
        moved = edited.unwrap_or(moved);
    }
    moved
}

/// The imports of `pinned`, as alias and specifier, that `declared` has with another specifier.
fn pins(pinned: &str, declared: &str) -> Vec<(String, String)> {
    let declared: HashMap<String, String> = registry_imports(declared).into_iter().collect();
    let mut imports = registry_imports(pinned);
    imports.retain(|(alias, specifier)| declared.get(alias) != Some(specifier));
    imports
}

/// `declared` with the [`pins`] of `pinned` beside its own imports.
fn with_pins(declared: &str, pinned: &str) -> String {
    let mut manifest: serde_json::Value = serde_json::from_str(declared).unwrap_or_default();
    let imports = manifest
        .get_mut("imports")
        .and_then(|imports| imports.as_object_mut());
    let Some(imports) = imports else {
        return declared.to_string();
    };
    for (alias, specifier) in pins(pinned, declared) {
        imports.insert(format!("cooldown-pin/{alias}"), specifier.into());
    }
    manifest.to_string()
}

/// `lock` without the exact versions that the imports were pinned to for a while.
///
/// One that `before` or a JSR package names as well stays among the resolved specifiers.
///
/// Returns `None` when a lock lacks a part Deno always writes.
fn without_pins(lock: &str, pins: &BTreeSet<String>, before: &str) -> Option<String> {
    let parsed = parse_lock(lock).ok()?;
    let before = parse_lock(before).ok()?;
    let packages = parsed.get("jsr").and_then(serde_json::Value::as_object);
    let required: HashSet<&str> = packages
        .into_iter()
        .flat_map(serde_json::Map::values)
        .filter_map(|package| package.get("dependencies")?.as_array())
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect();
    let mut lock = lock.to_string();
    for pin in pins {
        let key = serde_json::to_string(pin).ok()?;
        lock = remove_entries(&lock, "workspace", &key)?;
        let specifier = |lock: &serde_json::Value| lock.get("specifiers")?.get(pin).cloned();
        let named = specifier(&before).is_some() || required.contains(pin.as_str());
        if let Some(version) = specifier(&parsed).filter(|_| !named) {
            lock = remove_entries(&lock, "specifiers", &format!("{key}: {version}"))?;
        }
    }
    Some(lock)
}

/// Writes each of `manifests` that differs from what `state` expects through it, as cooldown's own
/// checked write.
fn write_manifests(
    state: &mut ProjectMutationState,
    manifests: &[(Utf8PathBuf, String)],
) -> Result<()> {
    for (path, content) in manifests {
        let expected = state.file(path).and_then(ProjectMutationFile::contents);
        if expected != Some(content.as_bytes()) {
            state.write_owned(path, content.as_bytes())?;
        }
    }
    Ok(())
}

/// `report` when `lock_path` still holds `lock`, the lock Deno judged, which cooldown evaluates
/// or waives after this, or else the `unknown` report of a changed lock.
fn judged(
    lock_path: &Utf8Path,
    lock: &[u8],
    report: LockVerifyReport,
    unknown: impl Fn(String) -> LockVerifyReport,
) -> LockVerifyReport {
    if std::fs::read(lock_path).ok().as_deref() == Some(lock) {
        report
    } else {
        unknown("deno.lock changed while Deno checked it".to_owned())
    }
}

/// Why Deno's check of the project at `root` could not stand for its `deno.lock`, or could write
/// into it, or `None` when it can.
fn unjudgeable(root: &Utf8Path) -> Option<String> {
    // Deno joins a Deno or npm workspace above the project into one, whose lock and settings it
    // then uses instead.
    let npm_workspace = |dir: &Utf8Path| {
        std::fs::read_to_string(dir.join("package.json"))
            .ok()
            .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
            .is_some_and(|package| package.get("workspaces").is_some())
    };
    if let Some(parent) = root.ancestors().skip(1).find(|dir| {
        npm_workspace(dir)
            || ["deno.json", "deno.jsonc"]
                .iter()
                .any(|manifest| dir.join(manifest).is_file())
    }) {
        return Some(format!(
            "{parent} holds a workspace configuration, which Deno may judge the project under"
        ));
    }
    for manifest in ["deno.json", "deno.jsonc"] {
        let Ok(content) = std::fs::read_to_string(root.join(manifest)) else {
            continue;
        };
        let Ok(config) = serde_json::from_str::<serde_json::Value>(&content) else {
            return Some(format!(
                "cooldown cannot read {manifest}, which may hold comments"
            ));
        };
        // A `lock` setting can name another lock or turn locking off.
        if config
            .get("lock")
            .is_some_and(|lock| lock != &serde_json::Value::Bool(true))
        {
            return Some(format!(
                "{manifest} sets `lock`, which may point Deno at another lock"
            ));
        }
        // Deno writes the remote modules of a vendoring project into its `vendor/` directory.
        if config.get("vendor").and_then(serde_json::Value::as_bool) == Some(true) {
            return Some(
                "the project vendors its dependencies, which Deno would write into it".to_owned(),
            );
        }
    }
    None
}

/// The extensions of the source files Deno can import from.
const SOURCE_EXTENSIONS: [&str; 8] = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];

/// More entrypoints than one command line can carry on every platform.
const MAX_SOURCES: usize = 400;

/// Every source file of the project at `root`, relative to it, outside installed or vendored
/// trees and hidden directories, or `None` when they are too many to pass Deno, cannot be read, or
/// sit below a configuration of their own while the root has none.
fn sources(root: &Utf8Path) -> Option<Vec<String>> {
    let skipped = |dir: &Utf8Path| {
        dir.file_name()
            .is_some_and(|name| name.starts_with('.') || ["node_modules", "vendor"].contains(&name))
    };
    let files = cooldown_adapter_util::tree::files_below(root, &skipped).ok()?;
    // Without a root configuration to name, Deno would take the nearest one to an entrypoint, a
    // `package.json` included.
    let configured = ["deno.json", "deno.jsonc"]
        .iter()
        .any(|manifest| root.join(manifest).is_file());
    let nested = files.iter().any(|file| {
        file.parent() != Some(root)
            && file
                .file_name()
                .is_some_and(|name| ["deno.json", "deno.jsonc", "package.json"].contains(&name))
    });
    if nested && !configured {
        return None;
    }
    let sources: Vec<String> = files
        .iter()
        .filter(|file| {
            file.extension()
                .is_some_and(|ext| SOURCE_EXTENSIONS.contains(&ext))
        })
        .filter_map(|file| file.strip_prefix(root).ok())
        .map(cooldown_adapter_util::tree::slash_path)
        .collect();
    (sources.len() <= MAX_SOURCES).then_some(sources)
}

/// Every `deno.json`/`deno.jsonc` manifest path (relative to the project root) that could declare an
/// import: the root's, plus each workspace member's. deno lists member directories in the root
/// manifest's `workspace` array, and a member declares its own imports in its own manifest — so a
/// member-declared dependency is pinned (and journaled for rollback) there, not in the root. The root
/// pair is always included; members are added when the root manifest declares a `workspace` array.
fn workspace_manifest_rels(root: &Utf8Path) -> Vec<Utf8PathBuf> {
    let mut rels = vec![
        Utf8PathBuf::from("deno.json"),
        Utf8PathBuf::from("deno.jsonc"),
    ];
    for manifest in ["deno.json", "deno.jsonc"] {
        let Ok(content) = std::fs::read_to_string(root.join(manifest)) else {
            continue;
        };
        let Ok(doc) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        let Some(members) = doc.get("workspace").and_then(|value| value.as_array()) else {
            continue;
        };
        for member in members.iter().filter_map(serde_json::Value::as_str) {
            let dir = member.trim_start_matches("./").trim_end_matches('/');
            // Skip a member that resolves to the root itself (`"."`/`"./"`); its manifests are already
            // the root pair added above.
            if dir.is_empty() || dir == "." {
                continue;
            }
            rels.push(Utf8PathBuf::from(format!("{dir}/deno.json")));
            rels.push(Utf8PathBuf::from(format!("{dir}/deno.jsonc")));
        }
    }
    // Both root manifests can declare the same `workspace` array, so a member may be added twice; keep
    // only the first occurrence (capture/restore is idempotent, but the duplicate is needless work).
    let mut seen = std::collections::HashSet::new();
    rels.retain(|rel| seen.insert(rel.clone()));
    rels
}

impl DenoTool {
    /// Moves every planned package to its target and keeps the rest of the graph where it is.
    ///
    /// For a range, `deno install` takes the newest release the project's window admits, not the
    /// target, which the package's own window decided, unless the project already has a release
    /// that the range admits.
    /// So the imports are pinned to their exact targets first, and the graph is resolved with them.
    /// Then each range joins its pin, changed only where it excludes the target or under
    /// [`RewriteMode::Always`], and Deno resolves it to the pinned release.
    /// Deno would drop that release together with the pin, so the pins leave the lock and the
    /// manifests at once ([`without_pins`]), which Deno confirms in a last run.
    /// A transitive has no import, and only the window moves it.
    ///
    /// The report is the diff of the journal's lock against the result, so every planned candidate
    /// is reported reached or held and every move of an unplanned package is a row of its own.
    /// A resolver failure is the apply's error, which lets the caller isolate the candidate.
    ///
    /// The apply runs from `state`, the prepared `journal`'s state, which it leaves holding what
    /// the apply wrote on every exit.
    async fn apply_from(
        &self,
        project: &Project,
        plan: &Plan,
        journal: &ProjectMutationJournal,
        state: &mut ProjectMutationState,
    ) -> Result<ApplyReport> {
        let mut report = ApplyReport::default();
        if plan.changes.is_empty() {
            return Ok(report);
        }

        let locked = journal
            .files()
            .iter()
            .find(|file| file.path() == Utf8Path::new("deno.lock"))
            .and_then(ProjectMutationFile::contents)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .unwrap_or_default();
        let before = Locked::read(&parse_lock(locked)?);
        let manifests: Vec<(Utf8PathBuf, String)> = state
            .files()
            .iter()
            .filter(|file| file.path() != Utf8Path::new("deno.lock"))
            .filter_map(|file| {
                let content = std::str::from_utf8(file.contents()?).ok()?;
                Some((file.path().to_owned(), content.to_string()))
            })
            .collect();
        let moved = |range: &dyn Fn(&str, &str) -> String| -> Vec<(Utf8PathBuf, String)> {
            manifests
                .iter()
                .map(|(path, content)| {
                    let content = move_imports(content, &plan.changes, &before, range);
                    (path.clone(), content)
                })
                .collect()
        };
        let pinned = moved(&|_, target| target.to_string());
        let declared = moved(&|range, target| {
            // A tag such as `latest` proves nothing about a version, and Deno judges it.
            let excluded = version::range_match(range, target) == RangeMatch::Excludes;
            if !excluded && !matches!(plan.rewrite, RewriteMode::Always) {
                range.to_string()
            } else {
                bump_range(range, target)
            }
        });

        write_manifests(state, &pinned)?;
        let mut lock = self.relock(project, state).await?;
        if declared != pinned {
            let pairs = || declared.iter().zip(&pinned);
            let joined: Vec<(Utf8PathBuf, String)> = pairs()
                .map(|((path, declared), (_, pinned))| (path.clone(), with_pins(declared, pinned)))
                .collect();
            let pins: BTreeSet<String> = pairs()
                .flat_map(|((_, declared), (_, pinned))| pins(pinned, declared))
                .filter_map(|(_, specifier)| Some(Specifier::parse(&specifier)?.requirement()))
                .collect();
            write_manifests(state, &joined)?;
            let joined = self.relock(project, state).await?;
            let unpinned = without_pins(&joined, &pins, locked).ok_or_else(|| {
                CoreError::LockUnreadable("deno.lock lacks its resolved specifiers".to_string())
            })?;
            write_manifests(state, &declared)?;
            state.write_owned(Utf8Path::new("deno.lock"), unpinned.as_bytes())?;
            lock = self.relock(project, state).await?;
        }

        let after = Locked::read(&parse_lock(&lock)?);
        for change in &plan.changes {
            if after.reached(change) {
                report.applied.push(change.clone());
            } else {
                report.skipped.push(unreached_hold(change, &after));
            }
        }

        // The hard requirement: no net version change to *any* package may be omitted. Every moved
        // package the applied rows above do not already report is surfaced as its own collateral
        // applied row — including a *held* candidate the resolve still floated off its baseline
        // (whose skip row alone would hide that real move).
        let collateral = collateral_changes(&before, &after, &report.applied);
        report.applied.extend(collateral);
        Ok(report)
    }

    /// Re-locks `project` under its window and returns the lock Deno wrote.
    async fn relock(&self, project: &Project, state: &mut ProjectMutationState) -> Result<String> {
        let mut args = vec!["install".to_string(), "--lockfile-only".to_string()];
        if let Some(cutoff) = deno_cutoff_arg(project.exclude_newer.as_deref()) {
            args.push("--minimum-dependency-age".to_string());
            args.push(cutoff);
        }
        // `deno install --lockfile-only` writes `deno.lock` alone.
        state
            .run_native(
                &[Utf8Path::new("deno.lock")],
                self.cmd.run(&project.root, &args),
                Result::is_ok,
            )
            .await??;
        Ok(std::fs::read_to_string(project.root.join("deno.lock"))?)
    }

    fn read_deps(project: &Project, scope: DepScope) -> Result<Vec<Dependency>> {
        let lock = parse_lock(&std::fs::read_to_string(project.root.join("deno.lock"))?)?;
        let locked = Locked::read(&lock);
        // From version 5 on, an entry names its tarball unless that is the public registry's.
        let names_tarballs = lock.get("version").and_then(|version| version.as_str()) == Some("5");

        let mut seen = HashSet::new();
        let mut deps = Vec::new();
        // The `jsr` and `npm` sections key every resolved package by its `name@version` identity.
        for registry in [JSR, NPM] {
            let Some(section) = lock.get(registry).and_then(|v| v.as_object()) else {
                continue;
            };
            for (key, entry) in section {
                let Some((name, version)) = split_package(key) else {
                    continue;
                };
                let version = without_peers(version);
                let package = (registry, name.to_string());
                // The npm registry lists the same integrity for a release, while JSR's covers a
                // manifest of its own.
                // An npm entry with neither an integrity nor a sign of the public registry can come
                // from any registry Deno is configured with.
                let from_npmjs = registry == NPM
                    && match entry.get("tarball").and_then(|url| url.as_str()) {
                        Some(url) => crate::npmrc::resolved_from_npmjs(url),
                        None => names_tarballs,
                    };
                let artifacts: Vec<ArtifactId> = entry
                    .get("integrity")
                    .and_then(|integrity| integrity.as_str())
                    .filter(|_| registry == NPM)
                    .map(|integrity| copy_artifact(integrity, from_npmjs))
                    .into_iter()
                    .collect();
                let known = registry == JSR || from_npmjs || !artifacts.is_empty();
                let imports: Vec<&LockedImport> = locked
                    .imports
                    .iter()
                    .filter(|import| import.package == package && import.version == version)
                    .collect();
                let is_direct = !imports.is_empty();
                if scope == DepScope::Direct && !is_direct {
                    continue;
                }
                if !seen.insert((package.clone(), version.to_string())) {
                    continue;
                }
                deps.push(Dependency {
                    package: PackageId::new(DENO_ID, name, known.then(|| registry.to_string())),
                    // No advisory ecosystem covers the mixed jsr/npm identity space (see
                    // `capabilities`), so no deno package carries an advisory identity.
                    advisory_identity: None,
                    current: Version::new(version),
                    current_quality: classify_quality(version),
                    direct: is_direct,
                    artifacts,
                    graph_floor: None,
                    graph_ceiling: None,
                    declared_bound: None,
                    members: Vec::new(),
                    pinned: imports
                        .iter()
                        .any(|import| version::is_exact_npm_specifier(&import.range)),
                    hold_edges: Vec::new(),
                });
            }
        }
        Ok(deps)
    }
}

#[async_trait]
impl ToolRead for DenoTool {
    fn evidence(&self, project: &Project) -> Result<cooldown_core::trace::Evidence> {
        Ok(cooldown_adapter_util::evidence::native(
            project,
            "deno.lock",
            cooldown_core::trace::GraphCoverage::Resolved,
            &["deno.json", "deno.jsonc", "import_map.json"],
            &[],
        ))
    }

    fn version_command(&self) -> Option<cooldown_core::trace::ToolVersionCommand> {
        Some(cooldown_core::trace::ToolVersionCommand {
            program: self.cmd.program().to_string(),
            arguments: vec!["--version".into()],
        })
    }

    fn id(&self) -> ToolId {
        DENO_ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            has_pseudo: false,
            has_incompatible: false,
            has_dist_tags: false,
            can_sync: true,
            artifact_granular: false,
            // Deno mixes jsr and npm identities in one lock; querying jsr names against OSV's
            // `npm` ecosystem could alias onto unrelated npm packages, so the feed stays inert
            // here rather than half-right.
            advisory_ecosystem: None,
            honors_generated_members: false,
        }
    }

    fn project_marker(&self) -> cooldown_core::ProjectMarker {
        ProjectMarker {
            marker: "deno.lock",
            manifest: "deno.json",
            alternate_manifests: &["deno.jsonc"],
            workspace_root: true,
        }
    }

    fn classify_update_kind(
        &self,
        _package: &PackageId,
        from: &str,
        to: &str,
    ) -> Option<UpdateKind> {
        version::classify_kind(from, to)
    }

    fn compare_versions(
        &self,
        _package: &PackageId,
        left: &str,
        right: &str,
    ) -> Option<std::cmp::Ordering> {
        Some(version::compare(left, right))
    }

    /// The hosts of the modules that the sources import by URL, each named once.
    async fn unjudged(&self, project: &Project) -> Result<Vec<UnjudgedPackage>> {
        let content = std::fs::read_to_string(project.root.join("deno.lock"))?;
        let lock: serde_json::Value = serde_json::from_str(&content)
            .map_err(|err| CoreError::LockUnreadable(format!("deno.lock: {err}")))?;
        let modules = lock.get("remote").and_then(serde_json::Value::as_object);
        let modules = modules.into_iter().flat_map(serde_json::Map::keys);
        let hosts: BTreeSet<String> = modules
            .map(|url| cooldown_core::redact::host_label("https", url))
            .collect();
        Ok(hosts
            .into_iter()
            .map(|host| UnjudgedPackage::new(host.as_str(), None, &host))
            .collect())
    }

    async fn dependencies(&self, project: &Project, scope: DepScope) -> Result<Vec<Dependency>> {
        DenoTool::read_deps(project, scope)
    }

    async fn native_policy(&self, _project: &Project) -> Result<Option<NativePolicyLayer>> {
        Ok(None)
    }

    /// Deno proves its lock with `install --lockfile-only --frozen`, which fails rather than
    /// rewrite a `deno.lock` that what it installs outgrew, run on the project in place with its
    /// cache and temporary files in a scratch directory, so the project is never written: once for
    /// the configuration's dependencies, and once for everything the project's sources import.
    async fn verify_lock_current(&self, project: &Project) -> Result<LockVerifyReport> {
        let unknown = |reason: String| LockVerifyReport {
            status: LockStatus::Unknown,
            detail: format!("deno.lock currency cannot be verified: {reason}"),
        };
        let root = canonical_path(&project.root)?;
        let lock_path = root.join("deno.lock");
        let lock = std::fs::read(&lock_path)
            .map_err(|err| CoreError::LockUnreadable(format!("{lock_path}: {err}")))?;
        // The check resolves into a cache of its own, which starts empty.
        if self.npm.offline() {
            return Ok(unknown(
                "Deno checks the lock against its registries, which `--offline` rules out"
                    .to_owned(),
            ));
        }
        if let Some(reason) = unjudgeable(&root) {
            return Ok(unknown(reason));
        }
        let Some(sources) = sources(&root) else {
            return Ok(unknown(
                "cooldown cannot hand Deno every source file of the project".to_owned(),
            ));
        };
        let temp = Utf8PathBuf::from_path_buf(std::env::temp_dir()).map_err(|path| {
            CoreError::PathEncoding(format!("{} is not valid UTF-8", path.display()))
        })?;
        let Some(temp) = outside_project(&root, &temp) else {
            return Ok(unknown(format!(
                "the temporary directory {temp} leads into the project"
            )));
        };
        let scratch = tempfile::tempdir_in(&temp)?;
        let scratch_path = scratch.path();
        let overrides = [
            ("DENO_DIR", scratch_path.join("deno").into_os_string()),
            ("TMPDIR", scratch_path.into()),
            ("TMP", scratch_path.into()),
            ("TEMP", scratch_path.into()),
            ("NO_COLOR", "1".into()),
        ]
        .map(|(name, value)| EnvOverride { name, value });
        // The first run finds the configuration as Deno does. Deno looks for it from the first
        // entrypoint on, so the second names the root's, which the guards above read.
        let install = ["install", "--lockfile-only", "--frozen"]
            .map(String::from)
            .to_vec();
        let mut runs = vec![install.clone()];
        if !sources.is_empty() {
            let mut run = install;
            if let Some(config) = ["deno.json", "deno.jsonc"]
                .into_iter()
                .find(|manifest| root.join(manifest).is_file())
            {
                run.extend(["--config".to_owned(), config.to_owned()]);
            }
            run.push("--entrypoint".to_owned());
            run.extend(sources);
            runs.push(run);
        }
        for args in &runs {
            let mut command = self.cmd.command(&root, args, &overrides);
            // Neither diagnostic file the environment may ask for is written by a check.
            command
                .env_remove("DENO_AUDIT_PERMISSIONS")
                .env_remove("SSLKEYLOGFILE");
            let output = supervised_output(&mut command, self.cmd.program(), || {
                format!("{} {}", self.cmd.program(), args.join(" "))
            })
            .await?;
            let stale = output.status.code() == Some(1)
                && String::from_utf8_lossy(&output.stderr)
                    .lines()
                    .any(|line| line.starts_with("error: The lockfile is out of date."));
            let verdict = if stale {
                LockVerifyReport {
                    status: LockStatus::Stale,
                    detail: format!(
                        "deno.lock is stale in {}: Deno refuses it as out of date",
                        project.root
                    ),
                }
            } else if output.status.success() {
                continue;
            } else {
                // Any other end, such as a registry out of reach, leaves the lock unjudged.
                return Ok(unknown(failure_detail(&output)));
            };
            return Ok(judged(&lock_path, &lock, verdict, unknown));
        }
        let current = LockVerifyReport {
            status: LockStatus::Current,
            detail: "deno.lock is current".to_owned(),
        };
        Ok(judged(&lock_path, &lock, current, unknown))
    }
}

#[async_trait]
impl ReleaseFetcher for DenoTool {
    async fn releases(
        &self,
        dep: &Dependency,
        _fetch: &FetchContext<'_>,
        _candidates: CandidateScope,
    ) -> Result<Vec<Release>> {
        let raw = self.raw_releases(dep).await?;
        // No dist-tag ceiling for Deno: JSR has no dist-tags, and `npm:` specifiers are kept
        // symmetrical with them (`has_dist_tags` stays false on this adapter).
        Ok(build_releases(dep.current.as_str(), raw, None))
    }

    async fn locked_release(&self, dep: &Dependency, _fetch: &FetchContext<'_>) -> Result<Release> {
        let time = self.locked_published_at(dep).await?;
        Ok(Release {
            version: dep.current.clone(),
            order: ReleaseOrder(Vec::new()),
            major: version::major_key(dep.current.as_str()),
            major_number: version::major_number(dep.current.as_str()),
            kind_from_current: None,
            beyond_declared_bound: false,
            beyond_latest_tag: false,
            needs_rust: None,
            published_at: time,
            yanked: false,
            quality: dep.current_quality,
        })
    }
}

#[async_trait]
impl ToolWrite for DenoTool {
    fn mutation_tool(&self) -> ToolId {
        DENO_ID
    }

    fn lock_reporting(&self) -> cooldown_core::LockReporting {
        cooldown_core::LockReporting::Unpaired { lock: "deno.lock" }
    }

    fn widens_declared_bounds(&self) -> bool {
        // `RewriteMode::Always` rewrites the range of every moved import.
        true
    }

    fn repins_exact_pins(&self) -> bool {
        // An import pinned to one version is planned only when the run may move the pin, and is
        // then written with its target.
        true
    }

    async fn mutation_journal(
        &self,
        project: &Project,
        _plan: &Plan,
    ) -> Result<ProjectMutationJournal> {
        // Deno's manifest may be `deno.json` or `deno.jsonc`; capture the root pair and every
        // workspace member's pair (an absent one is a no-op to restore) plus the lock, since the
        // resolve narrows whichever manifest declares a pinned import and re-locks. Capturing the
        // member manifests keeps rollback correct when a member-declared candidate is the one pinned.
        let mut paths = workspace_manifest_rels(&project.root);
        paths.push(Utf8PathBuf::from("deno.lock"));
        ProjectMutationJournal::capture(&project.root, paths)
    }

    async fn apply(&self, mutation: &PreparedMutation) -> Result<ApplyReport> {
        let (project, plan, journal) = mutation.parts_for(self)?;
        self.apply_from(project, plan, journal, &mut journal.state_for(journal)?)
            .await
    }

    async fn apply_with_observer(
        &self,
        mutation: &PreparedMutation,
        _observer: &dyn ApplyObserver,
    ) -> Result<ApplyAttempt> {
        let (project, plan, journal) = mutation.parts_for(self)?;
        // The apply starts from the prepared state and hands back that state, advanced only by its
        // own manifest pins and the lock `deno install` wrote, never a capture of the disk.
        // A change someone else makes to any other file, or one a failed command leaves, is
        // never taken for cooldown's own, and a rollback refuses to overwrite it.
        // An edit to a file a command writes, made while that command runs, cannot be told apart
        // from the command's write.
        let mut state = journal.state_for(journal)?;
        let report = self.apply_from(project, plan, journal, &mut state).await;
        mutation.finished_attempt(report, &state)
    }

    async fn build(&self, project: &Project) -> Result<VerifyReport> {
        self.cmd
            .verify(&project.root, &["install".into()], "deno install succeeded")
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::indoc;

    #[cfg(unix)]
    const MANIFEST: &str = indoc! {r#"
        {
          "imports": {
            "debug": "npm:debug@^4.0.0"
          }
        }
    "#};

    /// A `deno.lock` that locks `debug` at `version`.
    #[cfg(unix)]
    fn lock_at(version: &str) -> String {
        indoc::formatdoc! {r#"
            {{
              "version": "5",
              "specifiers": {{ "npm:debug@^4.0.0": "{version}" }},
              "npm": {{ "debug@{version}": {{ "integrity": "x" }} }},
              "workspace": {{ "dependencies": ["npm:debug@^4.0.0"] }}
            }}
        "#}
    }

    /// A finished apply with the mutation it applied.
    #[cfg(unix)]
    struct Finished {
        mutation: PreparedMutation,
        report: Result<ApplyReport>,
        postimage: ProjectMutationState,
    }

    /// The finished attempt of moving `debug` from 4.3.5 to 4.3.6 in a Deno project whose `deno`
    /// writes the 4.3.6 lock and then runs `meddle`, a shell snippet standing for someone else
    /// editing the project while Deno runs.
    #[cfg(unix)]
    async fn apply_debug(root: &Utf8Path, meddle: &str) -> color_eyre::eyre::Result<Finished> {
        use std::os::unix::fs::PermissionsExt as _;

        /// An observer that ignores every notification.
        struct Silent;
        impl cooldown_core::ApplyObserver for Silent {}

        std::fs::write(root.join("deno.json"), MANIFEST)?;
        std::fs::write(root.join("deno.lock"), lock_at("4.3.5"))?;
        std::fs::write(root.join("locked.json"), lock_at("4.3.6"))?;
        std::fs::write(root.join("meddle.sh"), meddle)?;
        let script = root.join("deno");
        std::fs::write(
            &script,
            indoc! {r#"
                #!/bin/sh
                [ "$1" = install ] || exit 1
                cp locked.json deno.lock
                . ./meddle.sh
            "#},
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let cache = tempfile::tempdir()?;
        let http = SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default())?;
        let tool = DenoTool {
            cmd: NodeCmd::with_bin(script.as_str()),
            ..DenoTool::from_http(http)
        };
        let project = Project::detected(root.to_owned(), DENO_ID, root.join("deno.json"));
        let plan = Plan {
            changes: vec![Change {
                package: PackageId::new(DENO_ID, "debug", Some(NPM.to_string())),
                from: Version::new("4.3.5"),
                to: Version::new("4.3.6"),
                kind: UpdateKind::Patch,
                downgrade: false,
                direct: true,
                members: Vec::new(),
            }],
            ..Plan::default()
        };
        let mutation = PreparedMutation::prepare(&tool, &project, &plan).await?;
        let attempt = tool.apply_with_observer(&mutation, &Silent).await?;
        let cooldown_core::ApplyAttemptOutcome::Finished { report, postimage } =
            attempt.into_outcome_for(&mutation)?
        else {
            color_eyre::eyre::bail!("expected a finished attempt");
        };
        Ok(Finished {
            mutation,
            report,
            postimage: *postimage,
        })
    }

    /// The pinned import and the lock `deno install` wrote are the apply's own: the state it hands
    /// back expects both, so a rollback against it puts the preimage back.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_apply_owns_its_pin_and_the_lock_deno_wrote() -> color_eyre::eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path())
            .ok_or_else(|| color_eyre::eyre::eyre!("non-UTF-8 temporary directory"))?;

        let Finished {
            mutation,
            report,
            postimage,
        } = apply_debug(root, "").await?;

        report?;
        let expected = |path: &str| {
            postimage
                .file(Utf8Path::new(path))
                .and_then(ProjectMutationFile::contents)
                .map(<[u8]>::to_vec)
        };
        // The import has its range back, which admits the target
        assert_eq!(expected("deno.json"), Some(MANIFEST.as_bytes().to_vec()));
        assert_eq!(expected("deno.lock"), Some(lock_at("4.3.6").into_bytes()));
        mutation.journal().restore_if_unchanged(&postimage)?;
        assert_eq!(std::fs::read_to_string(root.join("deno.json"))?, MANIFEST);
        assert_eq!(
            std::fs::read_to_string(root.join("deno.lock"))?,
            lock_at("4.3.5")
        );
        Ok(())
    }

    /// `deno install --lockfile-only` writes `deno.lock` alone, so a `deno.json` someone edits
    /// while it runs stops the apply with a conflict, and a rollback against the state it hands
    /// back refuses to write over the edit.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_manifest_edit_during_deno_install_is_never_adopted_by_the_apply()
    -> color_eyre::eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path())
            .ok_or_else(|| color_eyre::eyre::eyre!("non-UTF-8 temporary directory"))?;

        let Finished {
            mutation,
            report,
            postimage,
        } = apply_debug(root, "printf ' ' >> deno.json\n").await?;

        std::assert_matches!(report, Err(CoreError::LockConflict(_)));
        std::assert_matches!(
            mutation.journal().restore_if_unchanged(&postimage),
            Err(CoreError::LockConflict(_))
        );
        let edited = MANIFEST.replace("npm:debug@^4.0.0", "npm:debug@4.3.6") + " ";
        assert_eq!(std::fs::read_to_string(root.join("deno.json"))?, edited);
        Ok(())
    }

    #[test]
    fn mixed_registry_graph_has_no_single_osv_ecosystem() {
        let cache = tempfile::tempdir().expect("cache");
        let tool = DenoTool::from_http(
            SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default()).expect("http"),
        );
        assert_eq!(tool.capabilities().advisory_ecosystem, None);
    }

    #[test]
    fn a_specifier_keeps_everything_around_its_range() {
        for (text, registry, name, range, moved) in [
            (
                "npm:lodash@4.17.15",
                NPM,
                "lodash",
                "4.17.15",
                "npm:lodash@2",
            ),
            (
                "jsr:@std/path@~1.0.5",
                JSR,
                "@std/path",
                "~1.0.5",
                "jsr:@std/path@2",
            ),
            (
                "jsr:@std/fmt@^1.0.0/colors",
                JSR,
                "@std/fmt",
                "^1.0.0",
                "jsr:@std/fmt@2/colors",
            ),
            (
                "jsr:/@std/path@^1/",
                JSR,
                "@std/path",
                "^1",
                "jsr:/@std/path@2/",
            ),
        ] {
            let import = Specifier::parse(text).expect(text);
            assert_eq!(import.package(), (registry, name.to_string()), "{text}");
            assert_eq!(import.range, range, "{text}");
            assert_eq!(import.with_range("2"), moved, "{text}");
        }
        for other in [
            "https://example.com/mod.ts",
            "jsr:@std/path",
            "npm:chalk/source@1",
            "./local@1.ts",
        ] {
            assert_eq!(Specifier::parse(other), None, "{other}");
        }
    }

    /// Deno 1 keeps the packages of its lock under another key, so reading one as current would
    /// find nothing in it.
    #[test]
    fn a_lock_of_another_version_is_unreadable() {
        for version in [r#""version": "3", "#, r#""version": "6", "#, ""] {
            let lock = format!(r#"{{ {version}"packages": {{}} }}"#);
            assert!(
                matches!(parse_lock(&lock), Err(CoreError::LockUnreadable(message)) if message.contains("deno install")),
                "{lock}"
            );
        }
        assert!(parse_lock(r#"{ "version": "4" }"#).is_ok());
    }

    #[test]
    fn reads_direct_and_graph_from_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        let lock_json = indoc! {r#"
            {
                "version": "5",
                "specifiers": {
                    "npm:lodash@4.17.15": "4.17.15",
                    "jsr:@std/path@1.0.0": "1.0.0"
                },
                "jsr": { "@std/path@1.0.0": { "integrity": "x" } },
                "npm": {
                    "lodash@4.17.15": { "integrity": "y" },
                    "ms@2.1.3": { "integrity": "z" }
                },
                "workspace": {
                    "dependencies": ["npm:lodash@4.17.15", "jsr:@std/path@1.0.0"]
                }
            }"#};
        std::fs::write(root.join("deno.lock"), lock_json).expect("write lock");
        let project = Project {
            root: root.clone(),
            kind: DENO_ID,
            manifest: root.join("deno.json"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let mut direct = DenoTool::read_deps(&project, DepScope::Direct).expect("direct");
        direct.sort_by(|a, b| a.package.name.cmp(&b.package.name));
        assert_eq!(direct.len(), 2);
        assert_eq!(direct[0].package.name, "@std/path");
        assert_eq!(direct[0].package.registry.as_deref(), Some(JSR));
        assert_eq!(direct[1].package.name, "lodash");
        assert_eq!(direct[1].package.registry.as_deref(), Some(NPM));

        let graph = DenoTool::read_deps(&project, DepScope::Graph).expect("graph");
        assert_eq!(graph.len(), 3); // + the transitive `ms`
        assert!(graph.iter().any(|d| d.package.name == "ms" && !d.direct));
    }

    /// A version 5 lock names an entry's tarball unless the public registry serves it, and an older
    /// one names none, which proves nothing.
    #[test]
    fn an_npm_entry_tells_where_it_comes_from() -> color_eyre::eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(dir.path())
            .ok_or_else(|| color_eyre::eyre::eyre!("non-UTF-8 path"))?;
        let project = Project::detected(root.to_owned(), DENO_ID, root.join("deno.json"));
        let corp = r#""tarball": "https://npm.corp.example/kit-1.0.0.tgz""#;
        for (version, entry, registry, artifact) in [
            (
                "5",
                r#""integrity": "sha512-kit""#,
                Some(NPM),
                Some(copy_artifact("sha512-kit", true)),
            ),
            (
                "5",
                &format!(r#""integrity": "sha512-kit", {corp}"#),
                Some(NPM),
                Some(copy_artifact("sha512-kit", false)),
            ),
            ("5", corp, None, None),
            (
                "4",
                r#""integrity": "sha512-kit""#,
                Some(NPM),
                Some(copy_artifact("sha512-kit", false)),
            ),
            ("4", "", None, None),
        ] {
            std::fs::write(
                root.join("deno.lock"),
                format!(r#"{{ "version": "{version}", "npm": {{ "kit@1.0.0": {{ {entry} }} }} }}"#),
            )?;
            let deps = DenoTool::read_deps(&project, DepScope::Graph)?;
            let read: Vec<_> = deps
                .iter()
                .map(|dep| {
                    (
                        dep.package.registry.as_deref(),
                        dep.artifacts.first().cloned(),
                    )
                })
                .collect();
            assert_eq!(read, [(registry, artifact)], "{version} {entry}");
        }
        Ok(())
    }

    /// The versions of a lock with `debug` imported at `debug` and `ms` locked at each of `ms`.
    fn locked(debug: &str, ms: &[&str]) -> Locked {
        let versions = |versions: &[&str]| versions.iter().map(ToString::to_string).collect();
        let package = |name: &str| (NPM, name.to_string());
        Locked {
            versions: HashMap::from([
                (package("debug"), versions(&[debug])),
                (package("ms"), versions(ms)),
            ]),
            imports: vec![LockedImport {
                package: package("debug"),
                range: "4".to_string(),
                version: debug.to_string(),
            }],
        }
    }

    #[test]
    fn a_locked_version_leaves_out_its_peers() {
        let lock = parse_lock(indoc! {r#"
            {
              "version": "5",
              "specifiers": { "npm:react-dom@18": "18.3.1_react@18.3.1" },
              "npm": {
                "react-dom@18.3.1": {},
                "react-dom@18.3.1_react@18.3.1": {},
                "react@18.3.1": {}
              },
              "workspace": { "members": { "app": { "dependencies": ["npm:react-dom@18"] } } }
            }
        "#})
        .expect("lock");
        let read = Locked::read(&lock);
        let package = (NPM, "react-dom".to_string());
        assert_eq!(read.versions[&package], ["18.3.1"]);
        let resolved = |import: &str| read.resolved(&Specifier::parse(import).expect(import));
        assert_eq!(resolved("npm:react-dom@^18.0.0"), Some("18.3.1"));
        assert_eq!(resolved("npm:react-dom@^17.0.0"), None);
    }

    fn change(name: &str, registry: &str, to: &str, downgrade: bool) -> Change {
        Change {
            package: PackageId::new(DENO_ID, name, Some(registry.to_string())),
            from: Version::new("4.3.5"),
            to: Version::new(to),
            kind: UpdateKind::Minor,
            downgrade,
            direct: true,
            members: Vec::new(),
        }
    }

    /// A target the resolve fell short of, or dropped, is a resolver conflict naming what the
    /// resolve left, since nothing shows a requirement capping it (#220).
    #[test]
    fn an_unreached_target_says_what_the_resolve_left() {
        let after = locked("4.3.6", &[]);
        let detail = |change: &Change| unreached_hold(change, &after).detail;

        let short = unreached_hold(&change("debug", NPM, "4.4.0", false), &after);
        assert_eq!(short.reason, SkipReason::ResolverConflict);
        assert_eq!(short.offending, None);
        assert_eq!(
            short.detail.as_deref(),
            Some("requested 4.4.0, resolved 4.3.6")
        );
        // A same-named entry from the other registry is not what the move left.
        for missing in [
            change("gone", NPM, "4.4.0", false),
            change("debug", JSR, "4.4.0", false),
        ] {
            assert_eq!(
                detail(&missing).as_deref(),
                Some("requested 4.4.0, which the resolve did not land")
            );
        }
    }

    /// An import has to land on its target, whatever version of the package another one keeps, and
    /// a transitive there or beyond in the direction of the move, whatever the project imports.
    #[test]
    fn reached_follows_the_import_or_the_direction() {
        let after = |import: &str, locked_at: &[&str]| {
            let mut after = locked(import, &[]);
            let versions = locked_at.iter().map(ToString::to_string).collect();
            after.versions.insert((NPM, "debug".to_string()), versions);
            after
        };
        let import = |to: &str, downgrade| change("debug", NPM, to, downgrade);
        let transitive = |to: &str, downgrade| Change {
            direct: false,
            ..change("debug", NPM, to, downgrade)
        };
        for (after, change, reached) in [
            (
                after("4.3.6", &["4.3.5", "4.3.6"]),
                import("4.3.6", false),
                true,
            ),
            (after("4.3.6", &["4.3.6"]), import("4.4.0", false), false),
            (after("4.4.1", &["4.4.1"]), import("4.4.0", false), false),
            (after("4.3.0", &["4.3.0"]), import("4.3.0", true), true),
            (after("4.3.5", &["4.3.5"]), import("4.3.6", false), false),
            (
                after("4.3.6", &["4.3.6"]),
                change("debug", JSR, "4.3.6", false),
                false,
            ),
            (
                after("4.2.0", &["4.2.0", "4.3.5"]),
                transitive("4.3.0", true),
                false,
            ),
            (
                after("4.2.0", &["4.2.0", "4.3.0"]),
                transitive("4.3.0", true),
                true,
            ),
            (
                after("5.0.0", &["4.4.1", "5.0.0"]),
                transitive("4.4.0", false),
                true,
            ),
        ] {
            assert_eq!(after.reached(&change), reached, "{change:?}");
        }
    }

    #[test]
    fn collateral_change_tags_registry_and_direction() {
        let up = collateral_change(NPM, "ms", "2.1.2", "2.1.3");
        assert_eq!(up.package.registry.as_deref(), Some(NPM));
        assert!(!up.downgrade);
        assert!(!up.direct);
        let down = collateral_change(JSR, "@std/path", "1.0.3", "1.0.2");
        assert_eq!(down.package.registry.as_deref(), Some(JSR));
        assert!(down.downgrade);
    }

    #[test]
    fn collateral_changes_surface_a_held_candidates_real_movement() {
        // `ms` is locked twice, so nothing says which copy became which.
        let before = locked("4.3.5", &["2.1.2", "2.1.3"]);
        let after = locked("4.3.7", &["2.1.3"]);

        // A held planned candidate has no applied row, yet the resolve still floated it off its
        // baseline. That net move must surface as a collateral row beside the held skip instead of
        // being silently dropped behind the planned name.
        let collateral = collateral_changes(&before, &after, &[]);
        assert_eq!(collateral.len(), 1);
        assert_eq!(collateral[0].package.name, "debug");
        assert_eq!(collateral[0].from.as_str(), "4.3.5");
        assert_eq!(collateral[0].to.as_str(), "4.3.7");

        // An applied row claiming a *different* landing (a directional overshoot the executor
        // re-verifies into a skip) does not mask the movement; a row landing exactly there does.
        let overshoot = [change("debug", NPM, "4.3.6", false)];
        assert_eq!(collateral_changes(&before, &after, &overshoot).len(), 1);
        let exact = [change("debug", NPM, "4.3.7", false)];
        assert_eq!(collateral_changes(&before, &after, &exact), []);
    }

    #[test]
    fn cutoff_arg_passes_absolute_verbatim_and_converts_spans() {
        assert_eq!(
            deno_cutoff_arg(Some("2024-09-01T00:00:00Z")).as_deref(),
            Some("2024-09-01T00:00:00Z")
        );
        assert_eq!(deno_cutoff_arg(Some("14 days")).as_deref(), Some("20160"));
        assert_eq!(deno_cutoff_arg(Some("2 hours")).as_deref(), Some("120"));
        assert_eq!(deno_cutoff_arg(None), None);
    }

    /// Only the version requirement of the imports a change moves is replaced, in every one of them.
    #[test]
    fn a_move_edits_the_range_of_each_import_it_covers() {
        let manifest = indoc! {r#"
            {
              "scopes": { "https://example.com/": { "debug": "npm:debug@^4.0.0" } },
              "imports": {
                "npm:debug@^4.0.0": "npm:debug@^4.0.0",
                "debug/node": "npm:debug@~4.3.0/src/node.js",
                "debug-old": "npm:debug@^3.0.0",
                "ms": "npm:ms@^2.0.0",
                "path": "jsr:@std/path@^1.0.0"
              }
            }
        "#};
        let mut before = locked("4.3.5", &["2.1.2"]);
        for (range, version) in [("~4.3.0", "4.3.5"), ("3", "3.2.7")] {
            before.imports.push(LockedImport {
                package: (NPM, "debug".to_string()),
                range: range.to_string(),
                version: version.to_string(),
            });
        }
        let changes = [change("debug", NPM, "4.4.0", false)];

        let moved = move_imports(manifest, &changes, &before, &|_, target| target.to_string());
        let expected = manifest
            .replace(r#": "npm:debug@^4.0.0","#, r#": "npm:debug@4.4.0","#)
            .replace("npm:debug@~4.3.0/src", "npm:debug@4.4.0/src");
        assert_eq!(moved, expected);
    }

    /// The pins go, except for a specifier that a package or the project had before as well, and
    /// everything else keeps its bytes.
    #[test]
    fn the_pins_leave_the_lock_alone() {
        let before = indoc! {r#"
            {
              "version": "5",
              "specifiers": { "npm:kept@1.0.0": "1.0.0" }
            }
        "#};
        let lock = indoc! {r#"
            {
              "version": "5",
              "specifiers": {
                "jsr:@std/fmt@1": "1.0.3",
                "jsr:@std/fmt@1.0.3": "1.0.3",
                "jsr:@std/path@1.1.0": "1.1.0",
                "npm:kept@1.0.0": "1.0.0",
                "npm:react-dom@18": "18.3.1_react@18.3.1",
                "npm:react-dom@18.3.1": "18.3.1_react@18.3.1"
              },
              "jsr": {
                "@std/fmt@1.0.3": {
                  "integrity": "a",
                  "dependencies": [
                    "jsr:@std/path@1.1.0"
                  ]
                }
              },
              "workspace": {
                "dependencies": [
                  "jsr:@std/fmt@1",
                  "jsr:@std/fmt@1.0.3"
                ],
                "members": {
                  "app": {
                    "dependencies": [
                      "jsr:@std/path@1",
                      "jsr:@std/path@1.1.0",
                      "npm:kept@1.0.0",
                      "npm:react-dom@18",
                      "npm:react-dom@18.3.1"
                    ]
                  }
                }
              }
            }
        "#};
        let pins = [
            "jsr:@std/fmt@1.0.3",
            "jsr:@std/path@1.1.0",
            "npm:kept@1.0.0",
            "npm:react-dom@18.3.1",
        ];

        let unpinned = without_pins(lock, &pins.map(String::from).into(), before);

        let gone = [
            r#"    "jsr:@std/fmt@1.0.3": "1.0.3",
"#,
            r#",
    "npm:react-dom@18.3.1": "18.3.1_react@18.3.1""#,
            r#",
      "jsr:@std/fmt@1.0.3""#,
            r#"          "jsr:@std/path@1.1.0",
"#,
            r#"          "npm:kept@1.0.0",
"#,
            r#",
          "npm:react-dom@18.3.1""#,
        ];
        let expected = gone
            .iter()
            .fold(lock.to_string(), |lock, gone| lock.replacen(gone, "", 1));
        assert_eq!(unpinned.as_deref(), Some(expected.as_str()));
    }
}
