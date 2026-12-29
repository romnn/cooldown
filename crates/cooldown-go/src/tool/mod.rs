//! The Go [`Tool`](cooldown_core::Tool): a thin adapter shell over Go-specific
//! graph reading, release discovery, and `go`-driven apply/build helpers.

mod apply;
mod conflicts;
mod graph;
mod releases;
#[cfg(test)]
mod tests;

use crate::gocmd::{Go, VersionLister};
use crate::mutation;
use crate::proxy::GoProxy;
use crate::versions::GoVersions;
use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{
    ApplyAttempt, ApplyObserver, ApplyReport, CandidateScope, Capabilities, CoreError, DepScope,
    Dependency, Diagnostic, DiagnosticKind, FetchContext, LockVerifyReport, NativePolicyLayer,
    PackageId, Plan, PreparedMutation, Project, ProjectMarker, ProjectMutationJournal, Release,
    ReleaseFetcher, ReleaseFilter, ResolveInputs, Result, ToolId, ToolRead, ToolWrite, UpdateKind,
    VerifyReport,
};
use cooldown_registry::SharedHttp;
use releases::PathVersions;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use tokio::sync::{Mutex, OnceCell};

/// The [`ToolId`] for the Go adapter.
pub const GO_ID: ToolId = ToolId("go");

// Two majors can be separate dependencies in the same project.
// Keep each module path's gaps together across projects and dry runs.
type UnansweredMajors = parking_lot::Mutex<BTreeMap<String, MajorGaps>>;

#[derive(Default)]
struct MajorGaps {
    paths: BTreeSet<String>,
    /// Go gave no answer about the versions of the module itself.
    unlisted: bool,
    /// The time ran out before every major was asked for.
    out_of_time: bool,
}

/// Go's answers about the modules of one project.
#[derive(Default)]
struct VersionLists {
    modules: GoVersions,
    lister: Option<Arc<VersionLister>>,
    /// The message of a failure, which would repeat for each module.
    failure: Option<String>,
}

/// The Go adapter over the shared HTTP layer.
pub struct GoTool {
    http: SharedHttp,
    /// The proxies Go's own settings name, read on the first lookup (see [`GoTool::proxy`]).
    proxy: OnceCell<GoProxy>,
    go: Go,
    unanswered: UnansweredMajors,
    /// What Go lists for each project root, since the `exclude` and `replace` lines in effect there
    /// decide about it.
    version_lists: Mutex<HashMap<Utf8PathBuf, VersionLists>>,
    /// The workspace file of each module asked about, which no command of cooldown changes.
    workspace_files: parking_lot::Mutex<HashMap<Utf8PathBuf, Option<Utf8PathBuf>>>,
}

impl GoTool {
    /// Creates the adapter over `http`, using a default [`Go`] driver for resolution/apply.
    #[must_use]
    pub fn from_http(http: SharedHttp) -> Self {
        GoTool {
            go: Go::new(http.options().offline),
            http,
            proxy: OnceCell::new(),
            unanswered: UnansweredMajors::default(),
            version_lists: Mutex::new(HashMap::new()),
            workspace_files: parking_lot::Mutex::default(),
        }
    }

    /// The client for the proxies `go` asks.
    ///
    /// `go env` is asked once: the settings are the user's, the same in every project.
    async fn proxy(&self, project: &Project) -> Result<&GoProxy> {
        self.proxy
            .get_or_try_init(|| async {
                let settings = self.go.proxy_settings(&project.root).await?;
                Ok(GoProxy::new(self.http.clone(), settings.clone()))
            })
            .await
    }

    /// The versions that Go lists for `module` in `project`, or `None` without an answer, and the way
    /// to ask for others.
    ///
    /// The first question covers every module of the project, and another one follows only for a
    /// module that a trial brought in.
    async fn listed_versions(
        &self,
        project: &Project,
        module: &str,
    ) -> Result<(Option<Vec<String>>, Arc<VersionLister>)> {
        let mut cache = self.version_lists.lock().await;
        let lists = cache.entry(project.root.clone()).or_default();
        if !lists.modules.contains_key(module) && lists.failure.is_none() {
            let answers = async {
                let lister = self.go.version_lister(&project.root).await?;
                let cache_dir = self.http.cache_dir();
                let answers = lister.versions(&lister.graph, cache_dir).await?;
                Ok::<_, CoreError>((lister, answers))
            };
            match answers.await {
                Ok((lister, answers)) => {
                    lists.lister = Some(Arc::new(lister));
                    // An earlier answer stays, since Go can fail for a module it answered for before.
                    for (path, versions) in answers {
                        lists.modules.entry(path).or_insert(versions);
                    }
                    lists.modules.entry(module.to_owned()).or_default();
                }
                Err(CoreError::LockUnreadable(message)) => lists.failure = Some(message),
                Err(err) => lists.failure = Some(err.to_string()),
            }
        }
        let versions = lists.modules.get(module).cloned();
        versions.zip(lists.lister.clone()).ok_or_else(|| {
            let failure = lists.failure.clone();
            CoreError::LockUnreadable(failure.unwrap_or_default())
        })
    }
}

#[async_trait]
impl ToolRead for GoTool {
    fn version_command(&self) -> Option<cooldown_core::trace::ToolVersionCommand> {
        // The trace driver cannot pin the local toolchain.
        if self.http.options().offline {
            return None;
        }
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

    /// A requirement is a minimum, so only a `replace` pins a version.
    fn pinned_in(&self) -> &'static str {
        "a `replace`"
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

    async fn shared_build(&self, root: &Utf8Path) -> Result<Option<Utf8PathBuf>> {
        if let Some(known) = self.workspace_files.lock().get(root) {
            return Ok(known.clone());
        }
        let file = self.go.workspace_file(root).await?;
        let mut files = self.workspace_files.lock();
        files.insert(root.to_owned(), file.clone());
        Ok(file)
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
        let module = &dep.package.name;
        let (versions, lister) = self.listed_versions(fetch.project, module).await?;
        if self.http.options().offline && versions.is_none() {
            return Err(CoreError::OfflineMiss(format!(
                "Go version list for {module}"
            )));
        }
        let proxy = self.proxy(fetch.project).await?;
        let mut lists = vec![PathVersions {
            path: module.clone(),
            versions,
        }];
        // The other majors of a private module are private too, whether or not `GONOPROXY` names them.
        if candidates == CandidateScope::AllowCrossMajor && !proxy.is_unproxied(module) {
            let majors = releases::other_majors(proxy, module, &self.unanswered).await?;
            let mut listed = lister.versions(&majors, self.http.cache_dir()).await?;
            lists.extend(majors.into_iter().map(|path| {
                let versions = listed.remove(&path).flatten();
                PathVersions { path, versions }
            }));
        }
        releases::releases(proxy, dep, lists, &self.unanswered).await
    }

    fn release_warnings(&self) -> Vec<Diagnostic> {
        let searches = self.unanswered.lock();
        let warning =
            |message| Diagnostic::new(DiagnosticKind::Transient, message).with_tool(GO_ID.as_str());
        // The cache keeps no negative answers, so even a warm cache can have many gaps.
        if self.http.options().offline && !searches.is_empty() {
            return vec![warning(
                "some Go major versions could not be checked with --offline. \
                 Run `cooldown outdated` online to check them"
                    .to_string(),
            )];
        }
        searches
            .iter()
            .map(|(module, gaps)| {
                let mut found = Vec::new();
                if gaps.unlisted {
                    found.push("`go list -m -versions` gave no answer".into());
                }
                if !gaps.paths.is_empty() {
                    let paths: Vec<_> = gaps.paths.iter().map(String::as_str).collect();
                    found.push(format!("could not list versions for {}", paths.join(", ")));
                }
                if gaps.out_of_time {
                    found.push(
                        "ran out of time before every other major version was checked".into(),
                    );
                }
                warning(format!(
                    "{}. Retry when Go can reach its source",
                    found.join(" and ")
                ))
                .with_package(module)
            })
            .collect()
    }

    async fn locked_release(&self, dep: &Dependency, fetch: &FetchContext<'_>) -> Result<Release> {
        graph::locked_release(self.proxy(fetch.project).await?, dep).await
    }

    async fn date_older(
        &self,
        dep: &Dependency,
        releases: &mut [Release],
        wanted: &ReleaseFilter<'_>,
        matured: &ReleaseFilter<'_>,
        fetch: &FetchContext<'_>,
    ) -> Result<bool> {
        let proxy = self.proxy(fetch.project).await?;
        releases::date_older(proxy, dep, releases, wanted, matured).await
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

    async fn check_update(&self, project: &Project) -> Result<()> {
        let go = self.go.project(&project.root).await?;
        // A workspace can supply an import that the tidy after every `go get` will miss.
        // A diff is fine here because the update can repair it.
        if go.workspace().is_some() {
            graph::verify_lock_current(&go).await?;
        }
        Ok(())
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

    async fn external_resolve_roots(&self, project: &Project) -> Result<Vec<Utf8PathBuf>> {
        self.go.beside(&project.root).await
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
