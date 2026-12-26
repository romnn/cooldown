//! Stages Cargo's locked filesystem topology for isolated resolver mutations.

use crate::cargocmd::{Cargo, StagingMetadata};
use crate::tool::CargoTool;
use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{
    AcceptedProjectState, AcceptedPublication, CoreError, IsolatedMutation,
    IsolatedMutationStrategy, LockInputs, Project, ProjectInputSnapshot, ProjectMutationJournal,
    ProjectMutationState, Result, fs::ProjectCoordination, fs::RecoveryAuthority,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};

/// A Cargo trial paired with every source input and output that authorized it.
struct CargoMutationStage {
    #[expect(
        dead_code,
        reason = "the field keeps the staged project directory alive"
    )]
    scratch: tempfile::TempDir,
    /// The canonical directory the staged topology lives in, which only cooldown writes.
    tree: Utf8PathBuf,
    source: Project,
    staged: Project,
    preimage: ProjectMutationJournal,
    inputs: ProjectInputSnapshot,
    cargo: Cargo,
    source_topology: StagingMetadata,
    layout: StagingLayout,
    source_files: BTreeSet<Utf8PathBuf>,
    recovery_authority: Option<RecoveryAuthority>,
}

/// The manifests a locked resolve of `project` reads: every local package's, and the root of each
/// other workspace such a package inherits from; its members' are the root manifest and each
/// workspace member's, as Cargo selects them.
///
/// # Errors
///
/// Returns [`CoreError::StaleLock`] when the lock does not resolve as it is, or the error that
/// keeps Cargo from describing the locked topology.
pub(crate) async fn lock_input_manifests(cargo: &Cargo, project: &Project) -> Result<LockInputs> {
    reject_custom_lockfile(&project.root)?;
    let layout = StagingLayout::new(project, cargo.staging_metadata(&project.root).await?)?;
    Ok(LockInputs {
        paths: layout
            .package_roots
            .iter()
            .map(|root| root.join("Cargo.toml"))
            .collect(),
        members: layout
            .output_paths
            .into_iter()
            .filter(|path| path.as_str() != "Cargo.lock")
            .collect(),
    })
}

#[derive(Clone)]
pub(crate) struct StagingLayout {
    common_root: Utf8PathBuf,
    source_root: Utf8PathBuf,
    package_roots: BTreeSet<Utf8PathBuf>,
    target_paths: BTreeSet<Utf8PathBuf>,
    config_dirs: BTreeSet<Utf8PathBuf>,
    ambient_config_dirs: BTreeSet<Utf8PathBuf>,
    toolchain_dirs: BTreeSet<Utf8PathBuf>,
    vendor_roots: BTreeSet<Utf8PathBuf>,
    ambient_vendor_roots: BTreeSet<Utf8PathBuf>,
    output_paths: Vec<Utf8PathBuf>,
}

#[async_trait]
impl IsolatedMutationStrategy for CargoTool {
    async fn prepare(
        &self,
        source: &Project,
        coordination: &ProjectCoordination,
    ) -> Result<Box<dyn IsolatedMutation>> {
        coordination.validate_current()?;
        let recovery_authority = coordination.recovery_authority().cloned();
        let stage = CargoMutationStage::prepare(self.cargo(), source, recovery_authority).await?;
        self.register_memo_origin(&stage.staged, source, &stage.tree);
        Ok(Box::new(stage))
    }
}

#[async_trait]
impl IsolatedMutation for CargoMutationStage {
    fn project(&self) -> &Project {
        &self.staged
    }

    fn accepted_state(&self) -> Result<AcceptedProjectState> {
        let candidate = ProjectMutationState::capture(&self.staged.root, &self.preimage)?;
        AcceptedProjectState::new(self.preimage.clone(), candidate, self.inputs.clone())
    }

    async fn publish(&self, accepted: &AcceptedProjectState) -> Result<AcceptedPublication> {
        cooldown_core::interrupt::ensure_not_requested("publishing the staged Cargo project")?;
        let recovery_authority = self.recovery_authority.as_ref().ok_or_else(|| {
            CoreError::LockUnreadable(format!(
                "recoverable Cargo publication is unavailable for {}; recovery requires a Git worktree on a platform where cooldown can verify owner-private authority",
                self.source.root
            ))
        })?;
        recovery_authority.validate_current()?;
        self.validate_source_topology().await?;
        self.validate_source_shape()?;
        accepted.validate_source(&self.source.root)?;
        crate::publication::publish_accepted(&self.source, accepted, recovery_authority)
    }
}

impl CargoMutationStage {
    async fn prepare(
        cargo: &Cargo,
        source: &Project,
        recovery_authority: Option<RecoveryAuthority>,
    ) -> Result<Self> {
        reject_custom_lockfile(&source.root)?;
        reject_unsupported_config_environment(std::env::vars_os())?;
        let metadata = cargo
            .staging_metadata(&source.root)
            .await
            .map_err(|error| match error {
                // A lock that is stale or absent is not an isolation failure: nothing about the
                // filesystem is wrong, the resolve simply does not exist yet, and the remedy is
                // the lock. Passing it through keeps the `stale_lock` kind (and its
                // `--allow-stale-lock` contract) the same in `upgrade`/`fix` as in `check`.
                // An interruption stays one, so the run reports it once.
                error @ (CoreError::StaleLock(_) | CoreError::Interrupted(_)) => error,
                error => isolation_error(format!(
                    "Cargo could not describe the locked source topology: {error}"
                )),
            })?;
        let layout = StagingLayout::new(source, metadata.clone())?;
        let source_files = layout.source_files()?;
        let preimage = capture_outputs(&source.root, &layout.output_paths)?;
        let (scratch, topology) = staging_tree()?;
        let input_paths = source_files
            .iter()
            .filter(|path| !layout.is_output(path))
            .cloned()
            .collect::<Vec<_>>();
        let inputs = layout.stage_inputs(&topology, &input_paths, &BTreeMap::new())?;
        layout.copy_outputs_to(&topology, &source_files)?;
        validate_staged_inputs(&inputs)?;

        let staged = layout.staged_project(&topology, source)?;
        let initial = ProjectMutationState::capture(&staged.root, &preimage)?;
        let initial =
            AcceptedProjectState::new(preimage.clone(), initial, ProjectInputSnapshot::default())?;
        if initial.changed_files().next().is_some() {
            return Err(isolation_error(
                "Cargo outputs changed while cooldown staged the isolated project",
            ));
        }

        Ok(CargoMutationStage {
            scratch,
            tree: canonical_utf8(&topology)?,
            source: source.clone(),
            staged,
            preimage,
            inputs,
            cargo: cargo.clone(),
            source_topology: metadata,
            layout,
            source_files,
            recovery_authority,
        })
    }

    async fn validate_source_topology(&self) -> Result<()> {
        let current = self
            .cargo
            .staging_metadata(&self.source.root)
            .await
            .map_err(|error| match error {
                // An interruption stays one, so the run reports it once.
                error @ CoreError::Interrupted(_) => error,
                error => CoreError::LockConflict(format!(
                    "could not revalidate Cargo's workspace topology: {error}; left source project files untouched"
                )),
            })?;
        if current != self.source_topology {
            return Err(CoreError::LockConflict(
                "Cargo's workspace members, package identities, manifests, or targets changed during the isolated trial; left source project files untouched"
                    .to_string(),
            ));
        }
        Ok(())
    }

    fn validate_source_shape(&self) -> Result<()> {
        let current = self.layout.source_files().map_err(|error| {
            CoreError::LockConflict(format!(
                "could not revalidate Cargo's resolution-input shape: {error}; left source project files untouched"
            ))
        })?;
        if current != self.source_files {
            return Err(CoreError::LockConflict(
                "Cargo's resolution inputs changed shape during the isolated trial; left source project files untouched"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

/// A throwaway copy of a Cargo project with everything its resolve reads.
pub(crate) struct StagedCopy {
    #[expect(
        dead_code,
        reason = "the field keeps the staged project directory alive"
    )]
    scratch: tempfile::TempDir,
    pub(crate) project: Project,
    /// The directory of the copy, and the source directory it reproduces.
    tree: Utf8PathBuf,
    source: Utf8PathBuf,
}

impl StagedCopy {
    /// `error` with the copy's paths as the source spells them.
    pub(crate) fn at_source(&self, error: CoreError) -> CoreError {
        let relabel = |text: String| text.replace(self.tree.as_str(), self.source.as_str());
        match error {
            CoreError::Tool {
                tool,
                termination,
                stderr,
            } => CoreError::Tool {
                tool,
                termination,
                stderr: relabel(stderr),
            },
            CoreError::Config(detail) => CoreError::Config(relabel(detail)),
            error => error,
        }
    }
}

/// Creates an empty directory for a staged topology that no Cargo configuration above it reaches.
fn staging_tree() -> Result<(tempfile::TempDir, Utf8PathBuf)> {
    let scratch = tempfile::tempdir()?;
    let scratch_path = utf8_path(scratch.path().to_owned())?;
    reject_staging_ancestor_overrides(&scratch_path)?;
    let topology = scratch_path.join("tree");
    std::fs::create_dir_all(&topology)?;
    Ok((scratch, topology))
}

fn validate_staged_inputs(inputs: &ProjectInputSnapshot) -> Result<()> {
    inputs.validate().map_err(|error| {
        isolation_error(format!(
            "Cargo's resolution inputs changed while cooldown staged them: {error}"
        ))
    })
}

impl StagingLayout {
    pub(crate) fn new(source: &Project, metadata: StagingMetadata) -> Result<Self> {
        let canonical_source = canonical_utf8(&source.root)?;
        let canonical_workspace = canonical_utf8(&metadata.workspace_root)?;
        if canonical_source != canonical_workspace {
            return Err(isolation_error(format!(
                "Cargo reported workspace root {canonical_workspace}, but cooldown selected {}",
                source.root
            )));
        }

        let mut package_roots = BTreeSet::new();
        let mut target_paths = BTreeSet::new();
        let mut output_paths = vec![
            Utf8PathBuf::from("Cargo.lock"),
            Utf8PathBuf::from("Cargo.toml"),
        ];
        package_roots.insert(canonical_source.clone());
        let mut members = BTreeSet::new();
        for package in metadata.packages {
            let manifest_parent = package.manifest_path.parent().ok_or_else(|| {
                isolation_error(format!(
                    "Cargo package manifest has no parent: {}",
                    package.manifest_path
                ))
            })?;
            let local = package.workspace_member
                || package.source.is_none()
                || package.manifest_path.starts_with(&canonical_source);
            if !local {
                continue;
            }
            package_roots.insert(manifest_parent.to_owned());
            target_paths.extend(package.target_paths);
            if package.workspace_member {
                let relative = package
                    .manifest_path
                    .strip_prefix(&canonical_source)
                    .map_err(|_| {
                        isolation_error(format!(
                            "workspace member manifest is outside the selected project: {}",
                            package.manifest_path
                        ))
                    })?
                    .to_owned();
                output_paths.push(relative);
                members.insert(manifest_parent.to_owned());
            }
        }

        let (config_dirs, ambient_config_dirs) = cargo_config_dirs(&canonical_source)?;
        let toolchain_dirs = canonical_source
            .ancestors()
            .map(Utf8Path::to_owned)
            .collect::<BTreeSet<_>>();
        let config_paths = cargo_config_paths(&config_dirs)?;
        let toolchain_paths = rust_toolchain_paths(&toolchain_dirs)?;
        let ambient_config_paths = cargo_config_paths(&ambient_config_dirs)?;
        let configured = configured_packages(&config_paths)?;
        // Cargo reads its home in place, so a package that is patched there needs no copy.
        let ambient_vendor_roots = configured_packages(&ambient_config_paths)?.vendor_roots;
        let vendor_roots = configured.vendor_roots;
        // A local package outside the selected workspace inherits its `workspace = true` keys from
        // its *own* workspace root, which cargo finds by walking up from the package — so that
        // root manifest must exist in the staged topology, or every inherited key dies with
        // "failed to find a workspace root". Seeding the closure walk with those roots also
        // stages the `[workspace.dependencies]` path targets that member manifests name only as
        // `dep.workspace = true`.
        let mut searched = foreign_workspace_roots(&package_roots, &canonical_source);
        searched.extend(package_roots.iter().cloned());
        searched.extend(configured.patched);
        // Cargo lists the targets of the packages the resolve uses alone, yet refuses a manifest
        // without a target wherever it reads one: an unused `[patch]`, or a dependency that only
        // the versions of a trial activate.
        for root in manifest_directories(searched, &members) {
            if package_roots.insert(root.clone()) {
                target_paths.extend(inferred_targets(&root));
            }
        }
        let mut topology_paths = vec![canonical_source.clone()];
        topology_paths.extend(package_roots.iter().cloned());
        topology_paths.extend(vendor_roots.iter().cloned());
        topology_paths.extend(
            config_paths
                .iter()
                .filter_map(|path| path.parent().map(Utf8Path::to_owned)),
        );
        topology_paths.extend(
            toolchain_paths
                .iter()
                .filter_map(|path| path.parent().map(Utf8Path::to_owned)),
        );
        let common_root = common_ancestor(&topology_paths)?;
        output_paths.sort();
        output_paths.dedup();
        Ok(StagingLayout {
            common_root,
            source_root: canonical_source,
            package_roots,
            target_paths,
            config_dirs,
            ambient_config_dirs,
            toolchain_dirs,
            vendor_roots,
            ambient_vendor_roots,
            output_paths,
        })
    }

    /// The manifests the resolve reads, by the path it reads them at, with the contents of the
    /// files `locate` maps their real paths to; one it maps to nothing is left out.
    pub(crate) fn manifests(
        &self,
        locate: impl Fn(&Utf8Path) -> Option<Utf8PathBuf>,
    ) -> Result<BTreeMap<Utf8PathBuf, Vec<u8>>> {
        let mut manifests = BTreeMap::new();
        for root in &self.package_roots {
            let manifest = root.join("Cargo.toml");
            if let Some(file) = locate(&canonical_utf8(&manifest)?) {
                manifests.insert(manifest, std::fs::read(file)?);
            }
        }
        Ok(manifests)
    }

    /// Copies `source` as it is now, except that the manifests in `edited` get their contents
    /// there.
    pub(crate) fn copy(
        &self,
        source: &Project,
        edited: &BTreeMap<Utf8PathBuf, Vec<u8>>,
    ) -> Result<StagedCopy> {
        reject_unsupported_config_environment(std::env::vars_os())?;
        let (scratch, topology) = staging_tree()?;
        let files: Vec<_> = self.source_files()?.into_iter().collect();
        validate_staged_inputs(&self.stage_inputs(&topology, &files, edited)?)?;
        Ok(StagedCopy {
            scratch,
            project: self.staged_project(&topology, source)?,
            tree: canonical_utf8(&topology)?,
            source: self.common_root.clone(),
        })
    }

    /// Writes each of `inputs` that Cargo does not read from its home into `topology`, one in
    /// `edited` with its contents there, and returns the state the inputs were in.
    fn stage_inputs(
        &self,
        topology: &Utf8Path,
        inputs: &[Utf8PathBuf],
        edited: &BTreeMap<Utf8PathBuf, Vec<u8>>,
    ) -> Result<ProjectInputSnapshot> {
        ProjectInputSnapshot::capture_with_contents(inputs, |source, contents, permissions| {
            if self.is_ambient(source) {
                return Ok(());
            }
            let destination = self.staged_path(topology, source)?;
            let parent = destination.parent().ok_or_else(|| {
                isolation_error(format!("staged Cargo input has no parent: {destination}"))
            })?;
            std::fs::create_dir_all(parent)?;
            let contents = edited.get(source).map_or(contents, Vec::as_slice);
            std::fs::write(&destination, contents).map_err(|error| {
                isolation_error(format!(
                    "cannot faithfully isolate Cargo input {source}: {error}"
                ))
            })?;
            std::fs::set_permissions(&destination, permissions.clone())?;
            Ok(())
        })
    }

    /// `source` as `topology` holds it.
    fn staged_project(&self, topology: &Utf8Path, source: &Project) -> Result<Project> {
        let root = canonical_utf8(&self.staged_path(topology, &self.source_root)?)?;
        Ok(Project {
            manifest: root.join("Cargo.toml"),
            root,
            ..source.clone()
        })
    }

    fn source_files(&self) -> Result<BTreeSet<Utf8PathBuf>> {
        let mut files = BTreeSet::new();
        for root in &self.package_roots {
            let manifest = root.join("Cargo.toml");
            require_regular_file(&manifest, "Cargo package manifest")?;
            files.insert(manifest);
        }
        for root in &self.vendor_roots {
            collect_vendor_files(root, root, &mut files)?;
        }
        for root in &self.ambient_vendor_roots {
            collect_vendor_files(root, root, &mut files)?;
        }
        files.extend(self.target_paths.iter().cloned());
        files.extend(cargo_config_paths(&self.config_dirs)?);
        files.extend(cargo_config_paths(&self.ambient_config_dirs)?);
        files.extend(rust_toolchain_paths(&self.toolchain_dirs)?);
        for relative in &self.output_paths {
            let source = self.source_root.join(relative);
            match std::fs::symlink_metadata(&source) {
                Ok(metadata) if metadata.file_type().is_file() => {
                    files.insert(source);
                }
                Ok(_) => {
                    return Err(isolation_error(format!(
                        "Cargo mutation output is not a regular file: {source}"
                    )));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(files)
    }

    fn copy_outputs_to(&self, topology: &Utf8Path, files: &BTreeSet<Utf8PathBuf>) -> Result<()> {
        for source in files {
            if !self.is_output(source) {
                continue;
            }
            let destination = self.staged_path(topology, source)?;
            let parent = destination.parent().ok_or_else(|| {
                isolation_error(format!("staged Cargo input has no parent: {destination}"))
            })?;
            std::fs::create_dir_all(parent)?;
            std::fs::copy(source, &destination).map_err(|error| {
                isolation_error(format!(
                    "cannot faithfully isolate Cargo input {source}: {error}"
                ))
            })?;
        }
        Ok(())
    }

    fn staged_path(&self, topology: &Utf8Path, source: &Utf8Path) -> Result<Utf8PathBuf> {
        let relative = source.strip_prefix(&self.common_root).map_err(|_| {
            isolation_error(format!(
                "Cargo input {source} is outside staging topology {}",
                self.common_root
            ))
        })?;
        Ok(topology.join(relative))
    }

    fn is_output(&self, path: &Utf8Path) -> bool {
        path.strip_prefix(&self.source_root)
            .is_ok_and(|relative| self.output_paths.contains(&relative.to_owned()))
    }

    fn is_ambient(&self, path: &Utf8Path) -> bool {
        self.ambient_config_dirs
            .iter()
            .any(|directory| path.starts_with(directory))
            || self
                .ambient_vendor_roots
                .iter()
                .any(|directory| path.starts_with(directory))
    }
}

fn collect_vendor_files(
    root: &Utf8Path,
    directory: &Utf8Path,
    files: &mut BTreeSet<Utf8PathBuf>,
) -> Result<()> {
    for entry in std::fs::read_dir(directory).map_err(|error| {
        isolation_error(format!(
            "cannot faithfully isolate vendored Cargo source {directory}: {error}"
        ))
    })? {
        let entry = entry?;
        let path = utf8_path(entry.path())?;
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_vendor_files(root, &path, files)?;
        } else if file_type.is_file() {
            files.insert(path);
        } else {
            return Err(isolation_error(format!(
                "cannot faithfully isolate symlink or special entry {path} below vendored source {root}"
            )));
        }
    }
    Ok(())
}

struct CargoConfigEnvironment {
    cargo_home: Option<(Utf8PathBuf, bool)>,
}

fn cargo_config_environment() -> Result<CargoConfigEnvironment> {
    // Cargo treats an empty `CARGO_HOME` as unset.
    let cargo_home = match std::env::var_os("CARGO_HOME").filter(|home| !home.is_empty()) {
        Some(path) => Some((utf8_path(std::path::PathBuf::from(path))?, true)),
        // Cargo's default home follows the platform home directory, which on Windows is the
        // user profile rather than `HOME`.
        None => std::env::home_dir()
            .map(|home| home.join(".cargo"))
            .map(utf8_path)
            .transpose()?
            .map(|path| (path, false)),
    };
    Ok(CargoConfigEnvironment { cargo_home })
}

pub(crate) fn cargo_config_dirs(
    workspace: &Utf8Path,
) -> Result<(BTreeSet<Utf8PathBuf>, BTreeSet<Utf8PathBuf>)> {
    Ok(cargo_config_dirs_with_environment(
        workspace,
        &cargo_config_environment()?,
    ))
}

fn cargo_config_dirs_with_environment(
    workspace: &Utf8Path,
    environment: &CargoConfigEnvironment,
) -> (BTreeSet<Utf8PathBuf>, BTreeSet<Utf8PathBuf>) {
    let mut config_dirs = workspace
        .ancestors()
        .map(|ancestor| ancestor.join(".cargo"))
        .collect::<BTreeSet<_>>();
    let mut ambient_config_dirs = BTreeSet::new();
    if let Some((cargo_home, configured)) = &environment.cargo_home {
        if *configured && !cargo_home.is_absolute() {
            config_dirs.insert(workspace.join(cargo_home));
        } else {
            config_dirs.remove(cargo_home);
            ambient_config_dirs.insert(cargo_home.clone());
        }
    }
    (config_dirs, ambient_config_dirs)
}

pub(crate) fn cargo_config_paths(
    config_dirs: &BTreeSet<Utf8PathBuf>,
) -> Result<BTreeSet<Utf8PathBuf>> {
    let mut paths = BTreeSet::new();
    for config_dir in config_dirs {
        for name in ["config", "config.toml"] {
            let path = config_dir.join(name);
            match std::fs::symlink_metadata(&path) {
                Ok(_) => {
                    require_regular_file(&path, "Cargo configuration")?;
                    paths.insert(path);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(isolation_error(format!(
                        "cannot faithfully isolate Cargo configuration {path}: {error}"
                    )));
                }
            }
        }
    }
    Ok(paths)
}

fn rust_toolchain_paths(directories: &BTreeSet<Utf8PathBuf>) -> Result<BTreeSet<Utf8PathBuf>> {
    let mut paths = BTreeSet::new();
    for directory in directories {
        for name in ["rust-toolchain", "rust-toolchain.toml"] {
            let path = directory.join(name);
            match std::fs::symlink_metadata(&path) {
                Ok(_) => {
                    require_regular_file(&path, "Rust toolchain configuration")?;
                    paths.insert(path);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(isolation_error(format!(
                        "cannot faithfully isolate Rust toolchain configuration {path}: {error}"
                    )));
                }
            }
        }
    }
    Ok(paths)
}

fn reject_staging_ancestor_overrides(scratch: &Utf8Path) -> Result<()> {
    reject_staging_ancestor_overrides_with_environment(scratch, &cargo_config_environment()?)
}

/// Whether Cargo run in the private `tree` of a staged copy reads only the configuration the
/// native input key captures.
///
/// The key captures the configuration of the original project, which staging copied into the tree.
/// Configuration in or above the copy's scratch directory, which staging refuses only while it
/// prepares the copy, would apply as well.
/// So would a Cargo home relative to the command's directory, which resolves elsewhere from the
/// copy than from the original project.
pub(crate) fn staged_configuration_captured(tree: &Utf8Path) -> bool {
    let ancestors = tree
        .ancestors()
        .skip(1)
        .map(Utf8Path::to_owned)
        .collect::<BTreeSet<_>>();
    cargo_config_environment()
        .is_ok_and(|environment| staged_configuration_captured_in(&ancestors, &environment))
}

/// Whether Cargo reads only captured configuration in a staged copy whose tree lies below
/// `ancestors`, the scratch directory included.
fn staged_configuration_captured_in(
    ancestors: &BTreeSet<Utf8PathBuf>,
    environment: &CargoConfigEnvironment,
) -> bool {
    let relative_home = environment
        .cargo_home
        .as_ref()
        .is_some_and(|(cargo_home, configured)| *configured && !cargo_home.is_absolute());
    !relative_home && reject_ancestor_overrides(ancestors, environment).is_ok()
}

fn reject_staging_ancestor_overrides_with_environment(
    scratch: &Utf8Path,
    environment: &CargoConfigEnvironment,
) -> Result<()> {
    let ancestors = scratch
        .ancestors()
        .skip(1)
        .map(Utf8Path::to_owned)
        .collect::<BTreeSet<_>>();
    reject_ancestor_overrides(&ancestors, environment)
}

/// Rejects Cargo or Rust toolchain configuration in any of `ancestors`, the directories above a
/// staging location, other than the Cargo home `environment` names.
fn reject_ancestor_overrides(
    ancestors: &BTreeSet<Utf8PathBuf>,
    environment: &CargoConfigEnvironment,
) -> Result<()> {
    let mut config_dirs = ancestors
        .iter()
        .map(|ancestor| ancestor.join(".cargo"))
        .collect::<BTreeSet<_>>();
    if let Some((cargo_home, configured)) = &environment.cargo_home
        && (!configured || cargo_home.is_absolute())
    {
        config_dirs.remove(cargo_home);
    }
    let unexpected = cargo_config_paths(&config_dirs)?
        .into_iter()
        .chain(rust_toolchain_paths(ancestors)?)
        .next();
    if let Some(path) = unexpected {
        return Err(isolation_error(format!(
            "Cargo's temporary staging location inherits configuration from {path}; choose a temporary directory whose ancestors do not contain Cargo or Rust toolchain configuration"
        )));
    }
    Ok(())
}

/// The local packages that Cargo configuration adds to those of the manifests.
#[derive(Default)]
struct ConfiguredPackages {
    /// The directories of vendored packages, by their real paths.
    vendor_roots: BTreeSet<Utf8PathBuf>,
    /// The packages that a `[patch]` names by path, whether or not the resolve uses them.
    patched: BTreeSet<Utf8PathBuf>,
}

fn configured_packages(configs: &BTreeSet<Utf8PathBuf>) -> Result<ConfiguredPackages> {
    let mut configured = ConfiguredPackages::default();
    for config in configs {
        let value: toml::Value =
            toml::from_str(&std::fs::read_to_string(config)?).map_err(|error| {
                isolation_error(format!(
                    "cannot parse Cargo configuration {config}: {error}"
                ))
            })?;
        reject_unsupported_config_inputs(config, &value)?;
        let references = cargo_config_references(config, &value)?;
        for directory in &references.vendors {
            configured.vendor_roots.insert(canonical_utf8(directory)?);
        }
        for package in &references.packages {
            configured
                .patched
                .insert(crate::ownership::normalize(package));
        }
    }
    Ok(configured)
}

#[derive(Debug, Default)]
pub(crate) struct CargoConfigReferences {
    pub(crate) directories: BTreeSet<Utf8PathBuf>,
    vendors: BTreeSet<Utf8PathBuf>,
    pub(crate) packages: BTreeSet<Utf8PathBuf>,
    pub(crate) includes: BTreeSet<Utf8PathBuf>,
}

pub(crate) fn cargo_config_references(
    config: &Utf8Path,
    value: &toml::Value,
) -> Result<CargoConfigReferences> {
    let base = config
        .parent()
        .and_then(Utf8Path::parent)
        .ok_or_else(|| isolation_error(format!("Cargo config has no project base: {config}")))?;
    let mut references = CargoConfigReferences::default();
    if let Some(sources) = value.get("source").and_then(toml::Value::as_table) {
        for source in sources.values() {
            for field in ["directory", "local-registry"] {
                if let Some(directory) = source.get(field).and_then(toml::Value::as_str) {
                    let directory = base.join(directory);
                    if field == "directory" {
                        references.vendors.insert(directory.clone());
                    }
                    references.directories.insert(directory);
                }
            }
            for field in ["registry", "git"] {
                if let Some(source) = source.get(field).and_then(toml::Value::as_str)
                    && let Some(path) = file_registry_path(source)
                {
                    references.directories.insert(base.join(path));
                }
            }
        }
    }
    if let Some(registries) = value.get("registries").and_then(toml::Value::as_table) {
        for registry in registries.values() {
            if let Some(index) = registry.get("index").and_then(toml::Value::as_str)
                && let Some(path) = file_registry_path(index)
            {
                references.directories.insert(base.join(path));
            }
        }
    }
    if let Some(paths) = value.get("paths").and_then(toml::Value::as_array) {
        references.packages.extend(
            paths
                .iter()
                .filter_map(toml::Value::as_str)
                .map(|path| base.join(path)),
        );
    }
    if let Some(registries) = value.get("patch").and_then(toml::Value::as_table) {
        for dependencies in registries.values().filter_map(toml::Value::as_table) {
            for dependency in dependencies.values() {
                if let Some(path) = dependency.get("path").and_then(toml::Value::as_str) {
                    references.packages.insert(base.join(path));
                }
                if let Some(path) = dependency
                    .get("git")
                    .and_then(toml::Value::as_str)
                    .and_then(file_registry_path)
                {
                    references.directories.insert(base.join(path));
                }
            }
        }
    }
    if let Some(includes) = value.get("include") {
        if let Some(include) = includes.as_str() {
            references
                .includes
                .insert(config.parent().unwrap_or(base).join(include));
        } else if let Some(includes) = includes.as_array() {
            references.includes.extend(
                includes
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .map(|include| config.parent().unwrap_or(base).join(include)),
            );
        }
    }
    Ok(references)
}

fn reject_unsupported_config_inputs(config: &Utf8Path, value: &toml::Value) -> Result<()> {
    if custom_lockfile_configured(value) {
        return Err(unsupported_config(
            config,
            "sets `resolver.lockfile-path`; cooldown currently requires the workspace-root `Cargo.lock`",
        ));
    }
    if value.get("include").is_some() {
        return Err(unsupported_config(
            config,
            "uses `include`, whose recursive input closure is not yet supported",
        ));
    }
    if value.get("paths").is_some() {
        return Err(unsupported_config(
            config,
            "uses local `paths` overrides, which are not yet supported",
        ));
    }
    let has_local_registry = value
        .get("source")
        .and_then(toml::Value::as_table)
        .is_some_and(|sources| {
            sources.values().any(|source| {
                source
                    .get("local-registry")
                    .and_then(toml::Value::as_str)
                    .is_some()
            })
        });
    if has_local_registry {
        return Err(unsupported_config(
            config,
            "uses a `local-registry` source, which is not yet supported",
        ));
    }
    if config_uses_file_registry(value) {
        return Err(unsupported_config(
            config,
            "uses a file-backed registry URL, whose local input closure is not yet supported",
        ));
    }
    Ok(())
}

fn unsupported_config(config: &Utf8Path, detail: &str) -> CoreError {
    CoreError::Config(format!("Cargo configuration {config} {detail}"))
}

fn custom_lockfile_configured(value: &toml::Value) -> bool {
    value
        .get("resolver")
        .and_then(toml::Value::as_table)
        .is_some_and(|resolver| resolver.contains_key("lockfile-path"))
}

fn config_uses_file_registry(value: &toml::Value) -> bool {
    let is_file_url = |candidate: &toml::Value, key: &str| {
        candidate
            .get(key)
            .and_then(toml::Value::as_str)
            .is_some_and(is_file_registry_url)
    };
    value
        .get("source")
        .and_then(toml::Value::as_table)
        .is_some_and(|sources| {
            sources
                .values()
                .any(|source| is_file_url(source, "registry"))
        })
        || value
            .get("registries")
            .and_then(toml::Value::as_table)
            .is_some_and(|registries| {
                registries
                    .values()
                    .any(|registry| is_file_url(registry, "index"))
            })
}

fn is_file_registry_url(value: &str) -> bool {
    let value = value.trim_start().to_ascii_lowercase();
    value.starts_with("file:") || value.starts_with("sparse+file:")
}

pub(crate) fn file_registry_path(value: &str) -> Option<&str> {
    if !is_file_registry_url(value) {
        return None;
    }
    let value = value.trim_start();
    let value = if value
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("sparse+"))
    {
        value.get(7..)?
    } else {
        value
    };
    let colon = value.find(':')?;
    let path = value.get(colon + 1..)?;
    Some(path.strip_prefix("//").unwrap_or(path))
}

fn reject_unsupported_config_environment(
    variables: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<()> {
    for (key, value) in variables {
        if !cargo_registry_index_variable(&key) {
            continue;
        }
        let value = value.into_string().map_err(|_| {
            CoreError::Config(format!(
                "Cargo registry index environment variable {} is not valid UTF-8; cooldown cannot audit its resolver input",
                key.to_string_lossy()
            ))
        })?;
        if is_file_registry_url(&value) {
            return Err(CoreError::Config(format!(
                "Cargo registry index environment variable {} uses a file-backed URL, whose local input closure is not yet supported",
                key.to_string_lossy()
            )));
        }
    }
    Ok(())
}

fn cargo_registry_index_variable(key: &OsStr) -> bool {
    key.to_str().is_some_and(|key| {
        #[cfg(windows)]
        let key = key.to_ascii_uppercase();
        key.starts_with("CARGO_REGISTRIES_")
            && key.ends_with("_INDEX")
            && key.len() > "CARGO_REGISTRIES__INDEX".len()
    })
}

/// Rejects a project whose Cargo configuration moves the lock away from the workspace root.
///
/// Every read and every mutation of a project calls this, so a `resolver.lockfile-path` project is
/// refused per project at run time. Detection cannot refuse it any earlier: the marker is the
/// manifest, and whether a project's configuration is supported is a property of the project, not
/// of the scan that found it.
pub(crate) fn reject_custom_lockfile(workspace: &Utf8Path) -> Result<()> {
    reject_custom_lockfile_roots(&[workspace])
}

fn reject_custom_lockfile_roots(workspaces: &[&Utf8Path]) -> Result<()> {
    if workspaces.is_empty() {
        return Ok(());
    }
    if std::env::var_os("CARGO_RESOLVER_LOCKFILE_PATH").is_some() {
        return Err(CoreError::Config(
            "`CARGO_RESOLVER_LOCKFILE_PATH` is set; cooldown currently requires Cargo's workspace-root `Cargo.lock`"
                .to_string(),
        ));
    }
    let environment = cargo_config_environment()?;
    let mut configs = BTreeSet::new();
    for workspace in workspaces {
        let (config_dirs, ambient_config_dirs) =
            cargo_config_dirs_with_environment(workspace, &environment);
        for config in cargo_config_paths(&config_dirs)?
            .into_iter()
            .chain(cargo_config_paths(&ambient_config_dirs)?)
        {
            configs.insert(canonical_utf8(&config)?);
        }
    }
    for config in configs {
        let contents = std::fs::read_to_string(&config).map_err(|error| {
            isolation_error(format!("cannot read Cargo configuration {config}: {error}"))
        })?;
        let value: toml::Value = toml::from_str(&contents).map_err(|error| {
            CoreError::Config(format!(
                "cannot parse Cargo configuration {config}: {error}"
            ))
        })?;
        reject_custom_lockfile_config(&config, &value)?;
    }
    Ok(())
}

fn reject_custom_lockfile_config(config: &Utf8Path, value: &toml::Value) -> Result<()> {
    if custom_lockfile_configured(value) {
        return Err(unsupported_config(
            config,
            "sets `resolver.lockfile-path`; cooldown currently requires the workspace-root `Cargo.lock`",
        ));
    }
    if value.get("include").is_some() {
        return Err(unsupported_config(
            config,
            "uses `include`; cooldown cannot prove that included configuration preserves the workspace-root `Cargo.lock`",
        ));
    }
    Ok(())
}

/// The workspace roots owning staged packages that live outside the selected workspace.
///
/// For each package root not under `source_root`, this walks up to the nearest ancestor whose
/// manifest declares a top-level `[workspace]` table — the root cargo itself would find for the
/// package. A package whose own manifest declares `[workspace]` is its own root and contributes
/// nothing (the walk starts at the parent). Only the root manifest is needed: cargo resolves
/// `workspace = true` inheritance from it alone, without loading the workspace's other members.
fn foreign_workspace_roots(
    package_roots: &BTreeSet<Utf8PathBuf>,
    source_root: &Utf8Path,
) -> BTreeSet<Utf8PathBuf> {
    let mut roots = BTreeSet::new();
    for package in package_roots {
        if package.starts_with(source_root) {
            continue;
        }
        if crate::ownership::declares_workspace(&package.join("Cargo.toml")) {
            continue;
        }
        for ancestor in package.ancestors().skip(1) {
            if crate::ownership::declares_workspace(&ancestor.join("Cargo.toml")) {
                roots.insert(ancestor.to_owned());
                break;
            }
        }
    }
    roots
}

/// The files Cargo infers the targets and the build script of the package at `root` from.
///
/// Like Cargo, this skips hidden entries, and directories that are symbolic links.
/// Cargo only checks that the files exist, so one that cannot be read is left out as well.
fn inferred_targets(root: &Utf8Path) -> Vec<Utf8PathBuf> {
    let source = root.join("src");
    let mut files = vec![
        root.join("build.rs"),
        source.join("lib.rs"),
        source.join("main.rs"),
    ];
    for directory in [
        source.join("bin"),
        root.join("examples"),
        root.join("tests"),
        root.join("benches"),
    ] {
        // Cargo infers nothing from a directory it cannot list.
        let Ok(entries) = directory.read_dir_utf8() else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_name().starts_with('.') {
                continue;
            }
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                files.push(entry.path().join("main.rs"));
            } else if entry.path().extension() == Some("rs") {
                files.push(entry.into_path());
            }
        }
    }
    files.retain(|file| file.is_file() && std::fs::File::open(file).is_ok());
    files
}

/// The directories of the manifests a resolve may read, starting from those of `packages`: each
/// package's path dependencies, whether active or not, and the workspace that a package inherits
/// from.
///
/// The selected workspace's own `members` inherit from the root the copy is made of.
/// Cargo may never look at some of these manifests, so one that is missing or cannot be read is
/// left out instead of failing the run; Cargo reports it if it does look.
fn manifest_directories(
    packages: BTreeSet<Utf8PathBuf>,
    members: &BTreeSet<Utf8PathBuf>,
) -> BTreeSet<Utf8PathBuf> {
    let mut directories = BTreeSet::new();
    let mut pending: VecDeque<_> = packages.into_iter().collect();
    while let Some(root) = pending.pop_front() {
        if directories.contains(&root) {
            continue;
        }
        let Some(manifest) = std::fs::read_to_string(root.join("Cargo.toml"))
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
        else {
            continue;
        };
        pending.extend(
            manifest_dependency_paths(&manifest)
                .into_iter()
                .map(|path| crate::ownership::normalize(&root.join(path))),
        );
        if !members.contains(&root) {
            pending.extend(inherited_workspace(&root, &manifest));
        }
        directories.insert(root);
    }
    directories
}

/// The root of the workspace that the package at `root` inherits from, if it inherits a key: the
/// one its `package.workspace` names, else the nearest above it.
///
/// Cargo also passes a workspace that excludes the package, and follows the `package.workspace`
/// of a manifest above it, neither of which this replays.
fn inherited_workspace(root: &Utf8Path, manifest: &toml::Value) -> Option<Utf8PathBuf> {
    if manifest.get("workspace").is_some() || !inherits(manifest) {
        return None;
    }
    let pointer = manifest
        .get("package")
        .and_then(|package| package.get("workspace"))
        .and_then(toml::Value::as_str);
    if let Some(pointer) = pointer {
        return Some(crate::ownership::normalize(&root.join(pointer)));
    }
    root.ancestors()
        .skip(1)
        .find(|ancestor| crate::ownership::declares_workspace(&ancestor.join("Cargo.toml")))
        .map(Utf8Path::to_owned)
}

/// Whether any table of a manifest inherits a key from its workspace.
fn inherits(value: &toml::Value) -> bool {
    value.as_table().is_some_and(|table| {
        table.iter().any(|(key, value)| {
            (key == "workspace" && value.as_bool() == Some(true)) || inherits(value)
        })
    })
}

fn manifest_dependency_paths(value: &toml::Value) -> Vec<String> {
    let mut paths = Vec::new();
    let Some(root) = value.as_table() else {
        return paths;
    };
    collect_dependency_groups(root, &mut paths);
    if let Some(workspace) = root.get("workspace").and_then(toml::Value::as_table) {
        collect_dependency_groups(workspace, &mut paths);
    }
    if let Some(targets) = root.get("target").and_then(toml::Value::as_table) {
        for target in targets.values().filter_map(toml::Value::as_table) {
            collect_dependency_groups(target, &mut paths);
        }
    }
    if let Some(patches) = root.get("patch").and_then(toml::Value::as_table) {
        for registry in patches.values() {
            collect_dependency_specs(registry, &mut paths);
        }
    }
    if let Some(replacements) = root.get("replace") {
        collect_dependency_specs(replacements, &mut paths);
    }
    paths
}

fn collect_dependency_groups(table: &toml::map::Map<String, toml::Value>, paths: &mut Vec<String>) {
    for name in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(group) = table.get(name) {
            collect_dependency_specs(group, paths);
        }
    }
}

fn collect_dependency_specs(value: &toml::Value, paths: &mut Vec<String>) {
    let Some(specs) = value.as_table() else {
        return;
    };
    for spec in specs.values() {
        if let Some(path) = spec
            .as_table()
            .and_then(|table| table.get("path"))
            .and_then(toml::Value::as_str)
        {
            paths.push(path.to_string());
        }
    }
}

fn require_regular_file(path: &Utf8Path, label: &str) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(()),
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let target = std::fs::metadata(path).map_err(|error| {
                isolation_error(format!("cannot resolve {label} symlink {path}: {error}"))
            })?;
            if target.is_file() {
                Ok(())
            } else {
                Err(isolation_error(format!(
                    "{label} symlink does not resolve to a regular file: {path}"
                )))
            }
        }
        Ok(_) => Err(isolation_error(format!(
            "{label} is not a regular file: {path}"
        ))),
        Err(error) => Err(isolation_error(format!(
            "cannot read {label} {path}: {error}"
        ))),
    }
}

fn capture_outputs(root: &Utf8Path, paths: &[Utf8PathBuf]) -> Result<ProjectMutationJournal> {
    ProjectMutationJournal::capture(root, paths)
}

fn common_ancestor(paths: &[Utf8PathBuf]) -> Result<Utf8PathBuf> {
    let Some(first) = paths.first() else {
        return Err(isolation_error(
            "Cargo staging topology has no source roots",
        ));
    };
    let mut common = first.clone();
    while !paths.iter().all(|path| path.starts_with(&common)) {
        if !common.pop() {
            return Err(isolation_error(
                "Cargo staging inputs do not share an absolute filesystem root",
            ));
        }
    }
    Ok(common)
}

/// Resolves `path` in the spelling Cargo itself reports.
///
/// On Windows, [`std::fs::canonicalize`] returns a verbatim `\\?\C:\…` path while `cargo metadata`
/// reports `C:\…`, and the two never compare equal or strip as prefixes of each other.
/// [`dunce::canonicalize`] keeps the plain form wherever it means the same file.
pub(crate) fn canonical_utf8(path: &Utf8Path) -> Result<Utf8PathBuf> {
    utf8_path(dunce::canonicalize(path)?)
}

fn utf8_path(path: std::path::PathBuf) -> Result<Utf8PathBuf> {
    Utf8PathBuf::from_path_buf(path).map_err(|path| {
        CoreError::PathEncoding(format!("non-UTF-8 Cargo path: {}", path.display()))
    })
}

fn isolation_error(detail: impl Into<String>) -> CoreError {
    CoreError::Filesystem(format!(
        "cannot faithfully isolate this Cargo project: {}",
        detail.into()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_workspace_roots_finds_the_owning_workspace_manifest() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf-8 tempdir");
        // repo/Cargo.toml owns repo/packages/dep; repo/incubator is the selected workspace.
        std::fs::create_dir_all(repo.join("packages/dep")).expect("mkdir");
        std::fs::create_dir_all(repo.join("incubator")).expect("mkdir");
        std::fs::write(
            repo.join("Cargo.toml"),
            indoc! {r#"
                [workspace]
                members = ["packages/dep"]
            "#},
        )
        .expect("write");
        std::fs::write(
            repo.join("packages/dep/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "dep"
                edition.workspace = true
            "#},
        )
        .expect("write");
        std::fs::write(repo.join("incubator/Cargo.toml"), "[workspace]\n").expect("write");

        let mut package_roots = BTreeSet::new();
        package_roots.insert(repo.join("incubator"));
        package_roots.insert(repo.join("packages/dep"));

        let roots = foreign_workspace_roots(&package_roots, &repo.join("incubator"));

        assert_eq!(roots.into_iter().collect::<Vec<_>>(), vec![repo.clone()]);
    }

    #[test]
    fn foreign_workspace_roots_skips_self_rooted_and_in_tree_packages() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf-8 tempdir");
        // standalone/ is its own workspace root; member/ sits under the selected workspace.
        std::fs::create_dir_all(repo.join("standalone")).expect("mkdir");
        std::fs::create_dir_all(repo.join("ws/member")).expect("mkdir");
        std::fs::write(
            repo.join("standalone/Cargo.toml"),
            indoc! {r#"
                [workspace]
                [package]
                name = "standalone"
            "#},
        )
        .expect("write");
        std::fs::write(repo.join("ws/Cargo.toml"), "[workspace]\n").expect("write");
        std::fs::write(
            repo.join("ws/member/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "member"
            "#},
        )
        .expect("write");

        let mut package_roots = BTreeSet::new();
        package_roots.insert(repo.join("ws"));
        package_roots.insert(repo.join("ws/member"));
        package_roots.insert(repo.join("standalone"));

        let roots = foreign_workspace_roots(&package_roots, &repo.join("ws"));

        assert!(roots.is_empty());
    }
    use crate::test_support::canonical_root;
    use color_eyre::eyre;
    use indoc::indoc;
    // Reached only from the fixtures that build a real project for the isolated execution mode.
    #[cfg(unix)]
    use crate::CARGO_ID;
    #[cfg(unix)]
    use indoc::formatdoc;

    fn write(path: &Utf8Path, contents: &str) -> eyre::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, contents)?;
        Ok(())
    }

    // Building, locking, and publishing a real project is only exercised where the isolated
    // execution mode runs, so these fixtures compile with the tests that use them.
    #[cfg(unix)]
    fn package(root: &Utf8Path, name: &str) -> eyre::Result<()> {
        write(
            &root.join("Cargo.toml"),
            &formatdoc! {r#"
                [package]
                name = "{name}"
                version = "0.1.0"
                edition = "2024"
            "#},
        )?;
        write(&root.join("src/lib.rs"), "pub fn value() -> u8 { 1 }\n")
    }

    #[cfg(unix)]
    fn generate_lock(root: &Utf8Path) -> eyre::Result<()> {
        cargo(root, &["generate-lockfile"])
    }

    /// Runs the real Cargo in `root`, offline.
    #[cfg(unix)]
    fn cargo(root: &Utf8Path, arguments: &[&str]) -> eyre::Result<()> {
        let program = std::env::var_os("COOLDOWN_CARGO").unwrap_or_else(|| "cargo".into());
        let output = std::process::Command::new(program)
            .args(arguments)
            .arg("--offline")
            .current_dir(root)
            .output()?;
        if output.status.success() {
            return Ok(());
        }
        Err(eyre::eyre!(
            "cargo {arguments:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
    }

    /// Writes each of `files`, a path below `base` with its contents.
    #[cfg(unix)]
    fn write_all(base: &Utf8Path, files: &[(&str, &str)]) -> eyre::Result<()> {
        for (path, contents) in files {
            write(&base.join(path), contents)?;
        }
        Ok(())
    }

    /// Stages a copy of the locked project at `root`, which Cargo has to resolve as well.
    #[cfg(unix)]
    async fn staged(root: &Utf8Path) -> eyre::Result<CargoMutationStage> {
        let stage = CargoMutationStage::prepare(&Cargo::new(), &project(root), None).await?;
        Cargo::new().staging_metadata(&stage.staged.root).await?;
        Ok(stage)
    }

    /// The manifest of a package that inherits its version from its workspace.
    #[cfg(unix)]
    const SHARED: &str = indoc! {r#"
        [package]
        name = "shared"
        version.workspace = true
        edition = "2024"
    "#};

    #[cfg(unix)]
    fn project(root: &Utf8Path) -> Project {
        Project {
            root: root.to_owned(),
            kind: CARGO_ID,
            manifest: root.join("Cargo.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        }
    }

    /// Makes `root` a Git worktree and resolves the authority its publication anchors in.
    ///
    /// Coordination only grants one where the platform can prove the namespace is private to the
    /// current user, so every test that stages a publication is `#[cfg(unix)]`: off Unix Cargo
    /// selects in-place execution and never reaches this strategy.
    #[cfg(unix)]
    fn recovery_authority(root: &Utf8Path) -> Result<RecoveryAuthority> {
        std::fs::create_dir_all(root.join(".git"))?;
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n")?;
        let coordination = ProjectCoordination::resolve(root)?;
        coordination
            .recovery_authority()
            .cloned()
            .ok_or_else(|| CoreError::System("test project has no recovery authority".to_string()))
    }

    #[test]
    fn temporary_ancestor_overrides_are_rejected() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = canonical_root(&directory)?;
        let scratch = root.join("scratch/trial");
        std::fs::create_dir_all(&scratch)?;
        let cargo_config = root.join(".cargo/config.toml");
        write(
            &cargo_config,
            indoc! {"
                [net]
                offline = true
            "},
        )?;

        let cargo_error = reject_staging_ancestor_overrides(&scratch)
            .err()
            .ok_or_else(|| eyre::eyre!("temporary Cargo configuration was accepted"))?;
        assert!(cargo_error.to_string().contains(cargo_config.as_str()));

        std::fs::remove_file(cargo_config)?;
        let toolchain = root.join("rust-toolchain.toml");
        write(
            &toolchain,
            indoc! {r#"
                [toolchain]
                channel = "stable"
            "#},
        )?;
        let toolchain_error = reject_staging_ancestor_overrides(&scratch)
            .err()
            .ok_or_else(|| eyre::eyre!("temporary Rust toolchain override was accepted"))?;
        assert!(toolchain_error.to_string().contains(toolchain.as_str()));
        Ok(())
    }

    /// The Cargo home's own configuration applies to every Cargo invocation alike, so finding it
    /// above the staging location is no divergence.
    ///
    /// Only the ancestors inside the temporary root are scanned: the machine's temporary directory
    /// may itself sit below a real Cargo home (a `TMPDIR` under `~/.cache` beside `~/.cargo`), which
    /// would otherwise decide the outcome instead of the fixture.
    #[test]
    fn ambient_cargo_home_is_not_a_staging_divergence() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = canonical_root(&directory)?;
        let scratch = root.join("scratch/trial");
        std::fs::create_dir_all(&scratch)?;
        let cargo_home = root.join(".cargo");
        write(
            &cargo_home.join("config.toml"),
            indoc! {"
                [net]
                offline = true
            "},
        )?;
        let ancestors = scratch
            .ancestors()
            .skip(1)
            .take_while(|ancestor| ancestor.starts_with(&root))
            .map(Utf8Path::to_owned)
            .collect::<BTreeSet<_>>();
        assert!(
            ancestors.contains(&root),
            "the fixture root must be scanned"
        );
        for configured in [false, true] {
            let environment = CargoConfigEnvironment {
                cargo_home: Some((cargo_home.clone(), configured)),
            };
            reject_ancestor_overrides(&ancestors, &environment)?;
        }
        Ok(())
    }

    /// A staged copy's configuration stays the captured one only while nothing above its tree
    /// configures Cargo and the Cargo home does not follow the command's directory.
    ///
    /// Only the ancestors inside the temporary root are scanned, as in
    /// `ambient_cargo_home_is_not_a_staging_divergence`.
    #[test]
    fn staged_configuration_is_captured_only_without_outside_sources() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = canonical_root(&directory)?;
        let tree = root.join("scratch/tree");
        std::fs::create_dir_all(&tree)?;
        let ancestors = tree
            .ancestors()
            .skip(1)
            .take_while(|ancestor| ancestor.starts_with(&root))
            .map(Utf8Path::to_owned)
            .collect::<BTreeSet<_>>();
        let home = |cargo_home: Utf8PathBuf, configured| CargoConfigEnvironment {
            cargo_home: Some((cargo_home, configured)),
        };
        let absolute = home(root.join("home"), true);

        // An absolute or default Cargo home, nothing above the tree
        assert!(staged_configuration_captured_in(&ancestors, &absolute));
        assert!(staged_configuration_captured_in(
            &ancestors,
            &home(root.join("home"), false)
        ));

        // A Cargo home relative to the command's directory
        assert!(!staged_configuration_captured_in(
            &ancestors,
            &home(Utf8PathBuf::from("../cargo-home"), true)
        ));

        // Configuration that appeared in the scratch directory after staging
        write(&root.join("scratch/.cargo/config.toml"), "[net]\n")?;
        assert!(!staged_configuration_captured_in(&ancestors, &absolute));
        Ok(())
    }

    #[test]
    fn dependency_path_parser_ignores_unrelated_path_keys() -> eyre::Result<()> {
        let manifest: toml::Value = toml::from_str(indoc! {r#"
        [package]
        name = "app"
        version = "0.1.0"

        [package.metadata]
        path = "not-a-dependency"

        [dependencies]
        direct = { path = "../direct" }

        [target.'cfg(unix)'.build-dependencies]
        build = { path = "../build" }

        [patch.crates-io]
        patched = { path = "../patched" }
    "#})?;

        assert_eq!(
            manifest_dependency_paths(&manifest),
            ["../direct", "../build", "../patched"]
        );
        Ok(())
    }

    #[test]
    fn unsupported_cargo_configuration_inputs_fail_explicitly() -> eyre::Result<()> {
        let config = Utf8Path::new("/project/.cargo/config.toml");
        for (contents, expected) in [
            (r#"include = ["shared.toml"]"#, "uses `include`"),
            (r#"paths = ["../override"]"#, "uses local `paths`"),
            (
                indoc! {r#"
                    [resolver]
                    lockfile-path = "../state/Cargo.lock"
                "#},
                "sets `resolver.lockfile-path`",
            ),
            (
                indoc! {r#"
                    [source.local]
                    local-registry = "registry"
                "#},
                "uses a `local-registry`",
            ),
            (
                indoc! {r#"
                    [registries.private]
                    index = "sparse+file:///srv/index"
                "#},
                "uses a file-backed registry URL",
            ),
        ] {
            let value: toml::Value = toml::from_str(contents)?;
            let error = reject_unsupported_config_inputs(config, &value)
                .err()
                .ok_or_else(|| eyre::eyre!("unsupported Cargo configuration was accepted"))?;
            assert!(
                error.to_string().contains(expected),
                "unexpected diagnostic for {contents:?}: {error}"
            );
        }
        Ok(())
    }

    #[test]
    fn custom_lockfile_config_is_rejected_before_project_use() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = canonical_root(&directory)?.join("workspace");
        write(
            &root.join("Cargo.toml"),
            indoc! {r#"
                [workspace]
                resolver = "3"
            "#},
        )?;
        write(
            &root.join(".cargo/config.toml"),
            indoc! {r#"
                [resolver]
                lockfile-path = "../state/Cargo.lock"
            "#},
        )?;

        let error = reject_custom_lockfile(&root)
            .err()
            .ok_or_else(|| eyre::eyre!("custom lockfile configuration was accepted"))?;
        assert!(error.to_string().contains("resolver.lockfile-path"));
        Ok(())
    }

    #[test]
    fn included_cargo_config_is_rejected_before_project_use() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = canonical_root(&directory)?.join("workspace");
        write(
            &root.join("Cargo.toml"),
            indoc! {r#"
                [workspace]
                resolver = "3"
            "#},
        )?;
        write(
            &root.join(".cargo/config.toml"),
            "include = [\"custom-lock.toml\"]\n",
        )?;
        write(
            &root.join(".cargo/custom-lock.toml"),
            indoc! {r#"
                [resolver]
                lockfile-path = "../state/Cargo.lock"
            "#},
        )?;

        let error = reject_custom_lockfile(&root)
            .err()
            .ok_or_else(|| eyre::eyre!("included Cargo configuration was accepted"))?;
        assert!(error.to_string().contains("uses `include`"));
        Ok(())
    }

    #[test]
    fn file_registry_environment_is_rejected_before_staging() -> eyre::Result<()> {
        let error = reject_unsupported_config_environment([(
            OsString::from("CARGO_REGISTRIES_PRIVATE_INDEX"),
            OsString::from("sparse+file:///srv/registry/index"),
        )])
        .err()
        .ok_or_else(|| eyre::eyre!("file-backed registry environment was accepted"))?;

        assert!(error.to_string().contains("CARGO_REGISTRIES_PRIVATE_INDEX"));
        assert!(error.to_string().contains("file-backed URL"));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn mixed_case_file_registry_environment_is_rejected_on_windows() -> eyre::Result<()> {
        let error = reject_unsupported_config_environment([(
            OsString::from("cargo_registries_private_index"),
            OsString::from("file:///private/index"),
        )])
        .err()
        .ok_or_else(|| eyre::eyre!("mixed-case file-backed registry environment was accepted"))?;

        assert!(error.to_string().contains("file-backed URL"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_registry_environment_fails_closed() -> eyre::Result<()> {
        use std::os::unix::ffi::OsStringExt as _;

        let error = reject_unsupported_config_environment([(
            OsString::from("CARGO_REGISTRIES_PRIVATE_INDEX"),
            OsString::from_vec(vec![b'f', b'i', b'l', b'e', b':', 0xff]),
        )])
        .err()
        .ok_or_else(|| eyre::eyre!("non-UTF-8 registry environment was accepted"))?;

        assert!(error.to_string().contains("not valid UTF-8"));
        Ok(())
    }

    /// A package the workspace excludes is read through a member's path dependency, so its
    /// manifest is a lock input, but only the root's and the members' are the project's own.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_excluded_path_package_is_an_input_but_no_member() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = canonical_root(&directory)?.join("app");
        write(
            &root.join("Cargo.toml"),
            indoc! {r#"
            [workspace]
            members = ["crates/a"]
            exclude = ["vendor/helper"]
            resolver = "3"
        "#},
        )?;
        write(
            &root.join("crates/a/Cargo.toml"),
            indoc! {r#"
            [package]
            name = "a"
            version = "0.1.0"
            edition = "2024"

            [dependencies]
            helper = { path = "../../vendor/helper" }
        "#},
        )?;
        write(&root.join("crates/a/src/lib.rs"), "pub fn a() {}\n")?;
        package(&root.join("vendor/helper"), "helper")?;
        generate_lock(&root)?;

        let inputs = lock_input_manifests(&Cargo::new(), &project(&root)).await?;

        assert!(
            inputs
                .paths
                .contains(&root.join("vendor/helper").join("Cargo.toml")),
            "{inputs:?}"
        );
        assert_eq!(
            inputs.members,
            [
                Utf8PathBuf::from("Cargo.toml"),
                Utf8Path::new("crates").join("a").join("Cargo.toml"),
            ]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dependency_inherits_from_a_workspace_nested_in_the_project() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let base = canonical_root(&directory)?;
        let app = indoc! {r#"
            [workspace]
            exclude = ["nested"]

            [package]
            name = "app"
            version = "0.1.0"
            edition = "2024"

            [dependencies]
            shared = { path = "nested/shared" }
        "#};
        let nested = indoc! {r#"
            [workspace]
            members = ["shared"]

            [workspace.package]
            version = "0.1.0"
        "#};
        let files = [
            ("app/Cargo.toml", app),
            ("app/src/lib.rs", ""),
            ("app/nested/Cargo.toml", nested),
            ("app/nested/shared/Cargo.toml", SHARED),
            ("app/nested/shared/src/lib.rs", ""),
        ];
        write_all(&base, &files)?;
        let root = base.join("app");
        generate_lock(&root)?;

        staged(&root).await?;

        // The lock resolves against the version the nested workspace gives `shared`.
        let inputs = lock_input_manifests(&Cargo::new(), &project(&root)).await?;
        let nested = root.join("nested").join("Cargo.toml");
        assert!(inputs.paths.contains(&nested), "{inputs:?}");
        Ok(())
    }

    /// The dependency names its workspace, which Cargo then takes without a look at the nearer
    /// one that excludes the dependency, and without the paths no dependency uses.
    /// It joins the pointer to the path it was given, links included.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_dependency_names_a_workspace_past_a_nearer_one() -> eyre::Result<()> {
        let up = indoc! {r#"
            [workspace]
            members = ["group/shared"]

            [workspace.package]
            version = "0.1.0"

            [workspace.dependencies]
            absent = { path = "absent" }
            parked = { path = "parked" }
        "#};
        let group = indoc! {r#"
            [workspace]
            exclude = ["shared"]
        "#};
        let shared = indoc! {r#"
            [package]
            name = "shared"
            version.workspace = true
            edition = "2024"
            workspace = "../.."
        "#};
        for directory in ["up", "linked"] {
            let temporary = tempfile::tempdir()?;
            let base = canonical_root(&temporary)?;
            let app = formatdoc! {r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                shared = {{ path = "../{directory}/group/shared" }}
            "#};
            let files = [
                ("app/Cargo.toml", app.as_str()),
                ("app/src/lib.rs", ""),
                ("up/Cargo.toml", up),
                ("up/parked/Cargo.toml", "<<<<<<< ours\n"),
                ("up/group/Cargo.toml", group),
                ("up/group/shared/Cargo.toml", shared),
                ("up/group/shared/src/lib.rs", ""),
            ];
            write_all(&base, &files)?;
            std::os::unix::fs::symlink("up", base.join("linked"))?;
            let root = base.join("app");
            generate_lock(&root)?;

            staged(&root).await?;
        }
        Ok(())
    }

    /// Cargo loads a local patch that the resolve does not use, with what it inherits, and refuses
    /// one without a target.
    /// It resolves the `..` of a path without looking at the directory before it.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unused_patch_is_staged_with_its_target_and_workspace() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let base = canonical_root(&directory)?;
        let app = indoc! {r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2024"

            [patch.crates-io]
            codec = { path = "../absent/../kit/codec" }
        "#};
        let kit = indoc! {r#"
            [workspace]
            members = ["codec"]

            [workspace.package]
            version = "9.0.0"
        "#};
        let codec = indoc! {r#"
            [package]
            name = "codec"
            version.workspace = true
            edition = "2024"
        "#};
        let files = [
            ("app/Cargo.toml", app),
            ("app/src/lib.rs", ""),
            ("kit/Cargo.toml", kit),
            ("kit/codec/Cargo.toml", codec),
            ("kit/codec/src/lib.rs", ""),
        ];
        write_all(&base, &files)?;
        let root = base.join("app");
        generate_lock(&root)?;

        staged(&root).await?;
        Ok(())
    }

    /// An absolute path in a copy names the original, so Cargo has a member twice, and the error
    /// names the way out.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_absolute_path_to_a_member_is_explained() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = canonical_utf8(&utf8_path(directory.path().to_owned())?)?;
        for name in ["app", "itoa"] {
            package(&root.join(name), name)?;
        }
        write(
            &root.join("app/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                itoa = "0.1"
            "#},
        )?;
        let workspace = |itoa: &str| {
            formatdoc! {r#"
                [workspace]
                members = ["app", "itoa"]
                resolver = "3"

                [patch.crates-io]
                itoa = {{ path = "{itoa}" }}
            "#}
        };
        write(&root.join("Cargo.toml"), &workspace("itoa"))?;
        generate_lock(&root)?;
        staged(&root).await?;

        write(
            &root.join("Cargo.toml"),
            &workspace(root.join("itoa").as_str()),
        )?;
        let refused = staged(&root).await.err().map(|error| error.to_string());

        assert!(
            refused.is_some_and(|error| error.contains("use a relative `path` in the project"))
        );
        Ok(())
    }

    /// A patch in a configuration file reaches its package as one in the manifest does, from the
    /// directory that holds `.cargo`, and whether or not the resolve uses it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_patch_in_the_configuration_is_staged() -> eyre::Result<()> {
        let app = indoc! {r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2024"

            [dependencies]
            codec = "9"
        "#};
        let package = |name: &str| {
            formatdoc! {r#"
                [package]
                name = "{name}"
                version = "9.0.0"
                edition = "2024"
            "#}
        };
        let (codec, spare) = (package("codec"), package("spare"));
        let above = indoc! {r#"
            [patch.crates-io]
            codec = { path = "kit/codec" }
        "#};
        let own = indoc! {r#"
            [patch.crates-io]
            spare = { path = "../kit/spare" }
        "#};
        let directory = tempfile::tempdir()?;
        let base = canonical_root(&directory)?;
        let files = [
            (".cargo/config.toml", above),
            ("app/.cargo/config.toml", own),
            ("app/Cargo.toml", app),
            ("app/src/lib.rs", ""),
            ("kit/codec/Cargo.toml", codec.as_str()),
            ("kit/codec/src/lib.rs", ""),
            ("kit/spare/Cargo.toml", spare.as_str()),
            ("kit/spare/src/lib.rs", ""),
        ];
        write_all(&base, &files)?;
        let root = base.join("app");
        generate_lock(&root)?;

        let stage = staged(&root).await?;

        for package in ["codec", "spare"] {
            let copy = stage.staged.root.join("../kit").join(package);
            assert!(copy.join("src/lib.rs").is_file(), "{package}");
        }
        Ok(())
    }

    /// Cargo takes `src/bin/tool.rs` for a binary but not `src/bin/tool`, a link to a directory
    /// with a `main.rs`, and would refuse two binaries of one name.
    /// It skips hidden files, and opens none.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unused_patch_is_staged_without_what_cargo_skips() -> eyre::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir()?;
        let base = canonical_root(&directory)?;
        let app = indoc! {r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2024"

            [patch.crates-io]
            codec = { path = "../codec" }
        "#};
        let codec = indoc! {r#"
            [package]
            name = "codec"
            version = "9.0.0"
            edition = "2024"
        "#};
        let files = [
            ("app/Cargo.toml", app),
            ("app/src/lib.rs", ""),
            ("codec/Cargo.toml", codec),
            ("codec/src/bin/tool.rs", "fn main() {}\n"),
            ("codec/examples/.scratch.rs", ""),
            ("codec/examples/private.rs", ""),
            ("codec/elsewhere/main.rs", "fn main() {}\n"),
        ];
        write_all(&base, &files)?;
        std::os::unix::fs::symlink("../../elsewhere", base.join("codec/src/bin/tool"))?;
        let root = base.join("app");
        generate_lock(&root)?;

        std::fs::set_permissions(
            base.join("codec/examples/private.rs"),
            std::fs::Permissions::from_mode(0o000),
        )?;

        let stage = staged(&root).await?;
        let copy = stage.staged.root.join("../codec");
        assert!(copy.join("src/bin/tool.rs").is_file());
        assert!(!copy.join("examples/.scratch.rs").exists());
        Ok(())
    }

    /// `engine` 1.1.0 turns on the `simd` feature of `codec`, an optional dependency that the lock,
    /// written before that release, does not hold.
    /// It inherits its version, whether or not `codec` inherits anything.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_trial_activates_an_inherited_optional_path_dependency() -> eyre::Result<()> {
        let app = indoc! {r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2024"

            [dependencies]
            codec = { path = "../kit/codec" }
            engine = "1"

            [patch.crates-io]
            codec = { path = "../kit/codec" }
        "#};
        let config = indoc! {r#"
            [source.crates-io]
            replace-with = "vendored"

            [source.vendored]
            directory = "vendor"
        "#};
        let kit = indoc! {r#"
            [workspace]
            members = ["codec", "simd"]

            [workspace.package]
            version = "0.1.0"

            [workspace.dependencies]
            simd = { path = "simd" }
        "#};
        let simd = indoc! {r#"
            [package]
            name = "simd"
            version.workspace = true
            edition = "2024"
        "#};
        let engine = indoc! {r#"
            [package]
            name = "engine"
            version = "1.0.0"
            edition = "2024"
        "#};
        let newer_engine = indoc! {r#"
            [package]
            name = "engine"
            version = "1.1.0"
            edition = "2024"

            [dependencies]
            codec = { version = "1", features = ["simd"] }
        "#};
        let checksum = r#"{"files":{},"package":null}"#;
        for simd_source in ["workspace = true", r#"path = "../simd""#] {
            let directory = tempfile::tempdir()?;
            let base = canonical_root(&directory)?;
            let codec = formatdoc! {r#"
            [package]
            name = "codec"
            version = "1.0.0"
            edition = "2024"

            [dependencies]
            simd = {{ {simd_source}, optional = true }}
        "#};
            let files = [
                ("app/Cargo.toml", app),
                ("app/src/lib.rs", ""),
                ("app/.cargo/config.toml", config),
                ("app/vendor/engine-1.0.0/Cargo.toml", engine),
                ("app/vendor/engine-1.0.0/src/lib.rs", ""),
                ("app/vendor/engine-1.0.0/.cargo-checksum.json", checksum),
                ("kit/Cargo.toml", kit),
                ("kit/codec/Cargo.toml", codec.as_str()),
                ("kit/codec/src/lib.rs", ""),
                ("kit/simd/Cargo.toml", simd),
                ("kit/simd/src/lib.rs", ""),
            ];
            write_all(&base, &files)?;
            let root = base.join("app");
            generate_lock(&root)?;
            // `engine` 1.1.0 is released after the lock was written.
            let release = [
                ("app/vendor/engine-1.1.0/Cargo.toml", newer_engine),
                ("app/vendor/engine-1.1.0/src/lib.rs", ""),
                ("app/vendor/engine-1.1.0/.cargo-checksum.json", checksum),
            ];
            write_all(&base, &release)?;
            let stage = staged(&root).await?;
            let lock = stage.staged.root.join("Cargo.lock");
            assert!(!std::fs::read_to_string(&lock)?.contains("simd"));

            cargo(&stage.staged.root, &["update", "engine"])?;

            // The copy resolves with `simd`, which no package of the lock it was staged from used.
            Cargo::new().staging_metadata(&stage.staged.root).await?;
            assert!(std::fs::read_to_string(&lock)?.contains("simd"));
        }
        Ok(())
    }

    /// Cargo parses `mid` on its way from `shared` to the workspace above both, where `mid` has
    /// an example for its only target and needs its build script for `links`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_package_below_the_workspace_root_keeps_its_build_script() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let base = canonical_root(&directory)?;
        let app = indoc! {r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2024"

            [dependencies]
            shared = { path = "../up/mid/shared" }
        "#};
        let up = indoc! {r#"
            [package]
            name = "up"
            version = "0.1.0"
            edition = "2024"

            [workspace]
            members = ["mid", "mid/shared"]

            [workspace.package]
            version = "0.1.0"

            [workspace.dependencies]
            mid = { path = "mid" }
        "#};
        let mid = indoc! {r#"
            [package]
            name = "mid"
            version = "0.1.0"
            edition = "2024"
            links = "mid"
        "#};
        let files = [
            ("app/Cargo.toml", app),
            ("app/src/lib.rs", ""),
            ("up/Cargo.toml", up),
            ("up/src/lib.rs", ""),
            ("up/mid/Cargo.toml", mid),
            ("up/mid/build.rs", "fn main() {}\n"),
            ("up/mid/examples/demo.rs", "fn main() {}\n"),
            ("up/mid/shared/Cargo.toml", SHARED),
            ("up/mid/shared/src/lib.rs", ""),
        ];
        write_all(&base, &files)?;
        let root = base.join("app");
        generate_lock(&root)?;

        staged(&root).await?;
        Ok(())
    }

    /// The project is a workspace itself, and its dependency inherits nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unrelated_workspace_above_the_project_is_not_staged() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let base = canonical_root(&directory)?;
        let app = indoc! {r#"
            [workspace]
            exclude = ["plain"]

            [package]
            name = "app"
            version = "0.1.0"
            edition = "2024"

            [dependencies]
            plain = { path = "plain" }
        "#};
        let plain = indoc! {r#"
            [package]
            name = "plain"
            version = "0.1.0"
            edition = "2024"
        "#};
        let files = [
            ("Cargo.toml", "[workspace]\n"),
            ("app/Cargo.toml", app),
            ("app/src/lib.rs", ""),
            ("app/plain/Cargo.toml", plain),
            ("app/plain/src/lib.rs", ""),
        ];
        write_all(&base, &files)?;
        let root = base.join("app");
        generate_lock(&root)?;

        let stage = staged(&root).await?;
        assert!(!stage.staged.root.join("../Cargo.toml").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sibling_path_dependency_keeps_its_relative_topology() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let base = canonical_root(&directory)?;
        let root = base.join("app");
        let shared = base.join("shared");
        package(&shared, "shared")?;
        write(
            &root.join("Cargo.toml"),
            indoc! {r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2024"

            [dependencies]
            shared = { path = "../shared" }
        "#},
        )?;
        write(&root.join("src/lib.rs"), "pub fn app() {}\n")?;
        generate_lock(&root)?;

        let stage = CargoMutationStage::prepare(
            &Cargo::new(),
            &project(&root),
            Some(recovery_authority(&root)?),
        )
        .await?;

        assert!(stage.staged.root.join("../shared/Cargo.toml").exists());
        Cargo::new().staging_metadata(&stage.staged.root).await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn vendored_source_is_available_to_the_isolated_resolver() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = canonical_root(&directory)?.join("app");
        write(
            &root.join("Cargo.toml"),
            indoc! {r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2024"

            [dependencies]
            vendored = "1.0.0"
        "#},
        )?;
        write(&root.join("src/lib.rs"), "pub fn app() {}\n")?;
        write(
            &root.join(".cargo/config.toml"),
            indoc! {r#"
            [source.crates-io]
            replace-with = "vendored-source"

            [source.vendored-source]
            directory = "vendor"
        "#},
        )?;
        let vendor = root.join("vendor/vendored-1.0.0");
        write(
            &vendor.join("Cargo.toml"),
            indoc! {r#"
            [package]
            name = "vendored"
            version = "1.0.0"
            edition = "2024"
        "#},
        )?;
        write(&vendor.join("src/lib.rs"), "pub fn vendored() {}\n")?;
        write(
            &vendor.join(".cargo-checksum.json"),
            r#"{"files":{},"package":null}"#,
        )?;
        generate_lock(&root)?;

        let stage = CargoMutationStage::prepare(
            &Cargo::new(),
            &project(&root),
            Some(recovery_authority(&root)?),
        )
        .await?;

        assert!(
            stage
                .staged
                .root
                .join("vendor/vendored-1.0.0/Cargo.toml")
                .exists()
        );
        Cargo::new().staging_metadata(&stage.staged.root).await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_workspace_member_is_rejected_as_a_writable_output() -> eyre::Result<()> {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir()?;
        let base = canonical_root(&directory)?;
        let root = base.join("workspace");
        let member = base.join("member");
        package(&member, "member")?;
        write(
            &root.join("Cargo.toml"),
            indoc! {r#"
            [workspace]
            members = ["linked"]
            resolver = "3"
        "#},
        )?;
        symlink("../member", root.join("linked"))?;
        generate_lock(&root)?;

        let result = CargoMutationStage::prepare(
            &Cargo::new(),
            &project(&root),
            Some(recovery_authority(&root)?),
        )
        .await;

        let Err(error) = result else {
            eyre::bail!("symlinked writable workspace member unexpectedly entered a trial");
        };
        assert!(
            error
                .to_string()
                .contains("symlinked writable project paths are unsupported")
        );
        assert!(member.join("Cargo.toml").is_file());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn changed_cargo_config_invalidates_the_accepted_state() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = canonical_root(&directory)?.join("app");
        package(&root, "app")?;
        write(
            &root.join(".cargo/config.toml"),
            indoc! {"
                [net]
                offline = true
            "},
        )?;
        generate_lock(&root)?;
        let stage = CargoMutationStage::prepare(
            &Cargo::new(),
            &project(&root),
            Some(recovery_authority(&root)?),
        )
        .await?;
        let source_lock = std::fs::read_to_string(root.join("Cargo.lock"))?;
        std::fs::write(stage.staged.root.join("Cargo.lock"), "accepted lock\n")?;
        let accepted = stage.accepted_state()?;

        write(
            &root.join(".cargo/config.toml"),
            indoc! {"
                [net]
                offline = false
            "},
        )?;

        std::assert_matches!(
            stage.publish(&accepted).await,
            Err(CoreError::LockConflict(_))
        );
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.lock"))?,
            source_lock
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn newly_added_cargo_config_invalidates_publication() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = canonical_root(&directory)?.join("app");
        package(&root, "app")?;
        generate_lock(&root)?;
        let stage = CargoMutationStage::prepare(
            &Cargo::new(),
            &project(&root),
            Some(recovery_authority(&root)?),
        )
        .await?;
        let source_lock = std::fs::read_to_string(root.join("Cargo.lock"))?;
        std::fs::write(stage.staged.root.join("Cargo.lock"), "accepted lock\n")?;
        let accepted = stage.accepted_state()?;

        write(
            &root.join(".cargo/config.toml"),
            indoc! {"
                [net]
                offline = true
            "},
        )?;

        std::assert_matches!(
            stage.publish(&accepted).await,
            Err(CoreError::LockConflict(_))
        );
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.lock"))?,
            source_lock
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn changed_git_namespace_invalidates_publication() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = canonical_root(&directory)?.join("app");
        package(&root, "app")?;
        generate_lock(&root)?;
        let stage = CargoMutationStage::prepare(
            &Cargo::new(),
            &project(&root),
            Some(recovery_authority(&root)?),
        )
        .await?;
        let source_lock = std::fs::read_to_string(root.join("Cargo.lock"))?;
        std::fs::write(stage.staged.root.join("Cargo.lock"), "accepted lock\n")?;
        let accepted = stage.accepted_state()?;
        std::fs::rename(root.join(".git"), root.join(".git.previous"))?;
        std::fs::create_dir_all(root.join(".git"))?;
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n")?;

        std::assert_matches!(
            stage.publish(&accepted).await,
            Err(CoreError::LockConflict(_))
        );
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.lock"))?,
            source_lock
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn non_git_project_cannot_publish_recoverable_state() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = canonical_root(&directory)?.join("app");
        package(&root, "app")?;
        generate_lock(&root)?;
        let source_lock = std::fs::read_to_string(root.join("Cargo.lock"))?;
        let stage = CargoMutationStage::prepare(&Cargo::new(), &project(&root), None).await?;
        std::fs::write(stage.staged.root.join("Cargo.lock"), "accepted lock\n")?;
        let accepted = stage.accepted_state()?;

        let error = stage
            .publish(&accepted)
            .await
            .err()
            .ok_or_else(|| eyre::eyre!("non-Git publication unexpectedly succeeded"))?;

        std::assert_matches!(error, CoreError::LockUnreadable(_));
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.lock"))?,
            source_lock
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn newly_globbed_workspace_member_invalidates_publication() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = canonical_root(&directory)?.join("workspace");
        write(
            &root.join("Cargo.toml"),
            indoc! {r#"
            [workspace]
            members = ["crates/*"]
            resolver = "3"
        "#},
        )?;
        package(&root.join("crates/first"), "first")?;
        generate_lock(&root)?;
        let stage = CargoMutationStage::prepare(
            &Cargo::new(),
            &project(&root),
            Some(recovery_authority(&root)?),
        )
        .await?;
        let source_lock = std::fs::read_to_string(root.join("Cargo.lock"))?;
        let accepted = stage.accepted_state()?;

        package(&root.join("crates/new"), "new")?;

        std::assert_matches!(
            stage.publish(&accepted).await,
            Err(CoreError::LockConflict(_))
        );
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.lock"))?,
            source_lock
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_cargo_config_fails_with_an_isolation_diagnostic() -> eyre::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir()?;
        let root = canonical_root(&directory)?.join("app");
        package(&root, "app")?;
        let config = root.join(".cargo/config.toml");
        write(
            &config,
            indoc! {"
                [net]
                offline = true
            "},
        )?;
        generate_lock(&root)?;
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o000))?;

        let result = CargoMutationStage::prepare(
            &Cargo::new(),
            &project(&root),
            Some(recovery_authority(&root)?),
        )
        .await;
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600))?;
        let error = result
            .err()
            .ok_or_else(|| eyre::eyre!("unreadable Cargo configuration was accepted"))?;

        assert!(
            error
                .to_string()
                .contains("cannot faithfully isolate this Cargo project")
        );
        Ok(())
    }
}
