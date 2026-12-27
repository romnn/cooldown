//! The Go [`Tool`](cooldown_core::Tool): a thin adapter shell over Go-specific
//! graph reading, release discovery, and `go`-driven apply/build helpers.

mod apply;
mod conflicts;
mod graph;
mod releases;
#[cfg(test)]
mod tests;

use crate::gocmd::Go;
use crate::mutation;
use crate::proxy::GoProxy;
use async_trait::async_trait;
use camino::Utf8PathBuf;
use cooldown_core::{
    ApplyAttempt, ApplyObserver, ApplyReport, CandidateScope, Capabilities, DepScope, Dependency,
    FetchContext, LockVerifyReport, NativePolicyLayer, PackageId, Plan, PreparedMutation, Project,
    ProjectMarker, ProjectMutationJournal, Release, ReleaseFetcher, ReleaseFilter, ResolveInputs,
    Result, ToolId, ToolRead, ToolWrite, UpdateKind, VerifyReport,
};
use cooldown_registry::SharedHttp;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{Mutex, OnceCell};

/// The [`ToolId`] for the Go adapter.
pub const GO_ID: ToolId = ToolId("go");

/// Go's authoritative available-version lists for one project: module path → the versions Go
/// itself would consider (`go list -m -versions`).
type GoVersions = HashMap<String, Vec<String>>;

/// The Go adapter over the shared HTTP layer.
pub struct GoTool {
    http: SharedHttp,
    /// The proxies Go's own settings name, read on the first lookup (see [`GoTool::proxy`]).
    proxy: OnceCell<GoProxy>,
    go: Go,
    /// Go's authoritative per-module version lists (`go list -m -versions`), cached per project
    /// root, since the `exclude` and `replace` lines in effect there decide what Go lists.
    version_lists: Mutex<HashMap<Utf8PathBuf, Arc<GoVersions>>>,
}

impl GoTool {
    /// Creates the adapter over `http`, using a default [`Go`] driver for resolution/apply.
    #[must_use]
    pub fn from_http(http: SharedHttp) -> Self {
        GoTool {
            http,
            proxy: OnceCell::new(),
            go: Go::new(),
            version_lists: Mutex::new(HashMap::new()),
        }
    }

    /// The client for the proxies `go` asks.
    ///
    /// `go env` is asked once: the settings are the user's, the same in every project.
    async fn proxy(&self, project: &Project) -> Result<&GoProxy> {
        self.proxy
            .get_or_try_init(|| async {
                let settings = self.go.proxy_settings(&project.root).await?;
                Ok(GoProxy::new(self.http.clone(), settings))
            })
            .await
    }

    /// Go's authoritative version list for every module in `project`, fetched once via
    /// `go list -m -versions` and cached. If that probe fails (e.g. an incomplete module context),
    /// returns an empty map so release discovery degrades to the proxy's own `@v/list` rather than
    /// failing the command; the core's no-major guard still prevents major jumps in that case.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Go::project`].
    async fn project_version_lists(&self, project: &Project) -> Result<Arc<GoVersions>> {
        let mut cache = self.version_lists.lock().await;
        if let Some(map) = cache.get(&project.root) {
            return Ok(Arc::clone(map));
        }
        let go = self.go.project(&project.root).await?;
        let map = Arc::new(go.list_versions().await.unwrap_or_default());
        cache.insert(project.root.clone(), Arc::clone(&map));
        Ok(map)
    }
}

#[async_trait]
impl ToolRead for GoTool {
    fn version_command(&self) -> Option<cooldown_core::trace::ToolVersionCommand> {
        Some(cooldown_core::trace::ToolVersionCommand {
            program: self.go.program().to_string(),
            arguments: vec!["version".into()],
        })
    }

    fn evidence(&self, project: &Project) -> Result<cooldown_core::trace::Evidence> {
        use cooldown_core::trace::GraphCoverage;
        let mut evidence = cooldown_adapter_util::evidence::native(project, "go.mod", GraphCoverage::Inventory { reason: "module requirements omit resolved dependency bindings; native go graph output is captured when read".into() }, &["go.sum", "go.work", "go.work.sum"], &[]);
        cooldown_adapter_util::evidence::ancestors(
            &mut evidence,
            &project.root,
            cooldown_core::trace::InputRole::Manifest,
            &["go.work", "go.work.sum"],
        );
        cooldown_adapter_util::evidence::environment(
            &mut evidence,
            &[
                "GOPROXY",
                "GOSUMDB",
                "GOPRIVATE",
                "GONOPROXY",
                "GONOSUMDB",
                "GOTOOLCHAIN",
                "GOFLAGS",
                "GOWORK",
                "GOENV",
                "GOOS",
                "GOARCH",
                "CGO_ENABLED",
            ],
        );
        Ok(evidence)
    }

    fn id(&self) -> ToolId {
        GO_ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            has_pseudo: true,
            has_incompatible: true,
            has_dist_tags: false,
            can_sync: false,
            artifact_granular: false,
            advisory_ecosystem: Some("Go"),
            honors_generated_members: false,
        }
    }

    fn project_marker(&self) -> cooldown_core::ProjectMarker {
        // Go multi-module repos nest independent modules, so every `go.mod` is its own project
        // (not a workspace root).
        ProjectMarker {
            marker: "go.mod",
            manifest: "go.mod",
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
        releases::classify_kind(from, to)
    }

    fn compare_versions(
        &self,
        _package: &PackageId,
        left: &str,
        right: &str,
    ) -> Option<std::cmp::Ordering> {
        Some(crate::semver::compare(left, right))
    }

    fn advisory_version(&self, version: &str) -> String {
        // OSV's `Go` ecosystem records semver without the `v` prefix Go module versions carry
        // ("0.31.0" for the module version "v0.31.0").
        if version.starts_with('v') {
            version.to_string()
        } else {
            format!("v{version}")
        }
    }

    /// `dependencies` lists a module that no proxy serves with an unknown age.
    async fn unjudged(&self, _project: &Project) -> Result<Vec<cooldown_core::UnjudgedPackage>> {
        Ok(Vec::new())
    }

    async fn dependencies(&self, project: &Project, scope: DepScope) -> Result<Vec<Dependency>> {
        let proxy = self.proxy(project).await?;
        let registry_of = |module: &str| proxy.registry_name(module);
        graph::dependencies(&self.go.project(&project.root).await?, registry_of, scope).await
    }

    async fn native_policy(&self, _project: &Project) -> Result<Option<NativePolicyLayer>> {
        Ok(None) // Go has no native cooldown config.
    }

    async fn verify_lock_current(&self, project: &Project) -> Result<LockVerifyReport> {
        graph::verify_lock_current(&self.go.project(&project.root).await?).await
    }
}

#[async_trait]
impl ReleaseFetcher for GoTool {
    async fn releases(
        &self,
        dep: &Dependency,
        fetch: &FetchContext<'_>,
        candidates: CandidateScope,
    ) -> Result<Vec<Release>> {
        let version_lists = self.project_version_lists(fetch.project).await?;
        let go_versions = version_lists.get(&dep.package.name).map(Vec::as_slice);
        releases::releases(
            self.proxy(fetch.project).await?,
            dep,
            candidates,
            go_versions,
        )
        .await
    }

    async fn locked_release(&self, dep: &Dependency, fetch: &FetchContext<'_>) -> Result<Release> {
        graph::locked_release(self.proxy(fetch.project).await?, dep).await
    }

    async fn date_older(
        &self,
        dep: &Dependency,
        releases: &mut [Release],
        wanted: &ReleaseFilter<'_>,
        cutoff: jiff::Timestamp,
        fetch: &FetchContext<'_>,
    ) -> Result<bool> {
        let proxy = self.proxy(fetch.project).await?;
        releases::date_older(proxy, dep, releases, wanted, cutoff).await
    }

    fn releases_are_project_scoped(&self) -> bool {
        // `releases` resolves candidates from `go list -m -versions` run in the asking module's
        // root, so the answer differs per Go module — each `go.mod` is
        // its own project. The cache must key by project, not share across modules.
        true
    }
}

#[async_trait]
impl ToolWrite for GoTool {
    fn mutation_tool(&self) -> ToolId {
        GO_ID
    }

    fn lock_reporting(&self) -> cooldown_core::LockReporting {
        cooldown_core::LockReporting::Unpaired { lock: "go.mod" }
    }

    fn supports_transitive_advance(&self) -> bool {
        // `go get module@version` raises any module in the graph, adding an `// indirect` require
        // when no package imports it directly.
        true
    }

    fn resolve_inputs(&self) -> ResolveInputs {
        // `go get`/`go mod tidy` reads the package import graph from `.go` source to keep `go.mod`
        // requires consistent, so the throwaway copy must include source. Go source is small; the bulk
        // of a repo (build output, modules) is in pruned dirs.
        ResolveInputs {
            source_extensions: &["go"],
            ..ResolveInputs::DEFAULT
        }
    }

    /// What `go` reads beside the module: the directories the build takes other modules from, those
    /// of its workspace among them, and the workspace file with its checksums.
    async fn external_resolve_roots(&self, project: &Project) -> Result<Vec<Utf8PathBuf>> {
        let go = self.go.project(&project.root).await?;
        let beside = go.list_modules().await?.into_iter().filter_map(|module| {
            let is_directory = module.main || module.is_local_replace();
            let directory = module.directory.filter(|_| is_directory)?;
            (directory != project.root).then_some(directory)
        });
        let work = go.workspace().into_iter().flat_map(|file| {
            let checksums = Utf8PathBuf::from(format!("{file}.sum"));
            [file.to_owned(), checksums]
        });
        Ok(beside.chain(work.filter(|file| file.exists())).collect())
    }

    async fn mutation_journal(
        &self,
        project: &Project,
        plan: &Plan,
    ) -> Result<ProjectMutationJournal> {
        let workspace = self.go.workspace_file(&project.root).await?;
        mutation::mutation_journal(&project.root, plan, workspace.as_deref())
    }

    async fn shared_write_files(&self, project: &Project) -> Result<Vec<Utf8PathBuf>> {
        // Sibling modules of one workspace are separate projects that all write its `go.work`.
        Ok(self
            .go
            .workspace_file(&project.root)
            .await?
            .into_iter()
            .collect())
    }

    async fn apply(&self, mutation: &PreparedMutation) -> Result<ApplyReport> {
        let (project, plan, journal) = mutation.parts_for(self)?;
        let mut state = journal.state_for(journal)?;
        apply::apply(&self.go, project, plan, journal, &mut state).await
    }

    async fn apply_with_observer(
        &self,
        mutation: &PreparedMutation,
        _observer: &dyn ApplyObserver,
    ) -> Result<ApplyAttempt> {
        let (project, plan, journal) = mutation.parts_for(self)?;
        // The apply starts from the prepared state and hands back that state, advanced only by its
        // own writes and what `go` wrote to the files each command may write, never a capture of
        // the disk.
        // A change someone else makes to any other file, or one a failed command leaves, is
        // never taken for cooldown's own, and a rollback refuses to overwrite it.
        // An edit to a file a command writes, made while that command runs, cannot be told apart
        // from the command's write.
        let mut state = journal.state_for(journal)?;
        let report = apply::apply(&self.go, project, plan, journal, &mut state).await;
        mutation.finished_attempt(report, &state)
    }

    async fn build(&self, project: &Project) -> Result<VerifyReport> {
        self.go.project(&project.root).await?.build().await
    }
}
