use parking_lot::Mutex;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use cooldown_core::{Change, CoreError, MemberRef, Project};
use sha2::{Digest as _, Sha256};

use crate::cargocmd::ConflictParty;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum MemoOperation {
    Widen,
    Precise,
    Seed,
    /// A seed that retries a refusal with the lockstep family it names released, which may land
    /// where a plain [`Seed`](Self::Seed) of the same group is refused.
    FamilySeed,
    /// The start of a whole-graph resolve, which keys the landing it reaches.
    Landing,
    /// A `cargo metadata --locked` read, which keys the graph it returned.
    LockedRead,
    /// A lock-resolving command, which keys its native outcome.
    Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum MemoMetadataMode {
    Skip,
    Resolve,
}

struct CaptureContext {
    original_root: Utf8PathBuf,
    metadata_mode: MemoMetadataMode,
    environment: [u8; 32],
    lock: LockSource,
}

/// Where a capture takes the project's `Cargo.lock` from.
#[derive(Debug, Clone)]
pub(crate) enum LockSource {
    /// The file on disk.
    Disk,
    /// The given contents, `None` for an absent lock, in place of the file on disk.
    Contents(Option<Vec<u8>>),
}

/// The native inputs of a command: their key, and the manifests among them.
#[derive(Debug)]
pub(crate) struct CommandInputs {
    pub(crate) key: MemoKey,
    pub(crate) manifests: Vec<CapturedManifest>,
}

/// A manifest the key captured, which Cargo may discover targets beside.
#[derive(Debug)]
pub(crate) struct CapturedManifest {
    /// The directory holding the manifest.
    pub(crate) directory: Utf8PathBuf,
    pub(crate) document: Arc<toml::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct ChangeIdentity {
    name: String,
    registry: Option<String>,
    from: String,
    to: String,
    direct: bool,
    members: Vec<MemberIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct MemberIdentity {
    name: String,
    path: String,
}

impl From<&MemberRef> for MemberIdentity {
    fn from(member: &MemberRef) -> Self {
        Self {
            name: member.name.clone(),
            path: member.path.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct MemoKey {
    operation: MemoOperation,
    metadata_mode: MemoMetadataMode,
    original_root: Utf8PathBuf,
    environment: [u8; 32],
    cacheable: bool,
    changes: Vec<ChangeIdentity>,
    followers: Vec<MemberIdentity>,
    pub(crate) inputs: [u8; 32],
}

impl MemoKey {
    pub(crate) const fn is_cacheable(&self) -> bool {
        self.cacheable
    }

    /// The key of the same inputs for `operation`.
    pub(crate) fn with_operation(self, operation: MemoOperation) -> Self {
        Self { operation, ..self }
    }

    #[cfg(test)]
    pub(crate) fn capture(
        project: &Project,
        operation: MemoOperation,
        changes: &[&Change],
        followers: &[MemberRef],
    ) -> Result<Self, CoreError> {
        RejectionMemo::default().key(
            project,
            operation,
            changes,
            followers,
            MemoMetadataMode::Resolve,
        )
    }

    fn capture_cached(
        project: &Project,
        operation: MemoOperation,
        changes: &[&Change],
        followers: &[MemberRef],
        cache: &InputCache,
        context: CaptureContext,
    ) -> Result<Self, CoreError> {
        Self::capture_with_manifests(project, operation, changes, followers, cache, context)
            .map(|captured| captured.key)
    }

    fn capture_with_manifests(
        project: &Project,
        operation: MemoOperation,
        changes: &[&Change],
        followers: &[MemberRef],
        cache: &InputCache,
        context: CaptureContext,
    ) -> Result<CommandInputs, CoreError> {
        let captured = capture_inputs(
            project,
            followers,
            cache,
            &context.original_root,
            &context.lock,
        )?;
        let mut identities = changes
            .iter()
            .map(|change| {
                let mut members: Vec<_> = change.members.iter().map(MemberIdentity::from).collect();
                members.sort();
                ChangeIdentity {
                    name: change.package.name.clone(),
                    registry: change.package.registry.clone(),
                    from: change.from.to_string(),
                    to: change.to.to_string(),
                    direct: change.direct,
                    members,
                }
            })
            .collect::<Vec<_>>();
        identities.sort();
        let mut followers: Vec<_> = followers.iter().map(MemberIdentity::from).collect();
        followers.sort();
        followers.dedup();
        Ok(CommandInputs {
            key: Self {
                operation,
                metadata_mode: context.metadata_mode,
                original_root: context.original_root,
                environment: context.environment,
                cacheable: captured.cacheable,
                changes: identities,
                followers,
                inputs: captured.digest,
            },
            manifests: captured.manifests,
        })
    }
}

/// Where a planned change's recorded rejection comes from.
///
/// A resolve that landed but broke the [acceptance rule](crate::tool::acceptance) names the hold
/// that decided the step.
/// It outranks Cargo's refusal of another attempt at the same change, such as a precise pin
/// across lines, which Cargo refuses whatever holds the change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DiagnosticOrigin {
    /// Cargo refused the resolve.
    Resolver,
    /// The resolve landed but broke the acceptance rule and was restored.
    Acceptance,
}

/// The rank [`MemoRejection::apply`] keeps a change's detail by, the weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Precedence {
    /// A joint attribution that missed the change's target.
    MissedAttribution,
    /// A violation of a step that overshot the change's target.
    Overshoot,
    /// Cargo's refusal.
    Refusal,
    /// Any other acceptance-rule violation.
    Violation,
}

/// What the step behind an acceptance-rule rejection showed of the change's own target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetReach {
    /// Nothing either way.
    Unknown,
    /// The change's members bound its exact target, so the violation is one of the planned move.
    Reached,
    /// A joint step blamed the change by its crate's name although the change did not reach its
    /// target there, so the violation may be a sibling move's.
    Missed,
    /// The change's own declaration moved past its target, so the step judged a move the plan
    /// never asked for and says nothing of the target.
    Overshot,
}

/// The rejection recorded for one planned change, which its held row reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RejectionDetail {
    /// The report text.
    pub(crate) text: String,
    pub(crate) origin: DiagnosticOrigin,
    /// The packages Cargo's refusal set against each other, read from its raw stderr; empty for
    /// an acceptance-rule violation.
    pub(crate) parties: Vec<ConflictParty>,
    /// What the rejected step showed of the change's target; [`TargetReach::Unknown`] for a
    /// Cargo refusal.
    pub(crate) reach: TargetReach,
    /// The package whose requirement admits the change's current version but not its target, when
    /// Cargo's refusal names one: the dependency that holds the change back, which its held row
    /// reports. Unlike [`parties`](Self::parties), it is never a node the resolver may release.
    pub(crate) holder: Option<String>,
}

impl RejectionDetail {
    /// Cargo's refusal, summarized as `text`, with the `parties` its stderr names.
    pub(crate) fn resolver(text: String, parties: Vec<ConflictParty>) -> Self {
        Self {
            text,
            origin: DiagnosticOrigin::Resolver,
            parties,
            reach: TargetReach::Unknown,
            holder: None,
        }
    }

    /// How much this detail says about why the change missed its target, the weakest first.
    ///
    /// An acceptance-rule violation names the hold that decided the step, which outranks Cargo's
    /// refusal of another attempt at the same change, such as a precise pin across lines that
    /// Cargo refuses whatever holds the change.
    /// A violation of a step that overshot the target says nothing of the target, so even that
    /// refusal, which names the requirement blocking the target, outranks it.
    /// A joint attribution that missed the target may be a sibling move's, so it ranks lowest.
    pub(crate) fn precedence(&self) -> Precedence {
        match (self.reach, self.origin) {
            (TargetReach::Missed, _) => Precedence::MissedAttribution,
            (TargetReach::Overshot, _) => Precedence::Overshoot,
            (_, DiagnosticOrigin::Resolver) => Precedence::Refusal,
            (_, DiagnosticOrigin::Acceptance) => Precedence::Violation,
        }
    }

    /// An acceptance-rule violation, described by `text`, of a step that showed `reach` of the
    /// change's target.
    pub(crate) fn violation(text: String, reach: TargetReach) -> Self {
        Self {
            text,
            origin: DiagnosticOrigin::Acceptance,
            parties: Vec::new(),
            reach,
            holder: None,
        }
    }
}

/// Recorded rejections keyed by planned-change identity.
///
/// Keying by name alone would let coexisting-major plans for one crate (cargo forks distinct
/// majors side by side) overwrite each other's diagnostics and attach one target's rejection to
/// the other's held row.
pub(crate) type PinRejections = BTreeMap<(String, String, String), RejectionDetail>;

#[derive(Debug, Clone)]
pub(crate) struct RejectionEffect {
    pub(crate) key: (String, String, String),
    pub(crate) detail: RejectionDetail,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct MemoRejection {
    pub(crate) effects: Vec<RejectionEffect>,
    /// Splits of a declared crate the refusal stands on.
    ///
    /// Such a refusal depends on the plan, which the key omits: it holds only while the plan
    /// carries no planned move that heals one of them.
    pub(crate) heals: Vec<SplitHeal>,
    /// How many lockstep edges the run knew when the refusal was remembered.
    ///
    /// A family release decides whether the same attempt lands, and the edge log only grows, so
    /// the refusal holds only while the log is unchanged: a new edge may name a family a release
    /// would free.
    pub(crate) lockstep_edges: usize,
}

/// The planned moves that would heal a split of a declared crate: the move of the split crate
/// itself, or of a requirer still binding its old line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SplitHeal {
    /// The split crate.
    pub(crate) name: String,
    /// The requirers still binding the crate's old line.
    pub(crate) retainers: Vec<crate::lockfile::PackageKey>,
}

impl MemoRejection {
    /// Records each effect in order, keeping per change the detail of the highest
    /// [`RejectionDetail::precedence`] and the latest of that precedence.
    ///
    /// A cold attempt records through this too, so a replayed refusal reports what the attempt
    /// it replays reported.
    pub(crate) fn apply(&self, rejections: &mut PinRejections) {
        for effect in &self.effects {
            match rejections.entry(effect.key.clone()) {
                Entry::Occupied(mut recorded) => {
                    if effect.detail.precedence() >= recorded.get().precedence() {
                        recorded.insert(effect.detail.clone());
                    }
                }
                Entry::Vacant(slot) => {
                    slot.insert(effect.detail.clone());
                }
            }
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct RejectionMemo {
    entries: Mutex<HashMap<MemoKey, MemoRejection>>,
    inputs: InputCache,
    origins: Mutex<HashMap<Utf8PathBuf, Option<Utf8PathBuf>>>,
}

#[derive(Debug, Default)]
struct InputCache {
    documents: Mutex<HashMap<[u8; 32], Option<Arc<toml::Value>>>>,
}

impl InputCache {
    fn document(&self, bytes: &[u8]) -> Option<Arc<toml::Value>> {
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        if let Some(document) = self.documents.lock().get(&digest) {
            return document.clone();
        }
        let document = std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| toml::from_str(text).ok())
            .map(Arc::new);
        self.documents.lock().insert(digest, document.clone());
        document
    }
}

impl RejectionMemo {
    // A stable index is assumed within one run.
    // A release published midrun can hold a rejected candidate until the next run.
    // It cannot make an unsafe candidate land.
    pub(crate) fn key(
        &self,
        project: &Project,
        operation: MemoOperation,
        changes: &[&Change],
        followers: &[MemberRef],
        metadata_mode: MemoMetadataMode,
    ) -> Result<MemoKey, CoreError> {
        let original_root = self.original_root(project)?;
        MemoKey::capture_cached(
            project,
            operation,
            changes,
            followers,
            &self.inputs,
            CaptureContext {
                original_root,
                metadata_mode,
                environment: environment_digest(std::env::vars_os()),
                lock: LockSource::Disk,
            },
        )
    }

    /// The native inputs of a lock-resolving command run in `project`, reading the lock from
    /// `lock`.
    pub(crate) fn command_inputs(
        &self,
        project: &Project,
        lock: LockSource,
    ) -> Result<CommandInputs, CoreError> {
        let original_root = self.original_root(project)?;
        MemoKey::capture_with_manifests(
            project,
            MemoOperation::Command,
            &[],
            &[],
            &self.inputs,
            CaptureContext {
                original_root,
                metadata_mode: MemoMetadataMode::Resolve,
                environment: environment_digest(std::env::vars_os()),
                lock,
            },
        )
    }

    /// The root keys name `project` by: the original of a staged copy, else its own.
    fn original_root(&self, project: &Project) -> Result<Utf8PathBuf, CoreError> {
        let original_root = match self.origins.lock().get(&project.root) {
            Some(Some(original)) => original.clone(),
            Some(None) => {
                return Err(CoreError::Filesystem(
                    "cargo rejection memo origin could not be established".into(),
                ));
            }
            None => resolve_reference(&project.root)?,
        };
        Ok(original_root)
    }

    pub(crate) fn register_origin(
        &self,
        staged: &Utf8Path,
        original: &Utf8Path,
    ) -> Result<(), CoreError> {
        self.origins.lock().insert(staged.to_path_buf(), None);
        let canonical_staged = canonical_directory(staged)?;
        let canonical_original = canonical_directory(original)?;
        let mut origins = self.origins.lock();
        origins.insert(staged.to_path_buf(), Some(canonical_original.clone()));
        origins.insert(canonical_staged, Some(canonical_original));
        Ok(())
    }

    pub(crate) fn followers(&self, project: &Project) -> Result<Vec<MemberRef>, CoreError> {
        if project.generated_members.names().is_empty() {
            return Ok(Vec::new());
        }
        let files = capture_files(project, &[], &self.inputs)?;
        let candidates = files
            .iter()
            .filter_map(|(path, bytes)| {
                (path.file_name() == Some(crate::CARGO_MANIFEST) && bytes.is_some())
                    .then(|| path.parent().map(Utf8Path::to_path_buf))
                    .flatten()
            })
            .collect::<Vec<_>>();
        let mut named = BTreeMap::<String, Vec<MemberRef>>::new();
        for member in crate::ownership::workspace_member_directories(&project.root, &candidates) {
            let manifest = member.join(crate::CARGO_MANIFEST);
            let bytes = files
                .get(&manifest)
                .and_then(Option::as_deref)
                .ok_or_else(|| {
                    CoreError::Config(format!("workspace member manifest is missing: {manifest}"))
                })?;
            let document = self.inputs.document(bytes).ok_or_else(|| {
                CoreError::Config(format!("cannot parse workspace member manifest {manifest}"))
            })?;
            let name = document
                .get("package")
                .and_then(|package| package.get("name"))
                .and_then(toml::Value::as_str)
                .ok_or_else(|| {
                    CoreError::Config(format!(
                        "workspace member manifest {manifest} has no package name"
                    ))
                })?;
            let relative = crate::ownership::relativize(&project.root, &member);
            named.entry(name.to_string()).or_default().push(MemberRef {
                name: name.to_string(),
                path: if relative.is_empty() {
                    ".".into()
                } else {
                    relative
                },
            });
        }
        let mut followers = Vec::new();
        for name in project.generated_members.names() {
            let Some(members) = named.get(name) else {
                return Err(CoreError::Config(format!(
                    "[tool.cargo] generated-members names `{name}`, but no workspace member in {} has that package name (members: {}); fix or remove the entry",
                    project.root,
                    named.keys().cloned().collect::<Vec<_>>().join(", ")
                )));
            };
            let [member] = members.as_slice() else {
                return Err(CoreError::Config(format!(
                    "[tool.cargo] generated-members name `{name}` is ambiguous in {}",
                    project.root
                )));
            };
            followers.push(member.clone());
        }
        followers.sort_by(|left, right| (&left.name, &left.path).cmp(&(&right.name, &right.path)));
        followers.dedup();
        Ok(followers)
    }

    pub(crate) fn get(&self, key: &MemoKey) -> Option<MemoRejection> {
        if !key.cacheable {
            return None;
        }
        let result = self.entries.lock().get(key).cloned();
        tracing::trace!(project = %key.original_root, changes = ?key.changes, inputs = ?key.inputs, cache_hit = result.is_some(), "cargo rejection memo lookup");
        result
    }

    pub(crate) fn insert(&self, key: MemoKey, rejection: MemoRejection) {
        if !key.cacheable {
            return;
        }
        self.entries.lock().insert(key, rejection);
    }
}

fn filesystem_error(path: &Utf8Path, err: &std::io::Error) -> CoreError {
    CoreError::Filesystem(format!("{path}: {err}"))
}

fn capture_files(
    project: &Project,
    followers: &[MemberRef],
    cache: &InputCache,
) -> Result<BTreeMap<Utf8PathBuf, Option<Vec<u8>>>, CoreError> {
    let root = &project.root;
    let mut paths = BTreeSet::from([
        root.join(crate::CARGO_MANIFEST),
        root.join("Cargo.lock"),
        root.join(".cargo/config"),
        root.join(".cargo/config.toml"),
    ]);
    for follower in followers {
        paths.insert(root.join(&follower.path).join(crate::CARGO_MANIFEST));
    }
    let mut visited_directories = BTreeSet::new();
    collect_tree(root, &mut paths, &mut visited_directories)?;
    let mut manifests = paths
        .iter()
        .filter(|path| path.file_name() == Some(crate::CARGO_MANIFEST))
        .cloned()
        .collect::<Vec<_>>();
    let mut inspected = BTreeSet::new();
    let mut resolved = HashSet::new();
    let mut contents = BTreeMap::new();
    while let Some(manifest) = manifests.pop() {
        // Manifest aliases can resolve relative dependencies against different parent directories.
        if !inspected.insert(manifest.clone()) {
            continue;
        }
        let Some(bytes) = read_input(&manifest)? else {
            contents.insert(manifest, None);
            continue;
        };
        let references = manifest_references(&manifest, &bytes, cache)?;
        contents.insert(manifest, Some(bytes));
        for reference in references {
            let reference = resolve_reference(&reference)?;
            // After resolution, only this path determines the tree, manifest and ancestors.
            if !resolved.insert(reference.clone()) {
                continue;
            }
            if reference.is_dir() {
                let mut discovered = BTreeSet::new();
                collect_tree(&reference, &mut discovered, &mut visited_directories)?;
                for input in discovered {
                    if paths.insert(input.clone())
                        && input.file_name() == Some(crate::CARGO_MANIFEST)
                    {
                        manifests.push(input);
                    }
                }
            }
            let dependency = reference.join(crate::CARGO_MANIFEST);
            if paths.insert(dependency.clone()) {
                manifests.push(dependency);
            }
            // External path packages can inherit workspace manifests and Cargo configuration.
            if !reference.starts_with(root) {
                for ancestor in reference.ancestors() {
                    for basename in ["Cargo.toml", ".cargo/config", ".cargo/config.toml"] {
                        let input = ancestor.join(basename);
                        if input.exists() && paths.insert(input.clone()) && basename == "Cargo.toml"
                        {
                            manifests.push(input);
                        }
                    }
                }
            }
        }
    }
    for path in paths {
        if let std::collections::btree_map::Entry::Vacant(entry) = contents.entry(path) {
            let bytes = read_input(entry.key())?;
            entry.insert(bytes);
        }
    }
    Ok(contents)
}

struct CapturedDigest {
    digest: [u8; 32],
    cacheable: bool,
    manifests: Vec<CapturedManifest>,
}

struct ConfigurationInputs {
    files: BTreeMap<Utf8PathBuf, Option<Vec<u8>>>,
    originals: BTreeSet<Utf8PathBuf>,
    markers: BTreeSet<Utf8PathBuf>,
    cacheable: bool,
}

fn is_cargo_config(path: &Utf8Path) -> bool {
    path.parent().and_then(Utf8Path::file_name) == Some(".cargo")
        && matches!(path.file_name(), Some("config" | "config.toml"))
}

fn capture_configuration_inputs(
    project: &Project,
    followers: &[MemberRef],
    cache: &InputCache,
    original_root: &Utf8Path,
) -> Result<ConfigurationInputs, CoreError> {
    let mut inputs = ConfigurationInputs {
        files: capture_files(project, followers, cache)?,
        originals: BTreeSet::new(),
        markers: environment_local_sources(original_root)?,
        cacheable: true,
    };
    inputs.cacheable = inputs.markers.is_empty();
    let mut configs = inputs
        .files
        .keys()
        .filter(|path| is_cargo_config(path))
        .cloned()
        .collect::<BTreeSet<_>>();
    let (mut config_dirs, ambient_dirs) = crate::staging::cargo_config_dirs(original_root)?;
    config_dirs.extend(ambient_dirs);
    inputs.originals = crate::staging::cargo_config_paths(&config_dirs)?;
    for config in &inputs.originals {
        configs.insert(config.clone());
        if let std::collections::btree_map::Entry::Vacant(entry) =
            inputs.files.entry(config.clone())
        {
            entry.insert(read_input(config)?);
        }
    }
    let mut visited = BTreeSet::new();
    while let Some(config) = configs.pop_first() {
        if !visited.insert(config.clone()) {
            continue;
        }
        let Some(bytes) = inputs.files.get(&config).and_then(Option::as_deref) else {
            continue;
        };
        let document = cache.document(bytes).ok_or_else(|| {
            CoreError::Config(format!("cannot parse Cargo configuration {config}"))
        })?;
        let references = crate::staging::cargo_config_references(&config, &document)?;
        for directory in references.directories.iter().chain(&references.includes) {
            inputs.markers.insert(resolve_reference(directory)?);
            inputs.cacheable = false;
        }
        let from_original = inputs.originals.contains(&config);
        for package in references.packages {
            let package = resolve_reference(&package)?;
            let dependency = Project {
                manifest: package.join(crate::CARGO_MANIFEST),
                root: package,
                kind: crate::CARGO_ID,
                exclude_newer: None,
                exclude_newer_package: std::collections::BTreeMap::new(),
                generated_members: cooldown_core::GeneratedMembers::default(),
            };
            for (path, bytes) in capture_files(&dependency, &[], cache)? {
                if is_cargo_config(&path) {
                    configs.insert(path.clone());
                }
                if from_original {
                    inputs.originals.insert(path.clone());
                }
                inputs.files.insert(path, bytes);
            }
        }
    }
    Ok(inputs)
}

fn environment_local_sources(original_root: &Utf8Path) -> Result<BTreeSet<Utf8PathBuf>, CoreError> {
    let mut markers = BTreeSet::new();
    for (name, value) in std::env::vars_os() {
        let name = name.to_string_lossy();
        if let Some(value) = value.to_str() {
            if let Some(path) = crate::staging::file_registry_path(value) {
                markers.insert(resolve_reference(&original_root.join(path))?);
            } else if is_local_source_environment(&name) {
                markers.insert(resolve_reference(&original_root.join(value))?);
            }
        }
    }
    Ok(markers)
}

fn is_local_source_environment(name: &str) -> bool {
    #[cfg(windows)]
    let name = name.to_ascii_uppercase();
    name == "CARGO_PATHS"
        || (name.starts_with("CARGO_PATCH_") && name.len() > "CARGO_PATCH_".len())
        || (name.starts_with("CARGO_SOURCE_")
            && ["_DIRECTORY", "_LOCAL_REGISTRY"].iter().any(|suffix| {
                name.ends_with(suffix) && name.len() > "CARGO_SOURCE_".len() + suffix.len()
            }))
}

fn has_complex_member_globs(
    files: &BTreeMap<Utf8PathBuf, Option<Vec<u8>>>,
    cache: &InputCache,
) -> bool {
    files.iter().any(|(path, bytes)| {
        path.file_name() == Some(crate::CARGO_MANIFEST)
            && bytes
                .as_deref()
                .and_then(|bytes| cache.document(bytes))
                .and_then(|document| {
                    document
                        .get("workspace")
                        .and_then(|workspace| workspace.get("members"))
                        .and_then(toml::Value::as_array)
                        .cloned()
                })
                .is_some_and(|members| {
                    members
                        .iter()
                        .filter_map(toml::Value::as_str)
                        .any(|member| {
                            let components = Utf8Path::new(member).components().collect::<Vec<_>>();
                            components.iter().enumerate().any(|(index, component)| {
                                is_recursive_glob_component(component)
                                    || (index + 1 < components.len()
                                        && is_glob_component(component))
                            })
                        })
                })
    })
}

fn capture_inputs(
    project: &Project,
    followers: &[MemberRef],
    cache: &InputCache,
    original_root: &Utf8Path,
    lock: &LockSource,
) -> Result<CapturedDigest, CoreError> {
    let mut inputs = capture_configuration_inputs(project, followers, cache, original_root)?;
    if let LockSource::Contents(contents) = lock {
        inputs
            .files
            .insert(project.root.join("Cargo.lock"), contents.clone());
    }
    inputs.cacheable &= !has_complex_member_globs(&inputs.files, cache);
    let mut manifests = Vec::new();
    for (path, bytes) in &inputs.files {
        if path.file_name() != Some(crate::CARGO_MANIFEST) {
            continue;
        }
        let Some(document) = bytes.as_deref().and_then(|bytes| cache.document(bytes)) else {
            continue;
        };
        let Some(directory) = path.parent() else {
            continue;
        };
        manifests.push(CapturedManifest {
            directory: directory.to_owned(),
            document: Arc::clone(&document),
        });
        let mut tables = vec![document.as_ref()];
        while let Some(table) = tables.pop() {
            if let Some(table) = table.as_table() {
                for (name, value) in table {
                    if name == "git"
                        && let Some(source) =
                            value.as_str().and_then(crate::staging::file_registry_path)
                    {
                        inputs
                            .markers
                            .insert(resolve_reference(&directory.join(source))?);
                        inputs.cacheable = false;
                    }
                    tables.push(value);
                }
            } else if let Some(values) = table.as_array() {
                tables.extend(values);
            }
        }
    }
    if !inputs.cacheable {
        tracing::debug!(
            "cargo rejection memo bypassed because local source directories, included configuration, or complex member globs require a larger input closure"
        );
    }
    let mut normalized = BTreeMap::new();
    for (path, bytes) in inputs.files {
        let identity = if inputs.originals.contains(&path) {
            format!("original:{}", resolve_reference(&path)?)
        } else {
            format!(
                "trial:{}",
                crate::ownership::relativize(&project.root, &path)
            )
        };
        normalized.insert(identity, bytes);
    }
    let mut digest = Sha256::new();
    for (identity, bytes) in normalized {
        frame(&mut digest, identity.as_bytes());
        if let Some(bytes) = bytes {
            digest.update([1]);
            frame(&mut digest, &bytes);
        } else {
            digest.update([0]);
        }
    }
    for marker in inputs.markers {
        frame(&mut digest, b"uncaptured-local-source");
        frame(&mut digest, marker.as_str().as_bytes());
    }
    Ok(CapturedDigest {
        digest: digest.finalize().into(),
        cacheable: inputs.cacheable,
        manifests,
    })
}

fn canonical_directory(path: &Utf8Path) -> Result<Utf8PathBuf, CoreError> {
    let canonical = std::fs::canonicalize(path).map_err(|err| filesystem_error(path, &err))?;
    Utf8PathBuf::from_path_buf(canonical)
        .map_err(|path| CoreError::PathEncoding(path.display().to_string()))
}

fn environment_digest(
    environment: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> [u8; 32] {
    let environment = environment.collect::<BTreeMap<_, _>>();
    let mut digest = Sha256::new();
    for (name, value) in environment {
        frame(&mut digest, name.as_encoded_bytes());
        frame(&mut digest, value.as_encoded_bytes());
    }
    digest.finalize().into()
}

fn collect_tree(
    root: &Utf8Path,
    paths: &mut BTreeSet<Utf8PathBuf>,
    visited: &mut BTreeSet<std::path::PathBuf>,
) -> Result<(), CoreError> {
    let mut pending = vec![root.to_path_buf()];
    // Discover member manifests independently of the candidate's owning-member list.
    // Explicit member and path references cover inputs outside the unpruned tree.
    while let Some(directory) = pending.pop() {
        // Capture direct config aliases before canonical directory deduplication.
        if directory.file_name() == Some(".cargo") {
            for basename in ["config", "config.toml"] {
                let config = directory.join(basename);
                match std::fs::symlink_metadata(&config) {
                    Ok(_) => {
                        paths.insert(config);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(filesystem_error(&config, &err)),
                }
            }
        }
        let canonical =
            std::fs::canonicalize(&directory).map_err(|err| filesystem_error(&directory, &err))?;
        if !visited.insert(canonical) {
            continue;
        }
        let mut entries = std::fs::read_dir(&directory)
            .map_err(|err| filesystem_error(&directory, &err))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| filesystem_error(&directory, &err))?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let path = Utf8PathBuf::from_path_buf(entry.path())
                .map_err(|path| CoreError::PathEncoding(path.display().to_string()))?;
            let kind = entry
                .file_type()
                .map_err(|err| filesystem_error(&path, &err))?;
            if kind.is_symlink() {
                if path.file_name() == Some(".cargo") {
                    for basename in ["config", "config.toml"] {
                        let config = path.join(basename);
                        match std::fs::symlink_metadata(&config) {
                            Ok(_) => {
                                paths.insert(config);
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                            Err(err) => return Err(filesystem_error(&config, &err)),
                        }
                    }
                } else if path.file_name() == Some(crate::CARGO_MANIFEST)
                    || (path.parent().and_then(Utf8Path::file_name) == Some(".cargo")
                        && matches!(path.file_name(), Some("config" | "config.toml")))
                {
                    paths.insert(path);
                } else {
                    // A simple workspace glob can select the alias itself.
                    // Read its manifest directly without following the directory tree.
                    let manifest = path.join(crate::CARGO_MANIFEST);
                    match std::fs::symlink_metadata(&manifest) {
                        Ok(_) => {
                            paths.insert(manifest);
                            for basename in [".cargo/config", ".cargo/config.toml"] {
                                let config = path.join(basename);
                                match std::fs::symlink_metadata(&config) {
                                    Ok(_) => {
                                        paths.insert(config);
                                    }
                                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                                    Err(err) => return Err(filesystem_error(&config, &err)),
                                }
                            }
                        }
                        Err(err)
                            if matches!(
                                err.kind(),
                                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                            ) => {}
                        Err(err) => return Err(filesystem_error(&manifest, &err)),
                    }
                }
                continue;
            }
            if kind.is_dir() {
                // Explicit member and path references are inventoried separately.
                // Rescanning discovers new members without trusting a stale path set.
                if matches!(path.file_name(), Some("target" | ".git" | "node_modules"))
                    || path.join("CACHEDIR.TAG").is_file()
                {
                    // A one-level workspace glob can name a pruned directory itself.
                    // Capture its direct inputs without walking its build or cache contents.
                    for basename in ["Cargo.toml", ".cargo/config", ".cargo/config.toml"] {
                        let input = path.join(basename);
                        match std::fs::symlink_metadata(&input) {
                            Ok(_) => {
                                paths.insert(input);
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                            Err(err) => return Err(filesystem_error(&input, &err)),
                        }
                    }
                    continue;
                }
                pending.push(path);
            } else if path.file_name() == Some(crate::CARGO_MANIFEST)
                || (path.parent().and_then(Utf8Path::file_name) == Some(".cargo")
                    && matches!(path.file_name(), Some("config" | "config.toml")))
            {
                paths.insert(path);
            }
        }
    }
    Ok(())
}

fn read_input(path: &Utf8Path) -> Result<Option<Vec<u8>>, CoreError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(filesystem_error(path, &err)),
    }
}

fn resolve_reference(path: &Utf8Path) -> Result<Utf8PathBuf, CoreError> {
    let mut existing = path.to_path_buf();
    let mut suffix = Vec::new();
    loop {
        match std::fs::canonicalize(&existing) {
            Ok(canonical) => {
                let mut resolved = Utf8PathBuf::from_path_buf(canonical)
                    .map_err(|path| CoreError::PathEncoding(path.display().to_string()))?;
                // Retain missing components verbatim: collapsing `missing/..` could hash an
                // existing sibling even though the resolver still fails on the missing directory.
                for component in suffix.iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let component = existing
                    .components()
                    .next_back()
                    .ok_or_else(|| filesystem_error(path, &err))?;
                suffix.push(component.as_str().to_owned());
                if !existing.pop() {
                    return Err(CoreError::Filesystem(format!(
                        "cannot find existing ancestor of {path}"
                    )));
                }
            }
            Err(err) => return Err(filesystem_error(path, &err)),
        }
    }
}

fn frame(digest: &mut Sha256, bytes: &[u8]) {
    digest.update((bytes.len() as u64).to_le_bytes());
    digest.update(bytes);
}

fn manifest_references(
    path: &Utf8Path,
    bytes: &[u8],
    cache: &InputCache,
) -> Result<Vec<Utf8PathBuf>, CoreError> {
    let Some(document) = cache.document(bytes) else {
        return Ok(Vec::new());
    };
    let directory = path
        .parent()
        .ok_or_else(|| CoreError::Filesystem(format!("manifest has no parent: {path}")))?;
    let mut references = Vec::new();
    if let Some(members) = document
        .get("workspace")
        .and_then(|workspace| workspace.get("members"))
        .and_then(toml::Value::as_array)
    {
        for member in members.iter().filter_map(toml::Value::as_str) {
            let joined = directory.join(member);
            // Scanning the literal prefix is a conservative glob expansion; every matching member
            // and config is included without depending on Cargo or the owning-member list.
            let mut prefix = Utf8PathBuf::new();
            for component in joined.components() {
                if is_glob_component(&component) {
                    break;
                }
                prefix.push(component.as_str());
            }
            references.push(prefix);
        }
    }
    let mut tables = vec![document.as_ref()];
    if let Some(workspace) = document.get("workspace") {
        tables.push(workspace);
    }
    if let Some(targets) = document.get("target").and_then(toml::Value::as_table) {
        tables.extend(targets.values());
    }
    for table in tables {
        for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
            if let Some(dependencies) = table.get(section).and_then(toml::Value::as_table) {
                collect_dependency_paths(directory, dependencies.values(), &mut references);
            }
        }
    }
    if let Some(patches) = document.get("patch").and_then(toml::Value::as_table) {
        for patch in patches.values().filter_map(toml::Value::as_table) {
            collect_dependency_paths(directory, patch.values(), &mut references);
        }
    }
    if let Some(replacements) = document.get("replace").and_then(toml::Value::as_table) {
        collect_dependency_paths(directory, replacements.values(), &mut references);
    }
    if let Some(workspace) = document
        .get("package")
        .and_then(|package| package.get("workspace"))
        .and_then(toml::Value::as_str)
    {
        references.push(directory.join(workspace));
    }
    Ok(references)
}

// Only normal components hold member patterns.
// A Windows verbatim prefix such as `\\?\C:` contains `?` without being a glob.
fn is_glob_component(component: &Utf8Component<'_>) -> bool {
    matches!(component, Utf8Component::Normal(name) if name.contains(['*', '?', '[', '{']))
}

fn is_recursive_glob_component(component: &Utf8Component<'_>) -> bool {
    matches!(component, Utf8Component::Normal(name) if name.contains("**"))
}

fn collect_dependency_paths<'a>(
    directory: &Utf8Path,
    dependencies: impl Iterator<Item = &'a toml::Value>,
    references: &mut Vec<Utf8PathBuf>,
) {
    for dependency in dependencies {
        if let Some(path) = dependency.get("path").and_then(toml::Value::as_str) {
            references.push(directory.join(path));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre;
    use cooldown_core::{GeneratedMembers, PackageId, UpdateKind, Version};
    use indoc::{formatdoc, indoc};

    fn fixture() -> eyre::Result<(tempfile::TempDir, Project)> {
        let directory = tempfile::tempdir()?;
        let root = crate::test_support::canonical_root(&directory)?;
        std::fs::create_dir_all(root.join("members/app"))?;
        std::fs::create_dir_all(root.join("members/other"))?;
        std::fs::write(
            root.join("Cargo.toml"),
            indoc! {r#"
            [workspace]
            members = ["members/*"]
        "#},
        )?;
        for member in ["app", "other"] {
            std::fs::write(
                root.join("members").join(member).join("Cargo.toml"),
                formatdoc! {r#"
                    [package]
                    name = {member:?}
                    version = "1.0.0"
                "#},
            )?;
        }
        let project = Project {
            manifest: root.join("Cargo.toml"),
            root,
            kind: crate::CARGO_ID,
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: GeneratedMembers::default(),
        };
        Ok((directory, project))
    }

    fn change() -> Change {
        Change {
            package: PackageId::new(crate::CARGO_ID, "dep", None),
            from: Version::new("1.0.0"),
            to: Version::new("2.0.0"),
            kind: UpdateKind::Major,
            downgrade: false,
            direct: true,
            members: vec![MemberRef {
                name: "app".into(),
                path: "members/app".into(),
            }],
        }
    }

    fn key(project: &Project, change: &Change) -> eyre::Result<MemoKey> {
        Ok(MemoKey::capture(
            project,
            MemoOperation::Widen,
            &[change],
            &[],
        )?)
    }

    #[test]
    fn every_resolution_input_invalidates_the_key() -> eyre::Result<()> {
        for relative in [
            "Cargo.toml",
            "Cargo.lock",
            "members/other/Cargo.toml",
            "generated/Cargo.toml",
            ".cargo/config",
            "members/other/.cargo/config.toml",
        ] {
            let (_directory, project) = fixture()?;
            let change = change();
            let before = key(&project, &change)?;
            let path = project.root.join(relative);
            std::fs::create_dir_all(
                path.parent()
                    .ok_or_else(|| eyre::eyre!("input has no parent"))?,
            )?;
            let content = if relative.ends_with("Cargo.toml") {
                indoc! {r#"
                    [package]
                    name = "changed"
                    version = "1.0.0"
                "#}
            } else if relative.contains(".cargo") {
                indoc! {"
                    [net]
                    offline = true
                "}
            } else {
                "changed"
            };
            std::fs::write(path, content)?;
            assert_ne!(before, key(&project, &change)?, "{relative}");
        }
        Ok(())
    }

    #[test]
    fn key_preserves_operation_source_members_and_followers() -> eyre::Result<()> {
        let (_directory, project) = fixture()?;
        let original = change();
        let before = key(&project, &original)?;
        for operation in [MemoOperation::Precise, MemoOperation::Seed] {
            assert_ne!(
                before.clone(),
                MemoKey::capture(&project, operation, &[&original], &[])?
            );
        }
        let mut changed = original.clone();
        changed.package.registry = Some("other-index".into());
        assert_ne!(before, key(&project, &changed)?);
        changed = original.clone();
        changed.members.push(changed.members[0].clone());
        assert_ne!(before, key(&project, &changed)?);
        changed = original.clone();
        changed.direct = false;
        assert_ne!(before, key(&project, &changed)?);
        changed = original.clone();
        changed.members[0].path = "members/other".into();
        assert_ne!(before, key(&project, &changed)?);
        let followers = [MemberRef {
            name: "other".into(),
            path: "members/other".into(),
        }];
        assert_ne!(
            before,
            MemoKey::capture(&project, MemoOperation::Widen, &[&original], &followers)?
        );
        Ok(())
    }

    #[test]
    fn equivalent_roots_share_keys_and_new_members_invalidate() -> eyre::Result<()> {
        let (_first_directory, first) = fixture()?;
        let (_second_directory, second) = fixture()?;
        let change = change();
        assert_ne!(key(&first, &change)?, key(&second, &change)?);
        let memo = RejectionMemo::default();
        memo.register_origin(&second.root, &first.root)?;
        assert_eq!(
            memo.key(
                &first,
                MemoOperation::Widen,
                &[&change],
                &[],
                MemoMetadataMode::Resolve
            )?,
            memo.key(
                &second,
                MemoOperation::Widen,
                &[&change],
                &[],
                MemoMetadataMode::Resolve
            )?
        );
        std::fs::create_dir(first.root.join("members/new"))?;
        std::fs::write(
            first.root.join("members/new/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "new"
                version = "1.0.0"
            "#},
        )?;
        assert_ne!(key(&first, &change)?, key(&second, &change)?);
        Ok(())
    }

    #[test]
    fn unrelated_directories_and_metadata_paths_preserve_the_key() -> eyre::Result<()> {
        let (_directory, project) = fixture()?;
        std::fs::write(
            project.root.join("members/app/Cargo.toml"),
            indoc! {r#"
            [package]
            name = "app"
            version = "1.0.0"
            [package.metadata.example]
            path = "not-a-dependency"
        "#},
        )?;
        let change = change();
        let before = key(&project, &change)?;
        std::fs::create_dir_all(project.root.join("target/new/cache"))?;
        std::fs::write(project.root.join("target/new/cache/unrelated"), "bytes")?;
        assert_eq!(before, key(&project, &change)?);
        Ok(())
    }

    #[test]
    fn external_path_dependency_bytes_are_captured() -> eyre::Result<()> {
        let (_directory, project) = fixture()?;
        let external_directory = tempfile::tempdir()?;
        let external = crate::test_support::canonical_root(&external_directory)?;
        let external_path = toml::Value::String(external.to_string()).to_string();
        std::fs::write(
            external.join("Cargo.toml"),
            indoc! {r#"
                [package]
                name = "external"
                version = "1.0.0"
            "#},
        )?;
        std::fs::write(
            project.root.join("members/app/Cargo.toml"),
            formatdoc! {r#"
                [package]
                name = "app"
                version = "1.0.0"
                [dependencies.external]
                path = {external_path}
            "#},
        )?;
        let change = change();
        let before = key(&project, &change)?;
        std::fs::write(
            external.join("Cargo.toml"),
            indoc! {r#"
                [package]
                name = "external"
                version = "2.0.0"
            "#},
        )?;
        assert_ne!(before, key(&project, &change)?);
        Ok(())
    }

    #[test]
    fn parent_components_in_member_patterns_are_captured() -> eyre::Result<()> {
        let (_directory, project) = fixture()?;
        std::fs::write(
            &project.manifest,
            indoc! {r#"
                [workspace]
                members = ["members/../members/*"]
            "#},
        )?;
        let change = change();
        let before = key(&project, &change)?;
        std::fs::write(
            project.root.join("members/other/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "changed"
            "#},
        )?;
        assert_ne!(before, key(&project, &change)?);
        Ok(())
    }

    #[test]
    fn absolute_external_member_globs_capture_new_members_and_configs() -> eyre::Result<()> {
        let (_directory, project) = fixture()?;
        let external_directory = tempfile::tempdir()?;
        let external = crate::test_support::canonical_root(&external_directory)?;
        let pattern = toml::Value::String(external.join("members/*").to_string()).to_string();
        std::fs::create_dir_all(external.join("members/first"))?;
        std::fs::write(
            external.join("members/first/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "first"
            "#},
        )?;
        std::fs::write(
            &project.manifest,
            formatdoc! {"
                [workspace]
                members = [{pattern}]
            "},
        )?;
        let change = change();
        let before = key(&project, &change)?;
        std::fs::create_dir_all(external.join("members/new/.cargo"))?;
        std::fs::write(
            external.join("members/new/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "new"
            "#},
        )?;
        assert_ne!(before, key(&project, &change)?);
        let before_config = key(&project, &change)?;
        std::fs::write(
            external.join("members/new/.cargo/config.toml"),
            indoc! {"
                [net]
                offline = true
            "},
        )?;
        assert_ne!(before_config, key(&project, &change)?);
        Ok(())
    }

    #[test]
    fn each_change_identity_field_invalidates_the_key() -> eyre::Result<()> {
        let (_directory, project) = fixture()?;
        let original = change();
        let before = key(&project, &original)?;
        let mut changed = original.clone();
        changed.package.name = "another".into();
        assert_ne!(before, key(&project, &changed)?);
        changed = original.clone();
        changed.from = Version::new("1.1.0");
        assert_ne!(before, key(&project, &changed)?);
        changed = original.clone();
        changed.to = Version::new("2.1.0");
        assert_ne!(before, key(&project, &changed)?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn nested_symlink_config_alias_is_hashed_after_target_was_visited() -> eyre::Result<()> {
        let (_directory, project) = fixture()?;
        let shared = project.root.join("shared-config");
        std::fs::create_dir(&shared)?;
        std::fs::write(
            shared.join("config.toml"),
            indoc! {"
            [net]
            offline = true
        "},
        )?;
        std::os::unix::fs::symlink(&shared, project.root.join("members/app/.cargo"))?;
        let change = change();
        let before = key(&project, &change)?;
        std::fs::write(
            shared.join("config.toml"),
            indoc! {"
            [net]
            offline = false
        "},
        )?;
        assert_ne!(before, key(&project, &change)?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlink_parent_dependency_tracks_the_physical_sibling() -> eyre::Result<()> {
        let (_directory, project) = fixture()?;
        let external_directory = tempfile::tempdir()?;
        let external = crate::test_support::canonical_root(&external_directory)?;
        std::fs::create_dir_all(external.join("linked"))?;
        std::fs::create_dir_all(external.join("dep"))?;
        std::fs::write(
            external.join("dep/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "dep"
                version = "1.0.0"
            "#},
        )?;
        std::os::unix::fs::symlink(
            external.join("linked"),
            project.root.join("members/app/link"),
        )?;
        std::fs::write(
            project.root.join("members/app/Cargo.toml"),
            indoc! {r#"
            [package]
            name = "app"
            version = "1.0.0"
            [dependencies.dep]
            path = "link/../dep"
        "#},
        )?;
        let memo = RejectionMemo::default();
        let change = change();
        let before = memo.key(
            &project,
            MemoOperation::Precise,
            &[&change],
            &[],
            MemoMetadataMode::Resolve,
        )?;
        std::fs::write(
            external.join("dep/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "dep"
                version = "2.0.0"
            "#},
        )?;
        assert_ne!(
            before,
            memo.key(
                &project,
                MemoOperation::Precise,
                &[&change],
                &[],
                MemoMetadataMode::Resolve
            )?
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn missing_reference_preserves_symlink_parent_semantics() -> eyre::Result<()> {
        let (_directory, project) = fixture()?;
        let external_directory = tempfile::tempdir()?;
        let external = crate::test_support::canonical_root(&external_directory)?;
        std::fs::create_dir(external.join("linked"))?;
        std::os::unix::fs::symlink(
            external.join("linked"),
            project.root.join("members/app/link"),
        )?;
        let path = project.root.join("members/app/link/../missing");
        assert_eq!(resolve_reference(&path)?, external.join("missing"));
        let path = project.root.join("members/app/link/missing/../dep");
        assert_eq!(
            resolve_reference(&path)?,
            external.join("linked/missing/../dep")
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn manifest_aliases_capture_each_relative_dependency_context() -> eyre::Result<()> {
        let (_directory, mut project) = fixture()?;
        let outer = project.root.clone();
        project.root = outer.join("project");
        project.manifest = project.root.join("Cargo.toml");
        for relative in ["project/members/app", "project/b", "project/deps", "deps"] {
            std::fs::create_dir_all(outer.join(relative))?;
        }
        std::fs::write(
            &project.manifest,
            indoc! {r#"
            [workspace]
            members = ["members/*", "b"]
        "#},
        )?;
        let shared = outer.join("shared.toml");
        std::fs::write(
            &shared,
            indoc! {r#"
            [package]
            name = "owner"
            version = "1.0.0"
            [dependencies.dep]
            path = "../../deps"
        "#},
        )?;
        for relative in ["members/app/Cargo.toml", "b/Cargo.toml"] {
            std::os::unix::fs::symlink(&shared, project.root.join(relative))?;
        }
        for relative in ["project/deps/Cargo.toml", "deps/Cargo.toml"] {
            std::fs::write(
                outer.join(relative),
                indoc! {r#"
                    [package]
                    name = "dep"
                    version = "1.0.0"
                "#},
            )?;
        }
        let change = change();
        let before = key(&project, &change)?;
        std::fs::write(
            outer.join("deps/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "dep"
                version = "2.0.0"
            "#},
        )?;
        assert_ne!(before, key(&project, &change)?);
        Ok(())
    }

    #[test]
    fn filesystem_followers_select_named_workspace_members_only() -> eyre::Result<()> {
        let (_directory, mut project) = fixture()?;
        std::fs::create_dir(project.root.join("parked"))?;
        std::fs::write(
            project.root.join("parked/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "app"
                version = "1.0.0"
            "#},
        )?;
        project.generated_members = GeneratedMembers::declared(vec!["other".into(), "app".into()]);
        assert_eq!(
            RejectionMemo::default().followers(&project)?,
            vec![
                MemberRef {
                    name: "app".into(),
                    path: "members/app".into()
                },
                MemberRef {
                    name: "other".into(),
                    path: "members/other".into()
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn filesystem_followers_reject_excluded_and_ambiguous_names() -> eyre::Result<()> {
        let (_directory, mut project) = fixture()?;
        project.generated_members = GeneratedMembers::declared(vec!["other".into()]);
        std::fs::write(
            &project.manifest,
            indoc! {r#"
                [workspace]
                members = ["members/app"]
                exclude = ["members/other"]
            "#},
        )?;
        assert!(matches!(
            RejectionMemo::default().followers(&project),
            Err(CoreError::Config(_))
        ));
        std::fs::write(
            &project.manifest,
            indoc! {r#"
                [workspace]
                members = ["members/*"]
            "#},
        )?;
        std::fs::write(
            project.root.join("members/app/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "other"
                version = "1.0.0"
            "#},
        )?;
        assert!(matches!(
            RejectionMemo::default().followers(&project),
            Err(CoreError::Config(_))
        ));
        Ok(())
    }

    #[test]
    fn filesystem_followers_include_implicit_path_members() -> eyre::Result<()> {
        let (_directory, mut project) = fixture()?;
        project.generated_members = GeneratedMembers::declared(vec!["other".into()]);
        std::fs::write(
            &project.manifest,
            indoc! {r#"
                [workspace]
                members = ["members/app"]
            "#},
        )?;
        std::fs::write(
            project.root.join("members/app/Cargo.toml"),
            indoc! {r#"
            [package]
            name = "app"
            version = "1.0.0"
            [dependencies.other]
            path = "../other"
        "#},
        )?;
        assert_eq!(
            RejectionMemo::default().followers(&project)?,
            vec![MemberRef {
                name: "other".into(),
                path: "members/other".into()
            }]
        );
        Ok(())
    }

    fn nested_project(base: &Utf8Path, relative: &str) -> eyre::Result<Project> {
        let root = base.join(relative);
        std::fs::create_dir_all(&root)?;
        std::fs::write(
            root.join("Cargo.toml"),
            indoc! {r#"
                [package]
                name = "app"
                version = "1.0.0"
            "#},
        )?;
        Ok(Project {
            manifest: root.join("Cargo.toml"),
            root,
            kind: crate::CARGO_ID,
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: GeneratedMembers::default(),
        })
    }

    #[test]
    fn original_ancestor_configuration_changes_the_key() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let base = crate::test_support::canonical_root(&directory)?;
        let first = nested_project(&base, "first/project")?;
        let second = nested_project(&base, "second/project")?;
        for ancestor in ["first", "second"] {
            std::fs::create_dir(base.join(ancestor).join(".cargo"))?;
            std::fs::write(
                base.join(ancestor).join(".cargo/config.toml"),
                indoc! {"
                    [net]
                    offline = true
                "},
            )?;
        }
        let change = change();
        assert_ne!(key(&first, &change)?, key(&second, &change)?);
        let before = key(&first, &change)?;
        std::fs::write(
            base.join("first/.cargo/config.toml"),
            indoc! {"
                [net]
                offline = false
            "},
        )?;
        assert_ne!(before, key(&first, &change)?);
        Ok(())
    }

    #[test]
    fn staged_copies_share_origin_and_external_input_identities() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let base = crate::test_support::canonical_root(&directory)?;
        let source = nested_project(&base, "source")?;
        let first = nested_project(&base, "stage-a/tree/source")?;
        let second = nested_project(&base, "stage-b/tree/source")?;
        for project in [&source, &first, &second] {
            let dependency = project
                .root
                .parent()
                .ok_or_else(|| eyre::eyre!("source has no parent"))?
                .join("dep");
            std::fs::create_dir_all(&dependency)?;
            std::fs::write(
                dependency.join("Cargo.toml"),
                indoc! {r#"
                    [package]
                    name = "dep"
                    version = "1.0.0"
                "#},
            )?;
            std::fs::write(
                &project.manifest,
                indoc! {r#"
                [package]
                name = "app"
                version = "1.0.0"
                [dependencies.dep]
                path = "../dep"
            "#},
            )?;
        }
        let memo = RejectionMemo::default();
        memo.register_origin(&first.root, &source.root)?;
        memo.register_origin(&second.root, &source.root)?;
        let change = change();
        let first_key = memo.key(
            &first,
            MemoOperation::Precise,
            &[&change],
            &[],
            MemoMetadataMode::Resolve,
        )?;
        let second_key = memo.key(
            &second,
            MemoOperation::Precise,
            &[&change],
            &[],
            MemoMetadataMode::Resolve,
        )?;
        assert_eq!(first_key, second_key);
        Ok(())
    }

    #[test]
    fn original_config_patch_closures_share_across_staged_root_depths() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let base = crate::test_support::canonical_root(&directory)?;
        let source = nested_project(&base, "source")?;
        let first = nested_project(&base, "stage-a/tree/source")?;
        let second = nested_project(&base, "stage-b/source")?;
        let patched = nested_project(&base, "patched")?;
        std::fs::create_dir(base.join(".cargo"))?;
        std::fs::write(
            base.join(".cargo/config.toml"),
            indoc! {r#"
            [patch.crates-io.dep]
            path = "patched"
        "#},
        )?;
        let memo = RejectionMemo::default();
        memo.register_origin(&first.root, &source.root)?;
        memo.register_origin(&second.root, &source.root)?;
        let first_key = memo.key(
            &first,
            MemoOperation::Seed,
            &[],
            &[],
            MemoMetadataMode::Skip,
        )?;
        let second_key = memo.key(
            &second,
            MemoOperation::Seed,
            &[],
            &[],
            MemoMetadataMode::Skip,
        )?;
        assert_eq!(first_key, second_key);
        std::fs::write(
            &patched.manifest,
            indoc! {r#"
                [package]
                name = "app"
                version = "2.0.0"
            "#},
        )?;
        assert_ne!(
            first_key,
            memo.key(
                &first,
                MemoOperation::Seed,
                &[],
                &[],
                MemoMetadataMode::Skip
            )?
        );
        Ok(())
    }

    #[test]
    fn every_file_registry_url_form_bypasses_storage() -> eyre::Result<()> {
        let (_directory, project) = fixture()?;
        std::fs::create_dir(project.root.join(".cargo"))?;
        std::fs::create_dir(project.root.join("registry"))?;
        let registry = project.root.join("registry");
        for prefix in ["file:", "FiLe:", "  sparse+FILE:", "file://"] {
            let index = toml::Value::String(format!("{prefix}{registry}")).to_string();
            std::fs::write(
                project.root.join(".cargo/config.toml"),
                formatdoc! {"
                    [registries.local]
                    index = {index}
                "},
            )?;
            let memo = RejectionMemo::default();
            let key = memo.key(
                &project,
                MemoOperation::Seed,
                &[],
                &[],
                MemoMetadataMode::Skip,
            )?;
            assert!(!key.cacheable, "{prefix}");
            memo.insert(key.clone(), MemoRejection::default());
            assert!(memo.get(&key).is_none(), "{prefix}");
        }
        Ok(())
    }

    #[test]
    fn referenced_source_directories_never_replay_or_store() -> eyre::Result<()> {
        let (_directory, project) = fixture()?;
        std::fs::create_dir_all(project.root.join(".cargo"))?;
        std::fs::create_dir(project.root.join("vendor"))?;
        std::fs::write(
            project.root.join(".cargo/config.toml"),
            indoc! {r#"
            [source.crates-io]
            replace-with = "vendored"
            [source.vendored]
            directory = "vendor"
        "#},
        )?;
        let memo = RejectionMemo::default();
        let key = memo.key(
            &project,
            MemoOperation::Seed,
            &[],
            &[],
            MemoMetadataMode::Skip,
        )?;
        assert!(!key.cacheable);
        memo.insert(key.clone(), MemoRejection::default());
        assert!(memo.get(&key).is_none());
        Ok(())
    }

    #[test]
    fn failed_origin_registration_disables_the_staged_root() -> eyre::Result<()> {
        let (_directory, project) = fixture()?;
        let memo = RejectionMemo::default();
        assert!(
            memo.register_origin(&project.root, &project.root.join("missing"))
                .is_err()
        );
        assert!(
            memo.key(
                &project,
                MemoOperation::Seed,
                &[],
                &[],
                MemoMetadataMode::Skip
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn package_metadata_environment_is_not_a_local_resolver_source() {
        for name in [
            "CARGO_PKG_VERSION_PATCH",
            "CARGO_PKG_VERSION",
            "CARGO_PKG_NAME",
            "CARGO_MANIFEST_DIR",
            "CARGO_TARGET_DIR",
            "CARGO_SOURCE_DIRECTORY",
        ] {
            assert!(!is_local_source_environment(name), "{name}");
        }
        for name in [
            "CARGO_SOURCE_VENDOR_DIRECTORY",
            "CARGO_SOURCE_PRIVATE_LOCAL_REGISTRY",
            "CARGO_PATCH_CRATES_IO_DEP_PATH",
            "CARGO_PATHS",
        ] {
            assert!(is_local_source_environment(name), "{name}");
        }
    }

    #[test]
    fn metadata_mode_and_environment_values_are_key_inputs() -> eyre::Result<()> {
        let (_directory, project) = fixture()?;
        let memo = RejectionMemo::default();
        assert_ne!(
            memo.key(
                &project,
                MemoOperation::Widen,
                &[],
                &[],
                MemoMetadataMode::Skip
            )?,
            memo.key(
                &project,
                MemoOperation::Widen,
                &[],
                &[],
                MemoMetadataMode::Resolve
            )?
        );
        let first = environment_digest(
            [(
                std::ffi::OsString::from("CARGO_NET_OFFLINE"),
                std::ffi::OsString::from("true"),
            )]
            .into_iter(),
        );
        let second = environment_digest(
            [(
                std::ffi::OsString::from("CARGO_NET_OFFLINE"),
                std::ffi::OsString::from("false"),
            )]
            .into_iter(),
        );
        assert_ne!(first, second);
        let first_key = MemoKey::capture_cached(
            &project,
            MemoOperation::Widen,
            &[],
            &[],
            &InputCache::default(),
            CaptureContext {
                original_root: project.root.clone(),
                metadata_mode: MemoMetadataMode::Skip,
                environment: first,
                lock: LockSource::Disk,
            },
        )?;
        let second_key = MemoKey::capture_cached(
            &project,
            MemoOperation::Widen,
            &[],
            &[],
            &InputCache::default(),
            CaptureContext {
                original_root: project.root.clone(),
                metadata_mode: MemoMetadataMode::Skip,
                environment: second,
                lock: LockSource::Disk,
            },
        )?;
        assert_ne!(first_key, second_key);
        Ok(())
    }

    #[test]
    fn recursive_member_globs_bypass_pruned_inventory() -> eyre::Result<()> {
        let (_directory, project) = fixture()?;
        std::fs::write(
            &project.manifest,
            indoc! {r#"
                [workspace]
                members = ["members/**"]
            "#},
        )?;
        let memo = RejectionMemo::default();
        let key = memo.key(
            &project,
            MemoOperation::Seed,
            &[],
            &[],
            MemoMetadataMode::Skip,
        )?;
        assert!(!key.cacheable);
        Ok(())
    }

    #[test]
    fn build_and_cache_directory_contents_are_pruned() -> eyre::Result<()> {
        let (_directory, project) = fixture()?;
        for directory in ["target", ".git", "node_modules", "cache"] {
            let nested = project.root.join(directory).join("nested/.cargo");
            std::fs::create_dir_all(&nested)?;
            if directory == "cache" {
                std::fs::write(
                    project.root.join(directory).join("CACHEDIR.TAG"),
                    "Signature: 8a477f597d28d172789f06886806bc55a",
                )?;
            }
            std::fs::write(
                nested.join("config.toml"),
                indoc! {"
                [net]
                offline = true
            "},
            )?;
        }
        let change = change();
        let before = key(&project, &change)?;
        for directory in ["target", ".git", "node_modules", "cache"] {
            std::fs::write(
                project
                    .root
                    .join(directory)
                    .join("nested/.cargo/config.toml"),
                indoc! {"
                    [net]
                    offline = false
                "},
            )?;
        }
        assert_eq!(before, key(&project, &change)?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unrelated_directory_symlinks_are_not_walked() -> eyre::Result<()> {
        let (_directory, project) = fixture()?;
        let external_directory = tempfile::tempdir()?;
        let external = crate::test_support::canonical_root(&external_directory)?;
        std::fs::create_dir(external.join(".cargo"))?;
        std::fs::write(
            external.join(".cargo/config.toml"),
            indoc! {"
                [net]
                offline = true
            "},
        )?;
        std::os::unix::fs::symlink(&external, project.root.join("assets"))?;
        let change = change();
        let before = key(&project, &change)?;
        std::fs::write(
            external.join(".cargo/config.toml"),
            indoc! {"
                [net]
                offline = false
            "},
        )?;
        assert_eq!(before, key(&project, &change)?);
        Ok(())
    }

    /// Replay keeps the latest detail of the highest origin: a violation outranks every resolver
    /// error before or after it, and a later violation replaces an earlier one, while an overshoot
    /// of the target and a joint attribution that missed it rank below a refusal.
    #[test]
    fn replay_keeps_the_latest_detail_of_the_highest_origin() {
        let key: (String, String, String) = ("dep".into(), "1".into(), "2".into());
        let effect = |detail: RejectionDetail| RejectionEffect {
            key: key.clone(),
            detail,
        };
        let replay = |effects: Vec<RejectionEffect>| {
            let mut rejections = PinRejections::new();
            MemoRejection {
                effects,
                ..MemoRejection::default()
            }
            .apply(&mut rejections);
            rejections.get(&key).map(|detail| detail.text.clone())
        };

        // Within one origin the latest wins.
        assert_eq!(
            replay(vec![
                effect(RejectionDetail::resolver("first".into(), Vec::new())),
                effect(RejectionDetail::resolver("last".into(), Vec::new())),
            ])
            .as_deref(),
            Some("last")
        );

        // A violation survives a later resolver error, and a later violation replaces it.
        assert_eq!(
            replay(vec![
                effect(RejectionDetail::resolver("cargo".into(), Vec::new())),
                effect(RejectionDetail::violation(
                    "guard".into(),
                    TargetReach::Unknown
                )),
                effect(RejectionDetail::resolver("trailing pin".into(), Vec::new())),
            ])
            .as_deref(),
            Some("guard")
        );
        assert_eq!(
            replay(vec![
                effect(RejectionDetail::violation(
                    "first guard".into(),
                    TargetReach::Unknown
                )),
                effect(RejectionDetail::violation(
                    "last guard".into(),
                    TargetReach::Unknown
                )),
            ])
            .as_deref(),
            Some("last guard")
        );

        // An empty replay records nothing.
        let mut rejections = PinRejections::new();
        MemoRejection::default().apply(&mut rejections);
        assert!(rejections.is_empty());

        // An overshoot past the target says nothing of it: a Cargo refusal of the exact target and
        // a violation found there outrank it, and it outranks only a joint attribution that
        // missed the target.
        let overshoot =
            || RejectionDetail::violation("past the target".into(), TargetReach::Overshot);
        let missed = || RejectionDetail::violation("sibling split".into(), TargetReach::Missed);
        assert_eq!(
            replay(vec![
                effect(RejectionDetail::violation(
                    "split".into(),
                    TargetReach::Reached
                )),
                effect(overshoot()),
            ])
            .as_deref(),
            Some("split")
        );
        assert_eq!(
            replay(vec![effect(missed()), effect(overshoot())]).as_deref(),
            Some("past the target")
        );
        assert_eq!(
            replay(vec![effect(overshoot()), effect(missed())]).as_deref(),
            Some("past the target")
        );
        // The order one change's attempts run in: its pin is refused, a joint probe blames it by
        // name while it stays on its old line, its widened pin is refused by the requirement that
        // actually blocks it, and the widen's resolve overshoots the target. The refusal naming
        // the blocker stays.
        assert_eq!(
            replay(vec![
                effect(RejectionDetail::resolver(
                    "member requirement".into(),
                    Vec::new()
                )),
                effect(missed()),
                effect(RejectionDetail::resolver(
                    "held by gdown".into(),
                    Vec::new()
                )),
                effect(overshoot()),
            ])
            .as_deref(),
            Some("held by gdown")
        );
    }
}
