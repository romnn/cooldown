//! Inputs and output placement for a private pnpm invocation.

use crate::lock::{NodeLock, Pnpm, check_pnpm_copy_paths};
use crate::nodecmd::{EnvOverride, NodeCmd};
use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use cooldown_adapter_util::canonical_path;
use cooldown_core::{
    CoreError, LockStatus, ProjectInputSnapshot, ProjectMutationFile, ProjectMutationState, Result,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};

const LOCKFILE: &str = "pnpm-lock.yaml";
const WORKSPACE: &str = "pnpm-workspace.yaml";
const MANIFESTS: &[&str] = &["package.json", "package.yaml", "package.json5"];
const CONFIG_FILES: &[&str] = &[
    WORKSPACE,
    LOCKFILE,
    ".npmrc",
    ".pnpmfile.cjs",
    ".pnpmfile.mjs",
    ".mise.toml",
    "mise.toml",
    "mise.local.toml",
    ".mise.local.toml",
    ".tool-versions",
    "mise.lock",
    ".node-version",
    ".nvmrc",
    ".corepack.env",
];

pub(super) async fn run(
    cmd: &NodeCmd,
    source: &Utf8Path,
    state: &mut ProjectMutationState,
    args: Vec<String>,
    verification_cache: Option<&Utf8Path>,
) -> Result<Result<()>> {
    let file = Utf8Path::new(LOCKFILE);
    let expected = state.files().to_vec();
    let result = state
        .run_native(
            &[],
            resolve(cmd, source, &expected, args, verification_cache),
            |_| false,
        )
        .await?;
    let Resolved {
        probe,
        copy,
        hooks,
        result,
    } = match result {
        Ok(resolved) => resolved,
        Err(error) => return Ok(Err(error)),
    };
    // Keep the copies alive until publication. Removing a large tree can take long enough for
    // the source inputs to change after this check.
    probe.validate(source)?;
    copy.validate(hooks)?;
    match result {
        Ok(lock) => {
            state.write_owned(file, &lock)?;
            Ok(Ok(()))
        }
        Err(error) => Ok(Err(error)),
    }
}

struct Resolved {
    probe: Probe,
    copy: Copy,
    hooks: bool,
    result: Result<Vec<u8>>,
}

async fn resolve(
    cmd: &NodeCmd,
    source: &Utf8Path,
    expected: &[ProjectMutationFile],
    mut args: Vec<String>,
    verification_cache: Option<&Utf8Path>,
) -> Result<Resolved> {
    let lock = expected
        .iter()
        .find(|file| file.path() == Utf8Path::new(LOCKFILE))
        .and_then(ProjectMutationFile::contents);
    if let Some(lock) = lock {
        check_pnpm_copy_paths(lock)?;
    }
    let probe = Probe::new(source)?;
    let env = probe.environment();
    let query = ["config", "list", "--json"].map(str::to_owned);
    let listing = cmd
        .confidential_stdout(&probe.root, &query, &env)
        .await
        .map_err(setup)?;
    let cache = configured_cache(source, &listing)?;
    let hooks = has_hooks(source, &listing);
    let shared_cache = cache.as_ref().map(|cache| cache.path.as_path());
    // Hooks copy the whole tree, so their members need no version probe.
    let members = if hooks {
        Reach::everything()
    } else {
        probe.members(cmd, lock).await?
    };
    let mut copy = Copy::new(source, expected, hooks, shared_cache, members)?;
    probe.validate(source)?;
    if has_hooks(&copy.root, &listing) != hooks {
        return Err(CoreError::LockConflict(
            "pnpmfile hooks changed during resolver setup".to_owned(),
        ));
    }
    if hooks {
        let version = read_version(cmd, &copy.root, &probe_environment(&copy.root))
            .await
            .map_err(setup)?;
        require_safe_hook_version(&version)?;
        copy.restore_pristine()?;
    }
    args.push(format!("--config.lockfile-dir={}", copy.root));
    let mut execution_env = copy.environment(hooks);
    if let Some(cache) = cache.filter(|cache| cache.relative && verification_cache.is_none()) {
        execution_env.extend(
            ["NPM_CONFIG_CACHE_DIR", "PNPM_CONFIG_CACHE_DIR"].map(|name| EnvOverride {
                name,
                value: cache.path.as_str().into(),
            }),
        );
    }
    if let Some(cache) = verification_cache {
        super::clear_verification_records(cache)?;
    }
    let output = cmd
        .output_overriding(&copy.root, &args, &execution_env)
        .await?;
    let stale: fn(&str) -> bool = if verification_cache.is_some() {
        Pnpm::verify_refusal_is_stale
    } else {
        |_| false
    };
    let staged = cmd
        .lock_status(source, &output, LOCKFILE, stale)
        .map_err(|error| as_source_failure(error, &copy.root, source))
        .and_then(|report| {
            if report.status == LockStatus::Stale {
                Err(CoreError::StaleLock(
                    report.detail.replace(copy.root.as_str(), source.as_str()),
                ))
            } else {
                let lock = copy.read_lock(Utf8Path::new(LOCKFILE))?;
                check_pnpm_copy_paths(&lock)?;
                Ok(lock)
            }
        });
    // These pnpm releases preserve the cache argument over updateConfig. A successful native
    // hook may deliberately trust the lock and leave no verification record.
    if staged.is_ok()
        && !hooks
        && let Some(cache) = verification_cache
    {
        ensure_verification_recorded(cmd, &probe, cache).await?;
    }
    Ok(Resolved {
        probe,
        copy,
        hooks,
        result: staged,
    })
}

/// A failure of pnpm in the copy at `root`, as it reads for the project at `source`.
///
/// pnpm colors its error header under an inherited `FORCE_COLOR`, and recovery and the held row
/// both read that header, so the text loses its escapes too.
fn as_source_failure(error: CoreError, root: &Utf8Path, source: &Utf8Path) -> CoreError {
    let CoreError::Tool {
        tool,
        termination,
        stderr,
    } = error
    else {
        return error;
    };
    let stderr = stderr
        .lines()
        .map(crate::lock::strip_ansi)
        .collect::<Vec<_>>()
        .join("\n");
    CoreError::Tool {
        tool,
        termination,
        stderr: stderr.replace(root.as_str(), source.as_str()),
    }
}

async fn read_version(cmd: &NodeCmd, root: &Utf8Path, env: &[EnvOverride]) -> Result<String> {
    cmd.confidential_stdout(root, &["--version".to_owned()], env)
        .await
}

async fn ensure_verification_recorded(
    cmd: &NodeCmd,
    probe: &Probe,
    cache: &Utf8Path,
) -> Result<()> {
    if cache.join(super::VERIFICATION_RECORDS).is_file()
        || !read_version(cmd, &probe.root, &probe.environment())
            .await
            .is_ok_and(|version| crate::admissions::records_verifications(&version))
    {
        return Ok(());
    }
    let args = ["config", "get", "trustLockfile", "--json"].map(str::to_owned);
    let trust = cmd
        .confidential_stdout(&probe.root, &args, &probe.environment())
        .await?;
    if trust.trim() == "true" {
        return Ok(());
    }
    Err(CoreError::System(
        "pnpm did not use the verification cache cooldown provided, so its verdict cannot be trusted".to_owned(),
    ))
}

pub(super) struct Copy {
    scratch: tempfile::TempDir,
    source: Utf8PathBuf,
    pub(super) root: Utf8PathBuf,
    inputs: Inputs,
    members: Reach,
    shared_cache: Option<Utf8PathBuf>,
    snapshot: ProjectInputSnapshot,
    pristine: Option<Utf8PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Manifests,
    LocalPackages,
    Scripts,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Entries {
    files: BTreeSet<Utf8PathBuf>,
    links: BTreeMap<Utf8PathBuf, Link>,
}

#[derive(Debug, PartialEq, Eq)]
struct Link {
    target: Utf8PathBuf,
    directory: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct Inputs {
    scope: Scope,
    entries: Entries,
}

struct Probe {
    _scratch: tempfile::TempDir,
    root: Utf8PathBuf,
    paths: Vec<Utf8PathBuf>,
    snapshot: ProjectInputSnapshot,
}

impl Probe {
    fn new(source: &Utf8Path) -> Result<Self> {
        check_workspace_root(source)?;
        let (scratch, root) = scratch(source)?;
        let paths = Self::paths(source);
        let snapshot = ProjectInputSnapshot::capture_with_contents(&paths, |path, bytes, _| {
            let name = path
                .file_name()
                .ok_or_else(|| setup("pnpm probe input has no filename"))?;
            Ok(std::fs::write(root.join(name), bytes)?)
        })?;
        Ok(Self {
            _scratch: scratch,
            root,
            paths,
            snapshot,
        })
    }

    fn environment(&self) -> Vec<EnvOverride> {
        probe_environment(&self.root)
    }

    fn paths(source: &Utf8Path) -> Vec<Utf8PathBuf> {
        MANIFESTS
            .iter()
            .chain(CONFIG_FILES)
            .map(|name| source.join(name))
            .filter(|path| path.is_file())
            .collect()
    }

    /// The directories pnpm may find members in, and those `lock` already resolves as importers.
    ///
    /// The patterns are read from the configuration the probe holds and validates, so they match
    /// the bytes pnpm reads.
    /// pnpm keeps a recorded importer whether or not the patterns find it.
    async fn members(&self, cmd: &NodeCmd, lock: Option<&[u8]>) -> Result<Reach> {
        let patterns = if let Some(patterns) = member_patterns(&self.root)? {
            patterns
        } else {
            let version = read_version(cmd, &self.root, &self.environment()).await;
            default_member_patterns(&version.map_err(setup)?)
        };
        let importers = lock
            .and_then(|lock| std::str::from_utf8(lock).ok())
            .map(crate::lock::pnpm_importer_paths)
            .unwrap_or_default();
        Ok(Reach::members(&patterns).with_importers(&importers))
    }

    fn validate(&self, source: &Utf8Path) -> Result<()> {
        if self.paths != Self::paths(source) {
            return Err(CoreError::LockConflict(
                "pnpm's configuration inputs changed during resolver setup".to_owned(),
            ));
        }
        self.snapshot.validate()
    }
}

impl Copy {
    fn new(
        source: &Utf8Path,
        expected: &[ProjectMutationFile],
        hooks: bool,
        shared_cache: Option<&Utf8Path>,
        members: Reach,
    ) -> Result<Self> {
        let source = canonical_path(source)?;
        check_workspace_root(&source)?;
        let shared_cache =
            shared_cache.map(|path| canonical_path(path).unwrap_or_else(|_| path.to_owned()));
        if shared_cache.as_deref() == Some(source.as_path()) {
            return Err(setup(
                "the configured metadata cache is the workspace directory",
            ));
        }
        let inputs = Inputs::discover(&source, hooks, shared_cache.as_deref(), &members)?;
        let (scratch, root) = scratch(&source)?;
        let pristine = if hooks {
            let parent = root
                .parent()
                .and_then(Utf8Path::parent)
                .ok_or_else(|| setup("the resolver copy has no staging directory"))?;
            let name = root
                .file_name()
                .ok_or_else(|| setup("the resolver copy has no name"))?;
            let path = parent.join("pristine").join(name);
            std::fs::create_dir_all(&path)?;
            Some(path)
        } else {
            None
        };
        let roots = [Some(&root), pristine.as_ref()];
        for tree in roots.into_iter().flatten() {
            stage_links(tree, &root, &inputs.entries.links)?;
        }
        let paths: Vec<_> = inputs
            .entries
            .files
            .iter()
            .map(|file| source.join(file))
            .collect();
        let snapshot =
            ProjectInputSnapshot::capture_with_contents(&paths, |path, bytes, permissions| {
                let relative = path.strip_prefix(&source).map_err(setup)?;
                for tree in roots.into_iter().flatten() {
                    let to = tree.join(relative);
                    create_parent(&to)?;
                    std::fs::write(&to, bytes)?;
                    std::fs::set_permissions(to, permissions.clone())?;
                }
                Ok(())
            })?;
        for input in expected {
            let actual = match std::fs::read(root.join(input.path())) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            if actual.as_deref() != input.contents() {
                return Err(CoreError::LockConflict(format!(
                    "{} changed while cooldown copied the workspace",
                    source.join(input.path())
                )));
            }
        }
        Ok(Self {
            scratch,
            source,
            root,
            inputs,
            members,
            shared_cache,
            snapshot,
            pristine,
        })
    }

    /// Keep the pathname the version probe used without keeping its bootstrap writes.
    fn restore_pristine(&mut self) -> Result<()> {
        let pristine = self
            .pristine
            .take()
            .ok_or_else(|| setup("the version probe has no pristine replacement"))?;
        std::fs::rename(&self.root, self.scratch.path().join("version-probe"))?;
        std::fs::rename(pristine, &self.root)?;
        Ok(())
    }

    pub(super) fn validate(&self, hooks: bool) -> Result<()> {
        let inputs = Inputs::discover(
            &self.source,
            hooks,
            self.shared_cache.as_deref(),
            &self.members,
        )?;
        if inputs != self.inputs {
            return Err(CoreError::LockConflict(
                "pnpm workspace inputs changed while cooldown resolved the lock".to_owned(),
            ));
        }
        self.snapshot.validate()
    }

    pub(super) fn read_lock(&self, name: &Utf8Path) -> Result<Vec<u8>> {
        let path = self.root.join(name);
        if !std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
            return Err(CoreError::LockUnreadable(format!(
                "pnpm left no regular {LOCKFILE} in its resolver copy"
            )));
        }
        Ok(std::fs::read(path)?)
    }

    pub(super) fn environment(&self, hooks: bool) -> Vec<EnvOverride> {
        environment(&self.root, hooks)
    }
}

impl Inputs {
    /// Collects the manifests and configuration of the root and of every directory `members`
    /// reaches.
    ///
    /// A local package or a script may read any file, so either widens the copy to the whole tree.
    fn discover(
        source: &Utf8Path,
        hooks: bool,
        cache: Option<&Utf8Path>,
        members: &Reach,
    ) -> Result<Self> {
        let everything = Reach::everything();
        let (mut scope, reach) = if hooks {
            (Scope::Scripts, &everything)
        } else {
            (Scope::Manifests, members)
        };
        let mut entries = collect(source, scope, cache, reach)?;
        if scope == Scope::Manifests {
            for path in &entries.files {
                let Some(name) = path.file_name() else {
                    continue;
                };
                if !MANIFESTS.contains(&name) && name != WORKSPACE {
                    continue;
                }
                let content = std::fs::read_to_string(source.join(path))?;
                // pnpm runs this script only from the root manifest.
                if path.parent() == Some(Utf8Path::new(""))
                    && content.contains("pnpm:devPreinstall")
                {
                    scope = Scope::Scripts;
                    break;
                }
                if declares_local_packages(name, &content) {
                    scope = Scope::LocalPackages;
                }
            }
            if scope != Scope::Manifests {
                entries = collect(source, scope, cache, &everything)?;
            }
        }
        for path in crate::patches::declared_patch_paths(source) {
            let path = workspace_relative(Utf8Path::new(""), Utf8Path::new(&path))?;
            if source.join(&path).is_file() {
                entries.files.insert(path);
            }
        }
        Ok(Self { scope, entries })
    }
}

/// The fields of a manifest, its `pnpm` field and `pnpm-workspace.yaml` whose values pnpm
/// resolves as dependency specifiers.
const DECLARATIONS: &[&str] = &[
    "dependencies",
    "devDependencies",
    "optionalDependencies",
    "peerDependencies",
    "overrides",
    "resolutions",
    "catalog",
    "catalogs",
    "packageExtensions",
];

/// Whether a manifest or `pnpm-workspace.yaml` declares a package pnpm reads from a local path,
/// which can lie outside every member.
///
/// pnpm reads a linked directory's manifest for the version it offers peers, and an injected
/// directory's like a `file:` range.
/// A file cooldown cannot decode as strict JSON or YAML may declare one.
fn declares_local_packages(name: &str, content: &str) -> bool {
    let content = content.trim_start_matches('\u{feff}');
    let document = if name == "package.yaml" || name == WORKSPACE {
        serde_saphyr::from_str::<Value>(content).ok()
    } else {
        serde_json::from_str::<Value>(content).ok()
    };
    let Some(document) = document else {
        return true;
    };
    [Some(&document), document.get("pnpm")]
        .into_iter()
        .flatten()
        .any(|fields| {
            let injected = fields
                .get("dependenciesMeta")
                .and_then(Value::as_object)
                .is_some_and(|meta| {
                    meta.values()
                        .any(|meta| meta.get("injected") == Some(&Value::Bool(true)))
                });
            injected
                || DECLARATIONS
                    .iter()
                    .filter_map(|field| fields.get(field))
                    .any(holds_local_specifier)
        })
}

fn holds_local_specifier(value: &Value) -> bool {
    match value {
        Value::String(specifier) => is_local_specifier(specifier),
        Value::Array(items) => items.iter().any(holds_local_specifier),
        Value::Object(fields) => fields.values().any(holds_local_specifier),
        _ => false,
    }
}

/// Whether pnpm resolves `specifier` from a path, as its local resolver recognizes one.
fn is_local_specifier(specifier: &str) -> bool {
    let specifier = specifier.trim();
    let drive = specifier.as_bytes().get(1) == Some(&b':')
        && specifier.starts_with(|first: char| first.is_ascii_alphabetic());
    ["file:", "link:"]
        .iter()
        .any(|protocol| specifier.contains(protocol))
        || specifier
            .split_once("workspace:")
            .is_some_and(|(_, path)| path.starts_with(['.', '/', '\\']))
        || specifier.starts_with('.')
        || drive
        || !specifier.contains(':') && specifier.contains(['/', '\\'])
        || !specifier.contains("://")
            && [".tgz", ".tar.gz", ".tar"]
                .iter()
                .any(|archive| specifier.to_ascii_lowercase().ends_with(archive))
}

/// The workspace-relative directories pnpm may find members in, as far as bounding the copy needs.
///
/// pnpm applies its own `packages` patterns to the copy, so a pattern here is only an upper bound
/// on where they match: a segment with glob syntax matches any name, and from a segment that may
/// span directories (`**`, a brace, an extglob, an escape) on, everything below matches.
/// A pattern that may leave the root, absolute or through `..`, bounds nothing.
/// Names compare without case, as a case-insensitive filesystem matches them.
/// Negated patterns only remove members, so they are left out, and the root is always a member.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reach(Vec<Vec<Segment>>);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    Name(String),
    Any,
    Rest,
}

/// Where a directory lies against one pattern.
enum Relation {
    Apart,
    /// A match may lie below the directory.
    Above,
    /// The directory may match.
    Match,
}

impl Reach {
    /// pnpm's members of a workspace whose `pnpm-workspace.yaml` lists `patterns`.
    fn members(patterns: &[String]) -> Self {
        let mut reach = vec![Vec::new()];
        let negated = |pattern: &&String| pattern.starts_with('!') && !pattern.starts_with("!(");
        for pattern in patterns.iter().filter(|pattern| !negated(pattern)) {
            let leaves = pattern.starts_with('/')
                || pattern.get(1..2) == Some(":")
                || pattern.split('/').any(|part| part == "..");
            if leaves {
                reach.push(vec![Segment::Rest]);
                continue;
            }
            let mut segments = Vec::new();
            for part in pattern.split('/') {
                if part.is_empty() || part == "." {
                    continue;
                }
                if part.contains("**") || part.contains(['{', '(', '\\']) {
                    segments.push(Segment::Rest);
                    break;
                }
                segments.push(if part.contains(['*', '?', '[']) {
                    Segment::Any
                } else {
                    Segment::Name(part.to_lowercase())
                });
            }
            reach.push(segments);
        }
        Self(reach)
    }

    /// Adds the directories a lock records as importers, each by its literal path.
    fn with_importers(mut self, importers: &HashSet<String>) -> Self {
        for importer in importers {
            let names = Utf8Path::new(importer)
                .components()
                .filter_map(|part| match part {
                    Utf8Component::Normal(name) => Some(Segment::Name(name.to_lowercase())),
                    _ => None,
                });
            self.0.push(names.collect());
        }
        self
    }

    fn everything() -> Self {
        Self(vec![vec![Segment::Rest]])
    }

    /// Whether pnpm may find a member at or below `directory`.
    fn enters(&self, directory: &Utf8Path) -> bool {
        self.relations(directory)
            .any(|relation| !matches!(relation, Relation::Apart))
    }

    /// Whether `directory` may be a member.
    fn holds(&self, directory: &Utf8Path) -> bool {
        self.relations(directory)
            .any(|relation| matches!(relation, Relation::Match))
    }

    fn relations(&self, path: &Utf8Path) -> impl Iterator<Item = Relation> {
        self.0.iter().map(move |pattern| {
            let mut names = path.components().map(|name| name.as_str());
            for segment in pattern {
                match (segment, names.next()) {
                    (Segment::Rest, _) => return Relation::Match,
                    (_, None) => return Relation::Above,
                    (Segment::Any, Some(_)) => {}
                    (Segment::Name(expected), Some(name)) if *expected == name.to_lowercase() => {}
                    (Segment::Name(_), Some(_)) => return Relation::Apart,
                }
            }
            if names.next().is_none() {
                Relation::Match
            } else {
                Relation::Apart
            }
        })
    }
}

/// The `packages` patterns `pnpm-workspace.yaml` lists, or `None` where pnpm's default applies.
fn member_patterns(source: &Utf8Path) -> Result<Option<Vec<String>>> {
    #[derive(serde::Deserialize)]
    struct Workspace {
        packages: Option<Vec<String>>,
    }
    let path = source.join(WORKSPACE);
    if !path.is_file() {
        return Ok(Some(Vec::new()));
    }
    let content = std::fs::read_to_string(path)?;
    let workspace = serde_saphyr::from_str::<Option<Workspace>>(&content).map_err(setup)?;
    Ok(workspace.and_then(|workspace| workspace.packages))
}

/// The members pnpm `version` finds where `pnpm-workspace.yaml` lists no `packages`.
///
/// Up to 10.4 pnpm's project finder falls back to every directory; 10.5 made it the root alone.
fn default_member_patterns(version: &str) -> Vec<String> {
    let root_only = semver::Version::parse(version.trim())
        .is_ok_and(|version| version >= semver::Version::new(10, 5, 0));
    if root_only {
        Vec::new()
    } else {
        vec!["**".to_owned()]
    }
}

fn workspace_relative(directory: &Utf8Path, path: &Utf8Path) -> Result<Utf8PathBuf> {
    let mut relative = directory.to_owned();
    for component in path.components() {
        match component {
            Utf8Component::Normal(name) => relative.push(name),
            Utf8Component::CurDir => {}
            Utf8Component::ParentDir if relative.pop() => {}
            _ => return Err(setup(format!("the path {path} leaves the pnpm workspace"))),
        }
    }
    Ok(relative)
}

/// Collects the `scope` inputs of every directory `reach` enters.
fn collect(
    root: &Utf8Path,
    scope: Scope,
    cache: Option<&Utf8Path>,
    reach: &Reach,
) -> Result<Entries> {
    let mut walk = Walk {
        root,
        scope,
        cache,
        reach,
        entries: Entries::default(),
    };
    walk.visit(Utf8Path::new(""), Utf8Path::new(""), &mut Vec::new())?;
    Ok(walk.entries)
}

struct Walk<'a> {
    root: &'a Utf8Path,
    scope: Scope,
    cache: Option<&'a Utf8Path>,
    reach: &'a Reach,
    entries: Entries,
}

impl Walk<'_> {
    /// Visits `physical`, the directory pnpm reads at `logical` through any directory links.
    ///
    /// Patterns match the path pnpm sees, and the copy keeps the real one behind the recreated
    /// link.
    /// Like pnpm's glob, the walk follows a link into a directory only once on its way down, and
    /// `followed` holds the targets it is still inside.
    fn visit(
        &mut self,
        logical: &Utf8Path,
        physical: &Utf8Path,
        followed: &mut Vec<Utf8PathBuf>,
    ) -> Result<()> {
        let member = self.reach.holds(logical);
        for entry in std::fs::read_dir(self.root.join(physical))? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|name| setup(name.to_string_lossy()))?;
            if name == ".git"
                || (self.scope != Scope::Scripts
                    && ["node_modules", "bower_components"].contains(&name.as_str()))
            {
                continue;
            }
            let seen = logical.join(&name);
            let path = physical.join(&name);
            let source = self.root.join(&path);
            if self.cache == Some(source.as_path()) {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                if self.reach.enters(&seen) {
                    self.visit(&seen, &path, followed)?;
                }
            } else if kind.is_symlink()
                && self.reach.enters(&seen)
                && (source.is_dir() || self.scope == Scope::Scripts && source.is_file())
            {
                let reached = canonical_path(&source)?;
                let target = reached
                    .strip_prefix(self.root)
                    .map_err(|_| setup(format!("{source} links outside the pnpm workspace")))?;
                if target.components().any(|part| {
                    part.as_str() == ".git"
                        || (self.scope != Scope::Scripts
                            && matches!(part.as_str(), "node_modules" | "bower_components"))
                }) {
                    return Err(setup(format!(
                        "{source} links into an excluded workspace directory"
                    )));
                }
                let directory = reached.is_dir();
                // A whole-tree walk reaches every directory at its real path as well.
                if directory
                    && self.scope == Scope::Manifests
                    && !followed.iter().any(|entered| entered == target)
                {
                    followed.push(target.to_owned());
                    self.visit(&seen, target, followed)?;
                    followed.pop();
                }
                self.entries.links.insert(
                    path,
                    Link {
                        target: target.to_owned(),
                        directory,
                    },
                );
            } else if member
                && (self.scope != Scope::Manifests
                    || MANIFESTS.contains(&name.as_str())
                    || CONFIG_FILES.contains(&name.as_str()))
                && (kind.is_file() || (kind.is_symlink() && source.is_file()))
            {
                self.entries.files.insert(path);
            }
        }
        Ok(())
    }
}

fn scratch(source: &Utf8Path) -> Result<(tempfile::TempDir, Utf8PathBuf)> {
    let scratch = tempfile::Builder::new()
        .prefix("cooldown-pnpm-")
        .tempdir()?;
    let directory = Utf8Path::from_path(scratch.path())
        .ok_or_else(|| setup("the resolver copy path is not UTF-8"))?;
    let root = canonical_path(directory)?.join("workspace").join(
        source
            .file_name()
            .ok_or_else(|| setup("the pnpm project has no directory name"))?,
    );
    std::fs::create_dir_all(&root)?;
    Ok((scratch, root))
}

fn create_parent(path: &Utf8Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn stage_links(
    root: &Utf8Path,
    execution_root: &Utf8Path,
    links: &BTreeMap<Utf8PathBuf, Link>,
) -> std::io::Result<()> {
    for (link, target) in links {
        let to = root.join(link);
        create_parent(&to)?;
        if target.directory {
            std::fs::create_dir_all(root.join(&target.target))?;
        }
        if cfg!(windows) && target.directory {
            create_directory_link(&execution_root.join(&target.target), &to)?;
            continue;
        }
        let mut relative = Utf8PathBuf::new();
        if let Some(parent) = link.parent() {
            for _ in parent.components() {
                relative.push("..");
            }
        }
        relative.push(&target.target);
        if relative.as_str().is_empty() {
            relative.push(".");
        }
        create_link(&relative, &to)?;
    }
    Ok(())
}

fn check_workspace_root(source: &Utf8Path) -> Result<()> {
    if !source.join(WORKSPACE).is_file()
        && source
            .ancestors()
            .skip(1)
            .any(|ancestor| ancestor.join(WORKSPACE).is_file())
    {
        return Err(setup(
            "the pnpm workspace root may be above the lock cooldown can publish",
        ));
    }
    for (name, value) in std::env::vars_os() {
        let Some(key) = name.to_str() else { continue };
        if value.is_empty() {
            continue;
        }
        if ["NPM_CONFIG_WORKSPACE_DIR", "PNPM_CONFIG_WORKSPACE_DIR"]
            .iter()
            .any(|setting| key.eq_ignore_ascii_case(setting))
        {
            return Err(setup(
                "pnpm's workspace directory override cannot be reproduced",
            ));
        }
        if ["NPM_CONFIG_LOCKFILE_DIR", "PNPM_CONFIG_LOCKFILE_DIR"]
            .iter()
            .any(|setting| key.eq_ignore_ascii_case(setting))
        {
            check_lock_directory(source, &value.to_string_lossy())?;
        }
    }
    let workspace = source.join(WORKSPACE);
    if workspace.is_file() {
        #[derive(serde::Deserialize)]
        struct Placement {
            #[serde(rename = "lockfileDir", alias = "lockfile-dir")]
            lockfile: Option<String>,
        }
        let content = std::fs::read_to_string(&workspace)?;
        let placement = serde_saphyr::from_str::<Option<Placement>>(&content).map_err(setup)?;
        if let Some(path) = placement.and_then(|placement| placement.lockfile) {
            check_lock_directory(source, &path)?;
        }
    }
    let npmrc = source.join(".npmrc");
    if npmrc.is_file() {
        let content = std::fs::read_to_string(npmrc)?;
        for line in content.lines() {
            if let Some((key, path)) = line.split_once('=')
                && key.trim().eq_ignore_ascii_case("lockfile-dir")
            {
                check_lock_directory(source, path.trim().trim_matches(['"', '\'']))?;
            }
        }
    }
    Ok(())
}

fn check_lock_directory(source: &Utf8Path, setting: &str) -> Result<()> {
    let chosen = canonical_path(&source.join(setting));
    if chosen.ok().as_deref() != Some(source) {
        return Err(setup(
            "pnpm's configured lock directory is outside the workspace",
        ));
    }
    Ok(())
}

struct MetadataCache {
    path: Utf8PathBuf,
    relative: bool,
}

fn configured_cache(source: &Utf8Path, listing: &str) -> Result<Option<MetadataCache>> {
    let config: serde_json::Map<String, Value> = serde_json::from_str(listing)
        .map_err(|_| setup("pnpm printed an unreadable resolver configuration"))?;
    let mut cache = None;
    for (key, value) in config {
        match key.replace('-', "").to_ascii_lowercase().as_str() {
            "sharedworkspacelockfile" if value == false => {
                return Err(setup(
                    "pnpm manages separate lockfiles for the workspace members",
                ));
            }
            "gitbranchlockfile"
            | "mergegitbranchlockfiles"
            | "mergegitbranchlockfilesbranchpattern"
            | "configdependencies"
                if !value.is_null()
                    && value != false
                    && !value.as_object().is_some_and(serde_json::Map::is_empty) =>
            {
                return Err(setup(format!(
                    "pnpm's {key} setting cannot be reproduced in the resolver copy"
                )));
            }
            "cachedir" => {
                if let Some(path) = value.as_str().map(Utf8Path::new) {
                    cache = Some(MetadataCache {
                        path: source.join(path),
                        relative: path.is_relative(),
                    });
                }
            }
            _ => {}
        }
    }
    Ok(cache)
}

pub(super) fn has_hooks(root: &Utf8Path, listing: &str) -> bool {
    if explicitly_ignores_hooks(root) {
        return false;
    }
    if crate::admissions::configures_pnpmfile(listing) {
        return true;
    }
    let explicit =
        serde_json::from_str::<serde_json::Map<String, Value>>(listing).is_ok_and(|config| {
            config
                .iter()
                .any(|(key, value)| key.eq_ignore_ascii_case("pnpmfile") && value.is_array())
        });
    !explicit
        && [".pnpmfile.mjs", ".pnpmfile.cjs"]
            .iter()
            .any(|name| root.join(name).exists())
}

fn explicitly_ignores_hooks(root: &Utf8Path) -> bool {
    let mut environment = std::env::vars_os().filter_map(|(key, value)| {
        let key = key.to_str()?;
        (key.eq_ignore_ascii_case("NPM_CONFIG_IGNORE_PNPMFILE")
            || key.eq_ignore_ascii_case("PNPM_CONFIG_IGNORE_PNPMFILE"))
        .then(|| {
            value
                .to_str()
                .is_some_and(|value| value.eq_ignore_ascii_case("true"))
        })
    });
    if let Some(first) = environment.next() {
        return first && environment.all(|ignore| ignore);
    }
    let workspace = std::fs::read_to_string(root.join(WORKSPACE))
        .ok()
        .and_then(|contents| serde_saphyr::from_str::<Value>(&contents).ok())
        .and_then(|document| document.get("ignorePnpmfile").and_then(Value::as_bool));
    let npmrc = std::fs::read_to_string(root.join(".npmrc"))
        .ok()
        .and_then(|contents| {
            contents
                .lines()
                .filter_map(|line| {
                    let (key, value) = line.split_once('=')?;
                    key.trim()
                        .eq_ignore_ascii_case("ignore-pnpmfile")
                        .then(|| value.trim().eq_ignore_ascii_case("true"))
                })
                .next_back()
        });
    [workspace, npmrc].contains(&Some(true)) && ![workspace, npmrc].contains(&Some(false))
}

pub(super) fn require_safe_hook_version(version: &str) -> Result<()> {
    let supported =
        semver::Version::parse(version.trim()).is_ok_and(|version| match version.major {
            11 => version >= semver::Version::new(11, 28, 1),
            12 => version >= semver::Version::new(12, 8, 0),
            _ => false,
        });
    if supported {
        return Ok(());
    }
    Err(setup(
        "pnpmfile hooks need pnpm 11.28.1 or later in the 11.x series, or 12.8 or later in the 12.x series, to confine the resolver's lock writes",
    ))
}

fn environment(root: &Utf8Path, hooks: bool) -> Vec<EnvOverride> {
    let mut overrides = ["NPM_CONFIG_LOCKFILE_DIR", "PNPM_CONFIG_LOCKFILE_DIR"]
        .map(|name| EnvOverride {
            name,
            value: root.as_str().into(),
        })
        .to_vec();
    if !hooks {
        overrides.extend(
            ["NPM_CONFIG_IGNORE_PNPMFILE", "PNPM_CONFIG_IGNORE_PNPMFILE"].map(|name| EnvOverride {
                name,
                value: "true".into(),
            }),
        );
    }
    overrides
}

fn probe_environment(root: &Utf8Path) -> Vec<EnvOverride> {
    let mut overrides = environment(root, false);
    overrides.extend(
        ["NPM_CONFIG_WORKSPACE_DIR", "PNPM_CONFIG_WORKSPACE_DIR"].map(|name| EnvOverride {
            name,
            value: root.as_str().into(),
        }),
    );
    overrides
}

fn setup(reason: impl std::fmt::Display) -> CoreError {
    CoreError::System(format!("cannot prepare pnpm's resolver copy: {reason}"))
}

std::cfg_select! {
    unix => {
        fn create_directory_link(target: &Utf8Path, path: &Utf8Path) -> std::io::Result<()> {
            create_link(target, path)
        }

        fn create_link(target: &Utf8Path, path: &Utf8Path) -> std::io::Result<()> {
            std::os::unix::fs::symlink(target, path)
        }
    }
    windows => {
        fn create_directory_link(target: &Utf8Path, path: &Utf8Path) -> std::io::Result<()> {
            junction::create(target, path)
        }

        fn create_link(target: &Utf8Path, path: &Utf8Path) -> std::io::Result<()> {
            std::os::windows::fs::symlink_file(target, path)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Copy, Reach, check_pnpm_copy_paths, create_directory_link, default_member_patterns,
        require_safe_hook_version,
    };
    use camino::{Utf8Path, Utf8PathBuf};
    use cooldown_adapter_util::canonical_path;
    use cooldown_core::CoreError;
    use indoc::{formatdoc, indoc};
    use std::collections::HashSet;

    #[test]
    fn older_release_lines_cannot_override_the_copy_boundary() {
        for release in ["11.8.0", "11.28.0", "12.0.0", "12.7.9"] {
            assert!(require_safe_hook_version(release).is_err(), "{release}");
        }
        for release in ["11.28.1", "11.30.0", "12.8.0"] {
            assert!(require_safe_hook_version(release).is_ok(), "{release}");
        }
    }

    #[test]
    fn a_local_lock_uses_resolved_paths_from_their_native_base() -> cooldown_core::Result<()> {
        let lock = indoc! {"
            lockfileVersion: '9.0'
            importers:
              apps/a:
                dependencies:
                  pkg:
                    specifier: workspace:*
                    version: link:../../packages/pkg
                  archive:
                    specifier: '../../archives/pkg.tgz'
                    version: pkg@file:archives/pkg.tgz
            packages:
              pkg@file:archives/pkg.tgz:
                resolution: {tarball: 'file:archives/pkg.tgz', integrity: sha512-test}
            snapshots:
              pkg@file:archives/pkg.tgz:
                dependencies:
                  helper: link:packages/helper
        "};
        check_pnpm_copy_paths(lock.as_bytes())?;
        for (within, outside) in [
            (
                "version: link:../../packages/pkg",
                "version: link:../../../packages/pkg",
            ),
            (
                "version: pkg@file:archives/pkg.tgz",
                "version: file:~/pkg.tgz",
            ),
            (
                "pkg@file:archives/pkg.tgz:",
                "pkg@file:../archives/pkg.tgz:",
            ),
            (
                "tarball: 'file:archives/pkg.tgz'",
                "tarball: 'file:../archives/pkg.tgz'",
            ),
            (
                "helper: link:packages/helper",
                "helper: link:../packages/helper",
            ),
        ] {
            assert!(
                check_pnpm_copy_paths(lock.replace(within, outside).as_bytes()).is_err(),
                "{outside}"
            );
        }
        for path in ["C:/other", "/other", "../other"] {
            let lock = formatdoc! {"
                lockfileVersion: '9.0'
                packages:
                  pkg@file:packages/pkg:
                    resolution: {{type: directory, directory: '{path}'}}
            "};
            assert!(check_pnpm_copy_paths(lock.as_bytes()).is_err(), "{path}");
        }
        let newer = lock.replace("'9.0'", "'13.0'");
        assert!(check_pnpm_copy_paths(newer.as_bytes()).is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn a_pnpm_directory_junction_keeps_its_target_when_the_pristine_copy_takes_over()
    -> std::io::Result<()> {
        let project = tempfile::tempdir()?;
        let root = Utf8Path::from_path(project.path())
            .ok_or_else(|| std::io::Error::other("temporary project path is not UTF-8"))?;
        let dependency = "node_modules/.pnpm/installed";
        let linked = "node_modules/installed/package.json";
        std::fs::create_dir_all(root.join(dependency))?;
        std::fs::write(root.join(dependency).join("package.json"), "{}")?;
        junction::create(root.join(dependency), root.join("node_modules/installed"))?;

        let mut copy =
            Copy::new(root, &[], true, None, Reach::members(&[])).map_err(std::io::Error::other)?;
        assert_eq!(std::fs::read_to_string(copy.root.join(linked))?, "{}");
        std::fs::write(copy.root.join(linked), "probe write")?;
        copy.restore_pristine().map_err(std::io::Error::other)?;
        assert_eq!(std::fs::read_to_string(copy.root.join(linked))?, "{}");
        std::fs::write(copy.root.join(linked), "copy write")?;
        assert_eq!(std::fs::read_to_string(root.join(linked))?, "{}");
        assert_eq!(
            std::fs::read_to_string(copy.root.join(dependency).join("package.json"))?,
            "copy write"
        );
        Ok(())
    }

    #[test]
    fn the_manifest_copy_ignores_installed_packages_and_tracks_membership() -> std::io::Result<()> {
        let project = tempfile::tempdir()?;
        let root = Utf8Path::from_path(project.path())
            .ok_or_else(|| std::io::Error::other("temporary project path is not UTF-8"))?;
        std::fs::write(root.join("package.json"), "{}")?;
        std::fs::create_dir_all(root.join("node_modules/installed"))?;
        std::fs::write(root.join("node_modules/installed/package.json"), "{}")?;
        std::fs::create_dir_all(root.join("packages/member"))?;
        let member = root.join("packages/member/package.json");
        std::fs::write(&member, "{}")?;

        let copy = Copy::new(
            root,
            &[],
            false,
            None,
            Reach::members(&["packages/*".to_owned()]),
        )
        .map_err(std::io::Error::other)?;
        assert!(copy.root.join("packages/member/package.json").is_file());
        assert!(!copy.root.join("node_modules").exists());
        std::fs::write(&member, r#"{"name":"edited"}"#)?;
        assert!(matches!(
            copy.validate(false),
            Err(CoreError::LockConflict(_))
        ));

        std::fs::write(&member, "{}")?;
        std::fs::create_dir_all(root.join("packages/new"))?;
        std::fs::write(root.join("packages/new/package.json"), "{}")?;
        assert!(matches!(
            copy.validate(false),
            Err(CoreError::LockConflict(_))
        ));
        Ok(())
    }

    fn project() -> std::io::Result<(tempfile::TempDir, Utf8PathBuf)> {
        let project = tempfile::tempdir()?;
        let root = Utf8Path::from_path(project.path())
            .ok_or_else(|| std::io::Error::other("temporary project path is not UTF-8"))?;
        let root = canonical_path(root).map_err(std::io::Error::other)?;
        std::fs::write(root.join("package.json"), "{}")?;
        // A real lock's settings and workspace links must not widen the copy to the whole tree.
        let lock = indoc! {"
            lockfileVersion: '9.0'
            settings:
              excludeLinksFromLockfile: false
            importers:
              .:
                dependencies:
                  member:
                    specifier: workspace:*
                    version: link:packages/member
        "};
        std::fs::write(root.join("pnpm-lock.yaml"), lock)?;
        Ok((project, root))
    }

    fn manifest(root: &Utf8Path, directory: &str, content: &str) -> std::io::Result<()> {
        std::fs::create_dir_all(root.join(directory))?;
        std::fs::write(root.join(directory).join("package.json"), content)
    }

    fn copy_with(root: &Utf8Path, patterns: &[&str]) -> cooldown_core::Result<Copy> {
        let patterns: Vec<_> = patterns
            .iter()
            .map(|pattern| (*pattern).to_owned())
            .collect();
        Copy::new(root, &[], false, None, Reach::members(&patterns))
    }

    #[test]
    fn a_link_out_of_the_workspace_fails_the_copy_only_where_pnpm_reads() -> std::io::Result<()> {
        let (_project, root) = project()?;
        let outside = tempfile::tempdir()?;
        let outside = Utf8Path::from_path(outside.path())
            .ok_or_else(|| std::io::Error::other("temporary path is not UTF-8"))?;
        std::fs::create_dir_all(root.join("build/out"))?;
        create_directory_link(outside, &root.join("build/out/outside"))?;
        manifest(&root, "packages/member", "{}")?;
        std::fs::create_dir_all(root.join("packages/member/target"))?;
        create_directory_link(outside, &root.join("packages/member/target/outside"))?;

        for patterns in [&[][..], &["packages/*"], &["./packages/member/"]] {
            let copy = copy_with(&root, patterns).map_err(std::io::Error::other)?;
            assert!(!copy.root.join("build").exists(), "{patterns:?}");
        }
        for patterns in [&["**"][..], &["build/*/*"]] {
            let error = copy_with(&root, patterns)
                .err()
                .map(|error| error.to_string());
            assert!(
                error.is_some_and(|error| error.contains("links outside the pnpm workspace")),
                "{patterns:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_linked_member_brings_its_real_directory() -> std::io::Result<()> {
        let (_project, root) = project()?;
        manifest(&root, "vendor/linked", r#"{"name":"linked"}"#)?;
        manifest(&root, "vendor/linked/nested", "{}")?;
        std::fs::create_dir_all(root.join("packages"))?;
        create_directory_link(&root.join("vendor/linked"), &root.join("packages/linked"))?;
        create_directory_link(&root.join("packages"), &root.join("vendor/linked/loop"))?;

        let copy = copy_with(&root, &["packages/**"]).map_err(std::io::Error::other)?;
        for path in [
            "packages/linked/package.json",
            "packages/linked/nested/package.json",
        ] {
            assert!(copy.root.join(path).is_file(), "{path}");
        }
        let copy = copy_with(&root, &["packages/*"]).map_err(std::io::Error::other)?;
        assert!(copy.root.join("packages/linked/package.json").is_file());
        assert!(!copy.root.join("vendor/linked/nested").exists());
        Ok(())
    }

    #[test]
    fn a_member_through_a_link_to_its_ancestor_is_copied() -> std::io::Result<()> {
        let (_project, root) = project()?;
        manifest(&root, "packages/app", "{}")?;
        create_directory_link(&root.join("packages"), &root.join("packages/alias"))?;
        for patterns in [&["packages/alias/app"][..], &["packages/**"]] {
            let copy = copy_with(&root, patterns).map_err(std::io::Error::other)?;
            assert!(
                copy.root.join("packages/alias/app/package.json").is_file(),
                "{patterns:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_lock_importer_is_copied_by_its_literal_path() -> std::io::Result<()> {
        let (_project, root) = project()?;
        manifest(&root, "packages/sdk(v2)", "{}")?;
        let outside = tempfile::tempdir()?;
        let outside = Utf8Path::from_path(outside.path())
            .ok_or_else(|| std::io::Error::other("temporary path is not UTF-8"))?;
        std::fs::create_dir_all(root.join("packages/other"))?;
        create_directory_link(outside, &root.join("packages/other/outside"))?;

        let importers = HashSet::from(["packages/sdk(v2)".to_owned()]);
        let members = Reach::members(&[]).with_importers(&importers);
        let copy = Copy::new(&root, &[], false, None, members).map_err(std::io::Error::other)?;
        assert!(copy.root.join("packages/sdk(v2)/package.json").is_file());
        Ok(())
    }

    #[test]
    fn a_pattern_leaving_its_prefix_bounds_nothing() -> std::io::Result<()> {
        let (_project, root) = project()?;
        manifest(&root, "shared/extra", "{}")?;
        std::fs::create_dir_all(root.join("staging/a/b"))?;
        let copy =
            copy_with(&root, &["staging/**/../../shared/extra"]).map_err(std::io::Error::other)?;
        assert!(copy.root.join("shared/extra/package.json").is_file());
        Ok(())
    }

    /// A directory pnpm reads a local package from is copied whole, wherever a dependency
    /// declares it, and other fields that merely name a path keep the copy to the members.
    #[test]
    fn a_declared_local_package_widens_the_copy() -> std::io::Result<()> {
        let (_project, root) = project()?;
        manifest(&root, "vendor/x", "{}")?;
        for (declares, manifest) in [
            (
                false,
                r#"{"main": "./index.js", "scripts": {"inject-env": "node ./env.js"}}"#,
            ),
            (true, r#"{"dependencies": {"x": "./vendor/x"}}"#),
            (true, r#"{"devDependencies": {"x": "file\u003avendor/x"}}"#),
            (true, r#"{"pnpm": {"overrides": {"x": "link:vendor/x"}}}"#),
            (true, r#"{"dependenciesMeta": {"x": {"injected": true}}}"#),
            (true, r#"{"dependencies": {"x": "assets/vendor/x"}}"#),
            (false, r#"{"scripts": {"dependencies": "./refresh.sh"}}"#),
            (
                false,
                "\u{feff}{\"dependencies\": {\"is-number\": \"^7.0.0\"}}",
            ),
            (true, "{ not json"),
        ] {
            std::fs::write(root.join("package.json"), manifest)?;
            let copy = copy_with(&root, &[]).map_err(std::io::Error::other)?;
            assert_eq!(
                copy.root.join("vendor/x/package.json").is_file(),
                declares,
                "{manifest}"
            );
        }
        Ok(())
    }

    #[test]
    fn pnpm_finds_every_member_by_default_until_10_5() {
        for (version, patterns) in [
            ("9.15.9", vec!["**"]),
            ("10.4.1\n", vec!["**"]),
            ("unknown", vec!["**"]),
            ("10.5.0", vec![]),
            ("11.8.0", vec![]),
        ] {
            assert_eq!(default_member_patterns(version), patterns, "{version}");
        }
    }
}
