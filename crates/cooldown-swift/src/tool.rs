//! The Swift Package Manager [`Tool`](cooldown_core::Tool):
//! detection by `Package.resolved`, the resolved graph from
//! that pin file, and GitHub Releases publish times.
//! The core owns the verdict; `swift` is driven to apply and to prove the pins current.

use crate::lock;
use crate::registry::{GITHUB, GitHubReleases};
use crate::version;
use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_adapter_util::{
    Driver, RegistryVersionClassifier, build_registry_releases, canonical_path, outside_project,
    skipped_on_apply_error,
};
use cooldown_core::{
    ApplyAttempt, ApplyObserver, ApplyReport, CandidateScope, Capabilities, Change, CoreError,
    DepScope, Dependency, FetchContext, LockStatus, LockVerifyReport, NativePolicyLayer, PackageId,
    PackageRegistry, Plan, PreparedMutation, Project, ProjectMarker, ProjectMutationJournal,
    ProjectMutationState, RawRelease, Release, ReleaseFetcher, ReleaseOrder, ReleaseQuality,
    ResolveInputs, Result, SkipReason, Skipped, ToolId, ToolRead, ToolWrite, UpdateKind,
    VerifyReport, Version, failure_detail, redact,
};
use cooldown_registry::SharedHttp;
use std::collections::{HashMap, HashSet};

/// The [`ToolId`] for the Swift Package Manager adapter (`"swift"`).
pub const SWIFT_ID: ToolId = ToolId("swift");

/// The Swift Package Manager implementation of the [`Tool`](cooldown_core::Tool) port.
pub struct SwiftTool {
    registry: GitHubReleases,
    swift: Driver,
    /// The roots of the preview copies.
    previews: parking_lot::Mutex<HashSet<Utf8PathBuf>>,
}

impl SwiftTool {
    /// Creates the adapter from a configured [`GitHubReleases`] client.
    #[must_use]
    pub fn new(registry: GitHubReleases) -> Self {
        SwiftTool {
            registry,
            swift: Driver::new("swift"),
            previews: parking_lot::Mutex::default(),
        }
    }

    /// Creates the adapter from a shared HTTP client, building the [`GitHubReleases`] client.
    #[must_use]
    pub fn from_http(http: SharedHttp) -> Self {
        let token = std::env::var("GITHUB_TOKEN")
            .ok()
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty());
        SwiftTool::new(GitHubReleases::new(http, token))
    }
}

fn classify_quality(v: &str) -> ReleaseQuality {
    if version::is_prerelease(v) {
        ReleaseQuality::Prerelease
    } else {
        ReleaseQuality::Stable
    }
}

fn build_releases(current: &str, raw: Vec<RawRelease>) -> Vec<Release> {
    build_registry_releases(
        current,
        raw,
        RegistryVersionClassifier {
            is_valid: |value| version::parse(value).is_some(),
            compare: version::compare,
            major_key: version::major_key,
            major_number: version::major_number,
            classify_kind: version::classify_kind,
            classify_quality,
        },
    )
}

#[async_trait]
impl ToolRead for SwiftTool {
    fn version_command(&self) -> Option<cooldown_core::trace::ToolVersionCommand> {
        Some(cooldown_core::trace::ToolVersionCommand {
            program: self.swift.program().to_string(),
            arguments: vec!["--version".into()],
        })
    }

    fn evidence(&self, project: &Project) -> Result<cooldown_core::trace::Evidence> {
        use cooldown_core::trace::GraphCoverage;
        let mut evidence = cooldown_adapter_util::evidence::native(
            project,
            "Package.resolved",
            GraphCoverage::Inventory {
                reason: "Package.resolved records pins without dependency edges".into(),
            },
            &[],
            &[
                ".swiftpm/configuration/registries.json",
                ".swiftpm/configuration/mirrors.json",
            ],
        );
        cooldown_adapter_util::evidence::environment(
            &mut evidence,
            &["SWIFT_EXEC", "DEVELOPER_DIR", "SDKROOT"],
        );
        Ok(evidence)
    }

    fn id(&self) -> ToolId {
        SWIFT_ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            has_pseudo: false,
            has_incompatible: false,
            has_dist_tags: false,
            can_sync: true,
            artifact_granular: false,
            advisory_ecosystem: Some("SwiftURL"),
            honors_generated_members: false,
        }
    }

    fn project_marker(&self) -> cooldown_core::ProjectMarker {
        ProjectMarker {
            marker: "Package.resolved",
            manifest: "Package.swift",
            alternate_manifests: &[],
            workspace_root: false,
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

    /// `check` refuses a `Package.resolved` with a pin that cooldown does not evaluate.
    async fn unjudged(&self, _project: &Project) -> Result<Vec<cooldown_core::UnjudgedPackage>> {
        Ok(Vec::new())
    }

    async fn dependencies(&self, project: &Project, scope: DepScope) -> Result<Vec<Dependency>> {
        // Package.resolved is the resolved graph and does not mark which pins are direct, so cross-
        // reference the manifest: a pin declared via `.package(url: …)` in Package.swift is direct,
        // the rest are transitive. If the manifest is absent or names no GitHub deps, fall back to
        // treating every pin as direct (the resolved graph is all we have). The direct/transitive
        // split lets `--major` rewrite direct deps across a major while leaving transitives capped.
        let content = std::fs::read_to_string(project.root.join("Package.resolved"))?;
        let direct = std::fs::read_to_string(project.root.join("Package.swift"))
            .ok()
            .map(|manifest| lock::direct_repos(&manifest))
            .filter(|repos| !repos.is_empty());
        let mut deps = Vec::new();
        for pin in lock::parse_resolved(&content)? {
            let lock::GithubPin { repo, version, .. } = pin;
            let is_direct = direct
                .as_ref()
                .is_none_or(|repos| repos.contains(&repo.to_lowercase()));
            if scope == DepScope::Direct && !is_direct {
                continue;
            }
            // OSV's `SwiftURL` ecosystem names packages by repository URL, and the resolved
            // pin's identity *is* its GitHub URL — origin provable by construction. The OSV
            // query API is case-sensitive and its SwiftURL entries use the lowercase URL, so
            // the query must lowercase (GitHub URLs are case-insensitive, so this loses
            // nothing); the response side additionally matches case-insensitively (see the
            // `SwiftURL` comparison in the OSV source) for documents that keep the display
            // casing.
            let advisory_identity = Some(format!("github.com/{repo}").to_ascii_lowercase());
            deps.push(Dependency {
                package: PackageId::new(SWIFT_ID, repo, Some(GITHUB.to_string())),
                advisory_identity,
                current_quality: classify_quality(&version),
                current: Version::new(version),
                direct: is_direct,
                artifacts: Vec::new(),
                graph_floor: None,
                graph_ceiling: None,
                declared_bound: None,
                members: Vec::new(),
                pinned: false,
                hold_edges: Vec::new(),
            });
        }
        Ok(deps)
    }

    async fn native_policy(&self, _project: &Project) -> Result<Option<NativePolicyLayer>> {
        Ok(None)
    }

    /// The Swift package manager proves its pins with `resolve --force-resolved-versions`, which
    /// fails rather than update a `Package.resolved` the manifest outgrew, run on the project in
    /// place with its checkouts, caches, fingerprints and temporary files in a scratch directory,
    /// so the project is never written.
    async fn verify_lock_current(&self, project: &Project) -> Result<LockVerifyReport> {
        let unknown = |reason: String| LockVerifyReport {
            status: LockStatus::Unknown,
            detail: format!("Package.resolved currency cannot be verified: {reason}"),
        };
        let root = canonical_path(&project.root)?;
        let lock_path = root.join("Package.resolved");
        let lock = std::fs::read(&lock_path)
            .map_err(|err| CoreError::LockUnreadable(format!("{lock_path}: {err}")))?;
        if let Some(reason) = unjudgeable(&root, &lock)? {
            return Ok(unknown(reason));
        }
        // The check fetches every pinned repository into a cache of its own, which starts empty.
        if self.registry.offline() {
            return Ok(unknown(
                "Swift checks the pins against their repositories, which `--offline` rules out"
                    .to_owned(),
            ));
        }
        let (_scratch, scratch_path) = match private_scratch(&root)? {
            Ok(scratch) => scratch,
            Err(reason) => return Ok(unknown(reason)),
        };
        let build = scratch_path.join("build");
        let cache = scratch_path.join("cache");
        let security = scratch_path.join("security");
        let module_cache = scratch_path.join("module-cache");
        let package = |command: &[&str]| -> Vec<String> {
            let paths = [
                "package",
                "--scratch-path",
                build.as_str(),
                "--cache-path",
                cache.as_str(),
                "--security-path",
                security.as_str(),
            ];
            paths
                .iter()
                .chain(command)
                .map(|arg| (*arg).to_owned())
                .collect()
        };
        // These variables outrank the scratch path and move the manifest's compiled modules.
        let env = [
            ("TMPDIR", scratch_path.as_str()),
            ("TMP", scratch_path.as_str()),
            ("TEMP", scratch_path.as_str()),
            ("SWIFTPM_BUILD_DIR", build.as_str()),
            ("SWIFTPM_MODULECACHE_OVERRIDE", module_cache.as_str()),
        ];
        let output = self
            .swift
            .output_with_env(
                &root,
                &package(&["resolve", "--force-resolved-versions"]),
                &env,
            )
            .await?;
        // cooldown evaluates, or waives, the pin file it reads after this, which must be the one
        // Swift judged.
        let judged = |report: LockVerifyReport| {
            if std::fs::read(&lock_path).ok().as_ref() == Some(&lock) {
                report
            } else {
                unknown("Package.resolved changed while Swift checked it".to_owned())
            }
        };
        if output.status.success() {
            // The forced resolve accepts a pin the manifest no longer reaches, which cooldown
            // would still evaluate, so the pins must be exactly what Swift resolved.
            let show = package(&[
                "--disable-automatic-resolution",
                "show-dependencies",
                "--format",
                "json",
            ]);
            if let Some(reason) = unreached_pin(&self.swift, &root, &show, &env, &lock).await? {
                return Ok(unknown(reason));
            }
            return Ok(judged(LockVerifyReport {
                status: LockStatus::Current,
                detail: "Package.resolved is current".to_owned(),
            }));
        }
        let stale = format!("error: an out-of-date resolved file was detected at {lock_path},");
        if output.status.code() == Some(1)
            && String::from_utf8_lossy(&output.stderr)
                .lines()
                .any(|line| line.starts_with(&stale))
        {
            return Ok(judged(LockVerifyReport {
                status: LockStatus::Stale,
                detail: format!(
                    "Package.resolved is stale in {}: Swift refuses it as out of date",
                    project.root
                ),
            }));
        }
        // Any other end, such as a repository out of reach, leaves the pins unjudged.
        Ok(unknown(failure_detail(&output)))
    }
}

/// A fresh scratch directory in a temporary directory outside the package at `root`, with its
/// path, or why the temporary directory cannot hold one.
fn private_scratch(
    root: &Utf8Path,
) -> Result<std::result::Result<(tempfile::TempDir, Utf8PathBuf), String>> {
    let utf8 = |path: std::path::PathBuf| {
        Utf8PathBuf::from_path_buf(path).map_err(|path| {
            CoreError::PathEncoding(format!("{} is not valid UTF-8", path.display()))
        })
    };
    let temp = utf8(std::env::temp_dir())?;
    let Some(temp) = outside_project(root, &temp) else {
        return Ok(Err(format!(
            "the temporary directory {temp} leads into the project"
        )));
    };
    let scratch = tempfile::tempdir_in(&temp)?;
    let path = utf8(scratch.path().to_path_buf())?;
    Ok(Ok((scratch, path)))
}

/// Why Swift's check of the package at `root` could not stand for the pin file `lock` cooldown
/// evaluates, or could write into the package, or `None` when it can.
fn unjudgeable(root: &Utf8Path, lock: &[u8]) -> Result<Option<String>> {
    // Swift checks the pins of the package the nearest `Package.swift` defines, so a pin file
    // without one beside it, such as an Xcode workspace's, is not the one it would judge.
    if !root.join("Package.swift").is_file() {
        return Ok(Some(format!(
            "{root} holds no Package.swift, so Swift would check another package's pins"
        )));
    }
    // cooldown reads the direct dependencies from `Package.swift`, which a version-specific
    // manifest replaces for some Swift releases.
    let versioned_manifest = std::fs::read_dir(root)?
        .filter_map(std::result::Result::ok)
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("Package@swift-")
        });
    if versioned_manifest {
        return Ok(Some(
            "the package has a version-specific manifest, which cooldown does not read".to_owned(),
        ));
    }
    if let Some(pin) = lock::unread_pin(&String::from_utf8_lossy(lock))? {
        return Ok(Some(format!(
            "Package.resolved pins {pin}, which cooldown does not evaluate"
        )));
    }
    // Swift moves a legacy `.swiftpm/config` into `.swiftpm/configuration` as it starts, and
    // creates its shared configuration directories.
    if root.join(".swiftpm").join("config").exists() {
        return Ok(Some(
            "the package keeps a legacy .swiftpm/config, which Swift would migrate in place"
                .to_owned(),
        ));
    }
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| home.as_ref().map(|home| home.join(".config")));
    let shared = [
        config.map(|config| config.join("swiftpm")),
        home.map(|home| home.join(".swiftpm")),
    ];
    for dir in shared.into_iter().flatten() {
        let Ok(dir) = Utf8PathBuf::from_path_buf(dir) else {
            continue;
        };
        if outside_project(root, &dir).is_none() {
            return Ok(Some(format!(
                "Swift keeps its shared configuration in {dir}, which leads into the package"
            )));
        }
    }
    Ok(None)
}

/// A pin of `lock` that the graph Swift prints with `show` in `root` does not reach, or why that
/// graph could not be read, or `None` when every pin is part of it.
async fn unreached_pin(
    swift: &Driver,
    root: &Utf8Path,
    show: &[String],
    env: &[(&str, &str)],
    lock: &[u8],
) -> Result<Option<String>> {
    let graph = swift.output_with_env(root, show, env).await?;
    let resolved = serde_json::from_slice::<serde_json::Value>(&graph.stdout)
        .ok()
        .filter(|_| graph.status.success())
        .map(|tree| resolved_identities(&tree));
    let Some(resolved) = resolved else {
        return Ok(Some(failure_detail(&graph)));
    };
    let pinned = lock::parse_resolved(&String::from_utf8_lossy(lock))?;
    Ok(pinned
        .into_iter()
        .find(|pin| !resolved.contains(&pin.identity))
        .map(|pin| {
            let repo = pin.repo;
            format!("Package.resolved pins {repo}, which the package no longer reaches")
        }))
}

/// The identity of every package below the root of the dependency `tree` that
/// `swift package show-dependencies --format json` prints, whose URLs can be those of mirrors.
fn resolved_identities(tree: &serde_json::Value) -> HashSet<String> {
    let mut identities = HashSet::new();
    let mut pending: Vec<&serde_json::Value> = tree["dependencies"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    while let Some(package) = pending.pop() {
        if let Some(identity) = package["identity"].as_str() {
            identities.insert(identity.to_owned());
        }
        pending.extend(package["dependencies"].as_array().into_iter().flatten());
    }
    identities
}

#[async_trait]
impl ReleaseFetcher for SwiftTool {
    async fn releases(
        &self,
        dep: &Dependency,
        _fetch: &FetchContext<'_>,
        _candidates: CandidateScope,
    ) -> Result<Vec<Release>> {
        let raw = self.registry.releases(&dep.package, &dep.current).await?;
        Ok(build_releases(dep.current.as_str(), raw))
    }

    /// GitHub lists releases by date, so a later page can have any older version.
    async fn full_history(&self, dep: &Dependency) -> Result<Option<Vec<Release>>> {
        let registry = &self.registry;
        let raw = registry.every_release(&dep.package, &dep.current).await?;
        Ok(Some(build_releases(dep.current.as_str(), raw)))
    }

    async fn locked_release(&self, dep: &Dependency, _fetch: &FetchContext<'_>) -> Result<Release> {
        let time = self
            .registry
            .published_at(&dep.package, &dep.current, &[])
            .await?;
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
impl ToolWrite for SwiftTool {
    fn mutation_tool(&self) -> ToolId {
        SWIFT_ID
    }

    fn lock_reporting(&self) -> cooldown_core::LockReporting {
        cooldown_core::LockReporting::Unpaired {
            lock: "Package.resolved",
        }
    }

    // `swift package resolve` fetches the dependency into `.build/`, which `swift build` writes
    // too.
    fn mutation_installs(&self) -> bool {
        true
    }

    fn resolve_inputs(&self) -> ResolveInputs {
        // `swift package` COMPILES `Package.swift` (and any version-specific `Package@swift-N.swift`,
        // plus helper files it imports) to resolve, so the throwaway probe copy must carry `.swift`
        // source — otherwise the manifest can't be built and every candidate is falsely held.
        ResolveInputs {
            source_extensions: &["swift"],
            ..ResolveInputs::DEFAULT
        }
    }

    async fn finish_preview(
        &self,
        _project: &Project,
        copy: &Project,
        _staged: &HashMap<Utf8PathBuf, Utf8PathBuf>,
    ) -> Result<()> {
        self.previews.lock().insert(copy.root.clone());
        Ok(())
    }

    async fn mutation_journal(
        &self,
        project: &Project,
        _plan: &Plan,
    ) -> Result<ProjectMutationJournal> {
        ProjectMutationJournal::capture(&project.root, [Utf8Path::new("Package.resolved")])
    }

    async fn apply(&self, mutation: &PreparedMutation) -> Result<ApplyReport> {
        let (project, plan, journal) = mutation.parts_for(self)?;
        self.apply_from(project, plan, &mut journal.state_for(journal)?)
            .await
    }

    async fn apply_with_observer(
        &self,
        mutation: &PreparedMutation,
        _observer: &dyn ApplyObserver,
    ) -> Result<ApplyAttempt> {
        let (project, plan, journal) = mutation.parts_for(self)?;
        // The apply starts from the prepared state and hands back that state, advanced only by
        // what each `swift package resolve` wrote to `Package.resolved`, never a capture of the
        // disk.
        // A change someone else makes to any other file, or one a failed command leaves, is
        // never taken for cooldown's own, and a rollback refuses to overwrite it.
        // An edit to a file a command writes, made while that command runs, cannot be told apart
        // from the command's write.
        let mut state = journal.state_for(journal)?;
        let report = self.apply_from(project, plan, &mut state).await;
        mutation.finished_attempt(report, &state)
    }

    async fn build(&self, project: &Project) -> Result<VerifyReport> {
        let out = self.swift(project, &["build"]).await?;
        let ok = out.status.success();
        let detail = if ok {
            "swift build succeeded".to_owned()
        } else {
            failure_detail(&out)
        };
        Ok(VerifyReport { ok, detail })
    }
}

impl SwiftTool {
    /// Lands `plan` in `project` from `state`, the prepared journal's state, which it leaves
    /// holding what each `swift package resolve` wrote to `Package.resolved` on every exit.
    async fn apply_from(
        &self,
        project: &Project,
        plan: &Plan,
        state: &mut ProjectMutationState,
    ) -> Result<ApplyReport> {
        let mut report = ApplyReport::default();
        let held = |change: &Change, reason: &str| Skipped {
            change: change.clone(),
            reason: SkipReason::ResolverConflict,
            offending: None,
            detail: Some(reason.to_owned()),
        };
        if let Some(reason) = self.refusal(project, state).await? {
            let changes = plan.changes.iter();
            report.skipped.extend(changes.map(|it| held(it, &reason)));
            return Ok(report);
        }
        let lock = state.file(Utf8Path::new("Package.resolved"));
        let lock = lock.and_then(cooldown_core::ProjectMutationFile::contents);
        let pins = lock::parse_resolved(&String::from_utf8_lossy(lock.unwrap_or_default()))?;
        for change in &plan.changes {
            let Some(pin) = pins.iter().find(|pin| pin.repo == change.package.name) else {
                let reason = "the package no longer reaches it";
                report.skipped.push(held(change, reason));
                continue;
            };
            // Swift pins the package at exactly this version, or fails if Package.swift or another
            // package does not allow it.
            let version = [&pin.identity, "--version", change.to.as_str()];
            match self.resolve(project, state, &version).await? {
                Ok(()) => report.applied.push(change.clone()),
                Err(e) => report.skipped.push(skipped_on_apply_error(change, e)?),
            }
        }
        Ok(report)
    }

    /// Lets Swift load the locked versions of `project`, or returns why no change can land there.
    ///
    /// Swift finds a package by its identity only among those that an earlier resolve has left in
    /// `.build`, which a preview and a fresh clone do not have.
    async fn refusal(
        &self,
        project: &Project,
        state: &mut ProjectMutationState,
    ) -> Result<Option<String>> {
        // Swift takes the package of the nearest `Package.swift` above, which has another lock.
        if !project.root.join("Package.swift").is_file() {
            let reason = "Swift would change another package, since no Package.swift is beside this Package.resolved";
            return Ok(Some(reason.to_owned()));
        }
        match self.resolve(project, state, &[]).await? {
            Ok(()) => Ok(None),
            Err(err) if err.is_local_environment_failure() => Err(err),
            // The message can name a repository with the login in its URL.
            Err(err) => Ok(Some(redact::url_secrets(&err.to_string()))),
        }
    }

    /// Runs `swift package resolve` with `args`. What it wrote to `Package.resolved` is in `state`,
    /// unless it failed.
    async fn resolve(
        &self,
        project: &Project,
        state: &mut ProjectMutationState,
        args: &[&str],
    ) -> Result<Result<()>> {
        let args = [&["package", "resolve"], args].concat();
        let resolve = async {
            let out = self.swift(project, &args).await?;
            if out.status.success() {
                Ok(())
            } else {
                Err(self.swift.failure(&out))
            }
        };
        state
            .run_native(&[Utf8Path::new("Package.resolved")], resolve, Result::is_ok)
            .await
    }

    /// Runs `swift` with `args` in `project`, whose build folder a variable can name.
    ///
    /// A preview has its own, so that it leaves the one of the project alone.
    async fn swift(&self, project: &Project, args: &[&str]) -> Result<std::process::Output> {
        let is_preview = self.previews.lock().contains(&project.root);
        let env = is_preview.then_some(("SWIFTPM_BUILD_DIR", ".build"));
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        let swift = &self.swift;
        swift
            .output_with_env(&project.root, &args, env.as_slice())
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8PathBuf;

    /// A finished apply with the mutation it applied.
    #[cfg(unix)]
    struct Finished {
        mutation: PreparedMutation,
        report: Result<ApplyReport>,
        postimage: ProjectMutationState,
    }

    /// Swift knows `apple/swift-log` by the name of its mirror.
    #[cfg(unix)]
    const STARTING: &str = indoc::indoc! {r#"
        {"pins": [{
          "identity": "log-mirror",
          "location": "https://github.com/apple/swift-log",
          "state": {"version": "1.4.0"}
        }]}
    "#};
    #[cfg(unix)]
    const UPDATED: &str = "the updated pins\n";

    /// The finished attempt of moving `apple/swift-log` to 1.5.0 in a package at `root` whose
    /// `swift` is a script that writes the updated `Package.resolved` and then exits with `status`.
    #[cfg(unix)]
    async fn update_swift_log(root: &Utf8Path, status: u8) -> Result<Finished> {
        std::fs::write(root.join("Package.swift"), "")?;
        std::fs::write(root.join("updated.resolved"), UPDATED)?;
        let script = indoc::formatdoc! {r#"
            #!/bin/sh
            [ "$*" = "package resolve" ] && touch loaded && exit
            [ -f loaded ] && [ "$*" = "package resolve log-mirror --version 1.5.0" ] || exit 1
            cp updated.resolved Package.resolved
            exit {status}
        "#};
        update(root, &script, &["apple/swift-log"]).await
    }

    /// The finished attempt of moving `packages` to 1.5.0 at `root`, where `swift` is `script`.
    #[cfg(unix)]
    async fn update(root: &Utf8Path, script: &str, packages: &[&str]) -> Result<Finished> {
        use std::os::unix::fs::PermissionsExt as _;

        /// An observer that ignores every notification.
        struct Silent;
        impl cooldown_core::ApplyObserver for Silent {}

        std::fs::write(root.join("Package.resolved"), STARTING)?;
        let program = root.join("swift-fake");
        std::fs::write(&program, script)?;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))?;
        let cache = tempfile::tempdir()?;
        let http = SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default())?;
        let tool = SwiftTool {
            swift: Driver::from_program(program.as_str()),
            ..SwiftTool::from_http(http)
        };
        let project = Project::detected(root.to_owned(), SWIFT_ID, root.join("Package.swift"));
        let changes = packages.iter().map(|name| cooldown_core::Change {
            package: PackageId::new(SWIFT_ID, *name, Some(GITHUB.to_string())),
            from: Version::new("1.4.0"),
            to: Version::new("1.5.0"),
            kind: UpdateKind::Minor,
            downgrade: false,
            direct: true,
            members: Vec::new(),
        });
        let plan = Plan {
            changes: changes.collect(),
            ..Plan::default()
        };
        let mutation = PreparedMutation::prepare(&tool, &project, &plan).await?;
        let attempt = tool.apply_with_observer(&mutation, &Silent).await?;
        let cooldown_core::ApplyAttemptOutcome::Finished { report, postimage } =
            attempt.into_outcome_for(&mutation)?
        else {
            return Err(CoreError::System("expected a finished attempt".into()));
        };
        Ok(Finished {
            mutation,
            report,
            postimage: *postimage,
        })
    }

    /// What a successful `swift package resolve` wrote to `Package.resolved` is the apply's own,
    /// so a rollback against the state the apply hands back puts the old pins back.
    #[cfg(unix)]
    #[tokio::test]
    async fn what_swift_package_resolve_wrote_is_owned_by_the_apply() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path())
            .ok_or_else(|| CoreError::PathEncoding("non-UTF-8 temporary directory".into()))?;

        let Finished {
            mutation,
            report,
            postimage,
        } = update_swift_log(root, 0).await?;

        assert_eq!(report?.applied.len(), 1);
        assert_eq!(
            postimage
                .file(Utf8Path::new("Package.resolved"))
                .and_then(cooldown_core::ProjectMutationFile::contents),
            Some(UPDATED.as_bytes())
        );
        mutation.journal().restore_if_unchanged(&postimage)?;
        assert_eq!(
            std::fs::read_to_string(root.join("Package.resolved"))?,
            STARTING
        );
        Ok(())
    }

    /// Swift is asked once for a project that it refuses, and never for a lock without a
    /// `Package.swift` beside it, since it would change the enclosing package.
    #[cfg(unix)]
    #[tokio::test]
    async fn no_change_is_tried_in_a_project_that_swift_cannot_load() -> Result<()> {
        let script = indoc::indoc! {r#"
            #!/bin/sh
            echo "$*" >> calls
            echo "error: cannot fetch https://fern:moss@example.com/log" >&2
            exit 1
        "#};
        for (manifest, calls, reason) in [
            (true, "package resolve\n", "error: cannot fetch https://"),
            (
                false,
                "",
                "no Package.swift is beside this Package.resolved",
            ),
        ] {
            let dir = tempfile::tempdir()?;
            let root = Utf8Path::from_path(dir.path())
                .ok_or_else(|| CoreError::PathEncoding("non-UTF-8 temporary directory".into()))?;
            if manifest {
                std::fs::write(root.join("Package.swift"), "let x =")?;
            }
            std::fs::write(root.join("calls"), "")?;

            let packages = ["apple/swift-log", "apple/swift-nio"];
            let report = update(root, script, &packages).await?.report?;

            assert_eq!(std::fs::read_to_string(root.join("calls"))?, calls);
            assert_eq!(report.applied.len(), 0);
            let details = report.skipped.iter().filter_map(|it| it.detail.as_deref());
            let named = details.filter(|it| it.contains(reason) && !it.contains("moss"));
            assert_eq!(named.count(), 2);
        }
        Ok(())
    }

    /// A failed `swift package resolve` cannot show who changed `Package.resolved` while it ran, so
    /// a change it leaves is a conflict rather than the apply's own, and a rollback keeps it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_change_a_failed_swift_package_resolve_leaves_is_never_adopted() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path())
            .ok_or_else(|| CoreError::PathEncoding("non-UTF-8 temporary directory".into()))?;

        let Finished {
            mutation,
            report,
            postimage,
        } = update_swift_log(root, 1).await?;

        std::assert_matches!(report, Err(CoreError::LockConflict(_)));
        std::assert_matches!(
            mutation.journal().restore_if_unchanged(&postimage),
            Err(CoreError::LockConflict(_))
        );
        assert_eq!(
            std::fs::read_to_string(root.join("Package.resolved"))?,
            UPDATED
        );
        Ok(())
    }

    #[test]
    fn advisory_ecosystem_matches_osv() {
        let cache = tempfile::tempdir().expect("cache");
        let tool = SwiftTool::from_http(
            SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default()).expect("http"),
        );
        assert_eq!(tool.capabilities().advisory_ecosystem, Some("SwiftURL"));
        // The apply fetches into `.build/`, so it takes the environment turn.
        assert!(tool.mutation_installs());
    }

    /// The OSV query API is case-sensitive and `SwiftURL` entries use the lowercase repository
    /// URL: `Package.resolved` casing must be lowered or the query returns nothing at all (the
    /// case-insensitive *response* matching never gets a chance).
    #[tokio::test]
    async fn advisory_identity_lowercases_the_repository_url() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        std::fs::write(
            root.join("Package.resolved"),
            r#"{ "pins": [ { "identity": "swift-nio", "location": "https://github.com/Apple/Swift-NIO.git", "state": { "version": "2.60.0" } } ], "version": 3 }"#,
        )
        .expect("resolved");
        let project = Project {
            root: root.clone(),
            kind: SWIFT_ID,
            manifest: root.join("Package.swift"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let cache = tempfile::tempdir().expect("cache");
        let tool = SwiftTool::from_http(
            SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default()).expect("http"),
        );
        let deps = tool
            .dependencies(&project, DepScope::Direct)
            .await
            .expect("deps");
        assert_eq!(
            deps[0].advisory_identity.as_deref(),
            Some("github.com/apple/swift-nio")
        );
    }

    #[tokio::test]
    async fn dependencies_read_github_pins() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        std::fs::write(
            root.join("Package.resolved"),
            r#"{ "pins": [ { "identity": "swift-log", "location": "https://github.com/apple/swift-log.git", "state": { "version": "1.4.0" } } ], "version": 3 }"#,
        )
        .expect("resolved");
        let project = Project {
            root: root.clone(),
            kind: SWIFT_ID,
            manifest: root.join("Package.swift"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let cache = tempfile::tempdir().expect("cache");
        let tool = SwiftTool::from_http(
            SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default()).expect("http"),
        );

        let deps = tool
            .dependencies(&project, DepScope::Direct)
            .await
            .expect("deps");
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].package.name, "apple/swift-log");
        assert_eq!(deps[0].package.registry.as_deref(), Some(GITHUB));
    }
}
