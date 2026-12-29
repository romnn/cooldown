//! Thin wrappers around the project's own `go` binary, used as a resolution/apply engine only —
//! never as the source of cooldown policy.

use crate::gomod::{self, ReplaceJson};
use crate::proxy::ProxySettings;
use crate::versions::{GoVersions, VersionRules};
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_adapter_util::{
    confidential_output, lexically_normal, resolve_program, supervised_output,
};
use cooldown_core::{CoreError, ToolTermination, VerifyReport, failure_detail};
use futures::future::try_join_all;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use tokio::process::Command;
use tokio::sync::OnceCell;

/// A resolved module from `go list -m -json all`.
#[derive(Debug, Clone)]
pub struct GoModule {
    /// The declared module path.
    pub path: String,
    /// The resolved version, or `None` for the main module or a local-path replace.
    pub version: Option<String>,
    /// Whether this is the main module (the one being built).
    pub main: bool,
    /// The effective path if a `replace` directive applies.
    pub replace_path: Option<String>,
    /// The effective version if a `replace` directive applies; `None` for a local-path replace.
    pub replace_version: Option<String>,
}

impl GoModule {
    /// The module path actually resolved (after `replace`).
    #[must_use]
    pub fn effective_path(&self) -> &str {
        self.replace_path.as_deref().unwrap_or(&self.path)
    }
    /// The version actually resolved (after `replace`). `None` for a local-path replace.
    #[must_use]
    pub fn effective_version(&self) -> Option<&str> {
        if self.replace_path.is_some() {
            self.replace_version.as_deref()
        } else {
            self.version.as_deref()
        }
    }
    /// A local filesystem `replace` (no upstream version to gate).
    #[must_use]
    pub fn is_local_replace(&self) -> bool {
        self.replace_path.is_some() && self.replace_version.is_none()
    }
}

/// A `go.work` file, as `go work edit -json` prints it.
#[derive(serde::Deserialize)]
struct WorkJson {
    #[serde(rename = "Use")]
    uses: Option<Vec<UseJson>>,
    #[serde(rename = "Replace")]
    replaces: Option<Vec<ReplaceJson>>,
}

/// The workspace that lists a module.
struct Workspace {
    file: Utf8PathBuf,
    /// The directory of the module, as the file names it.
    own: Utf8PathBuf,
    /// The directories of its other modules, as the file names them.
    siblings: Vec<Utf8PathBuf>,
    /// Workspace rules take precedence over replacements in member modules.
    replacements: Vec<ReplaceJson>,
}

#[derive(serde::Deserialize)]
struct UseJson {
    /// The module's directory, absolute or relative to the file.
    #[serde(rename = "DiskPath")]
    disk_path: Utf8PathBuf,
}

#[derive(serde::Deserialize)]
struct ModuleJson {
    #[serde(rename = "Path")]
    path: String,
    #[serde(rename = "Version")]
    version: Option<String>,
    #[serde(rename = "Main")]
    main: Option<bool>,
    #[serde(rename = "Replace")]
    replace: Option<Box<ModuleJson>>,
    /// Present only under `-versions`: the module's available versions, already filtered by Go's
    /// own selection rules (ancient pre-module and `+incompatible` tags omitted for module-aware
    /// modules).
    #[serde(rename = "Versions")]
    versions: Option<Vec<String>>,
    // With `-e`, a failed lookup and a successful empty list both omit `Versions`.
    #[serde(rename = "Error")]
    error: Option<serde::de::IgnoredAny>,
}

/// A throwaway copy of `go.mod`/`go.sum` used to run a read under `-mod=mod` without mutating the
/// real lock. It is created in the project directory — so relative `replace` paths still resolve —
/// and removed on drop. The process id and a per-process sequence keep concurrent probes from
/// colliding on the copy.
///
/// `-modfile` points `go` at the copy, so `go` writes the copy alone.
/// The real files are only ever read here: writing them back would undo an edit saved meanwhile.
struct TempModfile {
    /// The `-modfile` argument value: the copy's file name, relative to the project directory.
    modfile_name: String,
    mod_path: Utf8PathBuf,
    sum_path: Utf8PathBuf,
}

/// Monotonic suffix making each [`TempModfile`] name unique within the process, so concurrent
/// version probes never share a copy (one's cleanup must not delete another's modfile mid-run).
static TEMP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl TempModfile {
    fn create(dir: &Utf8Path) -> Result<Self, CoreError> {
        let sequence = TEMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stem = format!(".cooldown-versions-{}-{sequence}", std::process::id());
        let modfile_name = format!("{stem}.mod");
        let mod_path = dir.join(&modfile_name);
        let sum_path = dir.join(format!("{stem}.sum"));
        let temp = TempModfile {
            modfile_name,
            mod_path,
            sum_path,
        };
        std::fs::copy(dir.join("go.mod"), &temp.mod_path)
            .map_err(|err| CoreError::LockUnreadable(format!("stage go.mod copy: {err}")))?;
        // go.sum may be absent (a module with no checksummed dependencies); seed the copy when it
        // exists so `go` reuses known sums instead of re-fetching every one.
        if let Err(err) = std::fs::copy(dir.join("go.sum"), &temp.sum_path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            return Err(CoreError::LockUnreadable(format!(
                "stage go.sum copy: {err}"
            )));
        }
        Ok(temp)
    }
}

impl Drop for TempModfile {
    fn drop(&mut self) {
        // Best-effort cleanup; a leftover dotfile is harmless and overwritten on the next run.
        let _ = std::fs::remove_file(&self.mod_path);
        let _ = std::fs::remove_file(&self.sum_path);
    }
}

/// The `go` binary (default `go`, overridable via `COOLDOWN_GO`).
///
/// It answers about the user's settings; a [`GoProject`] answers about a module.
#[derive(Clone)]
pub struct Go {
    bin: String,
    offline: bool,
    settings: Arc<OnceCell<Settings>>,
    /// The workspace file of each preview copy, by the root of the copied module.
    copied_workspaces: Arc<parking_lot::Mutex<HashMap<Utf8PathBuf, Option<Utf8PathBuf>>>>,
}

#[derive(serde::Deserialize)]
struct Settings {
    #[serde(flatten)]
    proxy: ProxySettings,
    #[serde(rename = "GOSUMDB")]
    sumdb: String,
}

// Go uses the first field as the verifier and the optional second as its server.
// An explicit file URL keeps cached verification working and prevents direct lookups.
fn offline_sumdb(setting: &str) -> String {
    let key = match setting {
        "off" => return setting.to_owned(),
        "sum.golang.google.cn" => "sum.golang.org",
        _ => setting.split_whitespace().next().unwrap_or_default(),
    };
    format!("{key} file:///nonexistent")
}

/// The `go` commands of one module, in the workspace that lists the module, or in none.
///
/// Left to itself, `go` uses any `go.work` it finds above the module or in `GOWORK`.
/// In a workspace that does not list the module, it answers for the listed ones instead.
pub struct GoProject {
    go: Go,
    root: Utf8PathBuf,
    workspace: Option<Utf8PathBuf>,
}

impl Go {
    pub(crate) fn new(offline: bool) -> Self {
        Go {
            bin: std::env::var("COOLDOWN_GO").unwrap_or_else(|_| "go".to_string()),
            offline,
            settings: Arc::default(),
            copied_workspaces: Arc::default(),
        }
    }

    /// The executable selected for this driver, including any explicit override.
    #[must_use]
    pub fn program(&self) -> &str {
        &self.bin
    }

    /// A driver bound to `bin`, for tests that substitute a scripted `go`.
    /// The scripts are shell scripts, so only Unix tests use it.
    #[cfg(all(test, unix))]
    pub(crate) fn with_program(self, bin: impl Into<String>) -> Self {
        Go {
            bin: bin.into(),
            ..self
        }
    }

    /// The commands of the module at `root`, in its [workspace](Self::workspace_file).
    ///
    /// # Errors
    ///
    /// Returns the errors of [`workspace_file`](Self::workspace_file).
    pub async fn project(&self, root: &Utf8Path) -> Result<GoProject, CoreError> {
        let workspace = self.workspace_file(root).await?;
        Ok(self.project_in(root, workspace.as_deref()))
    }

    /// The commands of the module at `root`, in `workspace` or in none at all (`GOWORK=off`),
    /// whatever `go` would discover on its own.
    ///
    /// A mutation binds its commands to the workspace file its journal captured, so `go` cannot
    /// write a workspace the journal does not cover, such as a `go.work` created above the
    /// project after the capture.
    #[must_use]
    pub(crate) fn project_in(&self, root: &Utf8Path, workspace: Option<&Utf8Path>) -> GoProject {
        GoProject {
            go: self.clone(),
            root: root.to_owned(),
            workspace: workspace.map(ToOwned::to_owned),
        }
    }

    /// The workspace file `go` uses for the module at `root` (`go env GOWORK`), or `None` outside
    /// workspace mode, including when `GOWORK=off` disables it or the file does not list the module.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::ToolSpawn`] if `go` fails to spawn, [`CoreError::Tool`] if it exits
    /// non-zero, for example on a `go.work` it cannot parse, or [`CoreError::Parse`] if it prints
    /// anything but the file's contents.
    pub async fn workspace_file(&self, root: &Utf8Path) -> Result<Option<Utf8PathBuf>, CoreError> {
        let workspace = self.workspace(root).await?;
        Ok(workspace.map(|workspace| workspace.file))
    }

    /// Puts the module copied from `root` to `copy` into the copy of its workspace, or into none if it
    /// is in none.
    ///
    /// `staged` has the place in the copy of what is [`beside`](Self::beside) the module.
    /// Left to itself, `go` would take the file that `GOWORK` names, which is the original, and an
    /// absolute path in the copied file still leads to the original of the module.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`workspace_file`](Self::workspace_file), or those of changing the copy of
    /// the file.
    pub(crate) async fn copy_membership(
        &self,
        root: &Utf8Path,
        copy: &Utf8Path,
        staged: &HashMap<Utf8PathBuf, Utf8PathBuf>,
    ) -> Result<(), CoreError> {
        let workspace = self.workspace(root).await?;
        // A workspace on another Windows drive than the module has no copy.
        let file = workspace.as_ref().and_then(|it| staged.get(&it.file));
        // Go compares directories by name, and it sees its own without the prefix that Windows gives
        // a canonical path.
        let file = file.map(|file| simplified(file));
        if let (Some(workspace), Some(file)) = (&workspace, file)
            && workspace.own.is_absolute()
        {
            let dropped = format!("-dropuse={}", workspace.own);
            let used = format!("-use={}", simplified(copy));
            // `go` reports no error if it cannot write the file, which has the permissions of the
            // original.
            let args = ["work", "edit", "-print", &dropped, &used, file.as_str()];
            let edited = self.project_in(copy, Some(file)).run(&args).await?;
            std::fs::remove_file(file)?;
            std::fs::write(file, edited)?;
        }
        let mut copies = self.copied_workspaces.lock();
        copies.insert(copy.to_owned(), file.map(Utf8Path::to_owned));
        Ok(())
    }

    /// What `go` reads beside the module at `root`: the workspace file and its checksums, the modules
    /// of the workspace, and the directories that `replace` rules name.
    ///
    /// They come from the files that name them, since `go list -m all` may write a `go.work.sum` and
    /// leaves out a directory that only another version of a dependency brings into the build.
    /// One named by an absolute path is left out: a copy of the module reads it in place.
    /// The module itself is among them, since the workspace can name it through a link.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`workspace_file`](Self::workspace_file), or those of reading a
    /// module's `go.mod`.
    pub(crate) async fn beside(&self, root: &Utf8Path) -> Result<Vec<Utf8PathBuf>, CoreError> {
        let mut files = Vec::new();
        let mut directories = BTreeSet::new();
        let mut siblings = Vec::new();
        let workspace = self.workspace(root).await?;
        if let Some(workspace) = &workspace {
            let file = &workspace.file;
            let base = file.parent().unwrap_or(file);
            let replacements = workspace
                .replacements
                .iter()
                .filter_map(|rule| rule.new.directory());
            directories.extend(replacements.filter_map(|named| relative_to(base, named)));
            directories.extend(relative_to(base, &workspace.own));
            siblings.extend(
                workspace
                    .siblings
                    .iter()
                    .filter_map(|named| relative_to(base, named)),
            );
            files = vec![Utf8PathBuf::from(format!("{file}.sum")), file.clone()];
        }
        let modules = std::iter::once(root).chain(siblings.iter().map(Utf8PathBuf::as_path));
        for (module, facts) in self.manifests(modules, workspace.as_ref()).await? {
            let named = facts.replacement_directories();
            directories.extend(named.filter_map(|it| relative_to(module, it)));
        }
        directories.extend(siblings);
        let beside = files.into_iter().chain(directories);
        Ok(beside.filter(|path| path.exists()).collect())
    }

    async fn manifests<'a>(
        &self,
        modules: impl Iterator<Item = &'a Utf8Path>,
        workspace: Option<&Workspace>,
    ) -> Result<Vec<(&'a Utf8Path, gomod::GoModFacts)>, CoreError> {
        try_join_all(modules.map(|module| async move {
            let project = self.project_in(module, workspace.map(|work| work.file.as_path()));
            let json = project.mod_edit_json().await?;
            Ok((module, gomod::from_json(&json)?))
        }))
        .await
    }

    async fn workspace(&self, root: &Utf8Path) -> Result<Option<Workspace>, CoreError> {
        let copied = self.copied_workspaces.lock().get(root).cloned();
        let file = if let Some(copied) = copied {
            copied
        } else {
            let stdout = self.run(root, &["env", "GOWORK"]).await?;
            let file = stdout.trim();
            (!file.is_empty() && file != "off").then(|| Utf8PathBuf::from(file))
        };
        let Some(file) = file else {
            return Ok(None);
        };
        let stdout = self
            .run(root, &["work", "edit", "-json", file.as_str()])
            .await?;
        let work: WorkJson = serde_json::from_str(&stdout)
            .map_err(|err| CoreError::Parse(format!("go work edit -json: {err}")))?;
        let directory = file.parent().unwrap_or(&file);
        let root = std::fs::canonicalize(root)?;
        let named = work.uses.unwrap_or_default().into_iter();
        let named = named.map(|used| used.disk_path);
        let (own, siblings): (Vec<_>, Vec<_>) = named.partition(|named| {
            let used = resolved(directory, named);
            std::fs::canonicalize(used).is_ok_and(|used| used == root)
        });
        Ok(own.into_iter().next().map(|own| Workspace {
            file,
            own,
            siblings,
            replacements: work.replaces.unwrap_or_default(),
        }))
    }

    /// Asks Go for the versions of the modules in the graph of the project at `root`.
    ///
    /// # Errors
    ///
    /// Returns the errors of reading the graph and of [`VersionLister::versions`], and offline also
    /// those of reading the rules that decide which saved answer applies.
    pub(crate) async fn version_lister(
        &self,
        root: &Utf8Path,
        cache_dir: &std::path::Path,
    ) -> Result<VersionLister, CoreError> {
        let workspace = self.workspace(root).await?;
        let project = self.project_in(root, workspace.as_ref().map(|work| work.file.as_path()));
        let facts = project
            .mod_edit_json()
            .await
            .and_then(|json| gomod::from_json(&json));
        let paths = project.version_paths(facts.as_ref().ok()).await?;
        // Read once, since that takes a `go` process for each sibling.
        let rules = async {
            let mut rules = VersionRules::default();
            rules.module(facts?);
            if let Some(workspace) = workspace {
                let base = workspace.file.parent().unwrap_or(&workspace.file);
                let siblings: Vec<_> = workspace
                    .siblings
                    .iter()
                    .map(|dir| resolved(base, dir))
                    .collect();
                for (_, facts) in self
                    .manifests(siblings.iter().map(Utf8PathBuf::as_path), Some(&workspace))
                    .await?
                {
                    rules.module(facts);
                }
                rules.workspace(workspace.replacements);
            }
            Ok::<_, CoreError>((rules, self.proxy_settings(root).await?.clone()))
        }
        .await;
        let rules = match rules {
            Err(err) if self.offline => return Err(err),
            rules => rules.ok(),
        };
        let mut lister = VersionLister {
            project,
            rules,
            graph: GoVersions::new(),
        };
        lister.graph = lister.versions(&paths, cache_dir).await?;
        Ok(lister)
    }

    async fn environment(
        &self,
        dir: &Utf8Path,
        gowork: Option<&str>,
    ) -> Result<Vec<(&'static str, String)>, CoreError> {
        // Neutralize an ambient GOFLAGS for cooldown's own invocations. Repos commonly set
        // `GOFLAGS=-mod=mod` (via .env, a dotenv loaded by their task runner, or `go env -w`),
        // which would turn cooldown's *read* commands (`go list -m`, `go mod graph`) into
        // lock-mutating ones — they would rewrite go.sum just to report what is outdated.
        // A saved editing flag such as `-droprequire` would also make `go mod edit -json` report
        // a `go.mod` that is not on disk.
        // `-mod=readonly` is Go's own default without a `vendor` directory, and leaves go.mod
        // and go.sum untouched.
        // With one, Go would default to `-mod=vendor`, which can neither list the module graph
        // nor look up a version, and fails once a module has moved.
        // The `-modfile` version probe passes `-mod=mod` itself, against a throwaway copy.
        let mut env = vec![("GOFLAGS", "-mod=readonly".to_owned())];
        if self.offline {
            // Even a local settings query can otherwise download a toolchain.
            env.push(("GOTOOLCHAIN", "local".to_owned()));
        }
        if let Some(file) = gowork {
            if self.offline {
                let settings = self.settings(dir, &env).await?;
                // An empty GONOPROXY would inherit GOPRIVATE and allow direct VCS access.
                env.extend([
                    ("GOPROXY", "off".to_owned()),
                    ("GONOPROXY", "none".to_owned()),
                    ("GOSUMDB", offline_sumdb(&settings.sumdb)),
                ]);
            }
            env.push(("GOWORK", file.to_owned()));
        }
        Ok(env)
    }

    pub(crate) async fn proxy_settings(&self, dir: &Utf8Path) -> Result<&ProxySettings, CoreError> {
        let env = self.environment(dir, None).await?;
        Ok(&self.settings(dir, &env).await?.proxy)
    }

    async fn run(&self, dir: &Utf8Path, args: &[&str]) -> Result<String, CoreError> {
        let out = output(self, dir, None, args).await?;
        stdout(&self.bin, &out)
    }

    async fn settings(
        &self,
        dir: &Utf8Path,
        env: &[(&str, String)],
    ) -> Result<&Settings, CoreError> {
        self.settings
            .get_or_try_init(|| async {
                let args = ["env", "-json", "GOPROXY", "GONOPROXY", "GOSUMDB"];
                let mut command = Command::new(resolve_program(&self.bin));
                command
                    .current_dir(dir)
                    .args(args)
                    .envs(env.iter().map(|(key, value)| (key, value)));
                let out = confidential_output(&mut command, &self.bin, || {
                    format!("{} {}", self.bin, args.join(" "))
                })
                .await?;
                if !out.status.success() {
                    return Err(CoreError::Tool {
                        tool: self.bin.clone(),
                        termination: ToolTermination::from_exit_status(out.status),
                        stderr: "go env output withheld because it may contain credentials"
                            .to_owned(),
                    });
                }
                serde_json::from_slice(&out.stdout)
                    .map_err(|_| CoreError::Parse("invalid settings from go env -json".to_owned()))
            })
            .await
    }
}

fn simplified(path: &Utf8Path) -> &Utf8Path {
    Utf8Path::from_path(dunce::simplified(path.as_std_path())).unwrap_or(path)
}

/// The directory that a file in `base` names as `named`.
///
/// `go` drops a `..` with the name before it, even where that name is a link.
fn resolved(base: &Utf8Path, named: &Utf8Path) -> Utf8PathBuf {
    lexically_normal(&base.join(named))
}

/// The directory that a file in `base` names as `named`, or `None` for an absolute path.
fn relative_to(base: &Utf8Path, named: &Utf8Path) -> Option<Utf8PathBuf> {
    named.is_relative().then(|| resolved(base, named))
}

/// Asks Go for the versions of modules in one project, whose `exclude` and `replace` lines have a
/// say in them.
///
/// Go's answers are saved on disk, and an offline run gives the saved ones.
pub(crate) struct VersionLister {
    project: GoProject,
    /// What the answers depend on, or `None` where that is unreadable. No answer is saved then.
    rules: Option<(VersionRules, ProxySettings)>,
    /// The answers about the modules in the graph of the project, which are not asked for again.
    pub(crate) graph: GoVersions,
}

impl VersionLister {
    /// The versions of each module in `paths`, or `None` for one without an answer.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::ToolSpawn`] or [`CoreError::Tool`] if `go list` does not run through,
    /// and [`CoreError::LockUnreadable`] if its output is unreadable.
    pub(crate) async fn versions(
        &self,
        paths: &[String],
        cache_dir: &std::path::Path,
    ) -> Result<GoVersions, CoreError> {
        let key = |path: &str| {
            let (rules, proxy) = self.rules.as_ref()?;
            rules.key(proxy, path).ok()
        };
        let mut lists = GoVersions::new();
        let mut asked = Vec::new();
        for path in paths {
            if let Some(known) = self.graph.get(path) {
                lists.insert(path.clone(), known.clone());
            } else if self.project.go.offline {
                let saved = key(path).and_then(|key| crate::versions::read(cache_dir, &key));
                lists.insert(path.clone(), saved);
            } else {
                asked.push(path.clone());
            }
        }
        for (path, versions) in self.project.list_versions(&asked).await? {
            if let (Some(versions), Some(key)) = (&versions, key(&path)) {
                // A cache failure must leave Go's answer usable for this run.
                let _ = crate::versions::save(cache_dir, &key, versions);
            }
            lists.insert(path, versions);
        }
        Ok(lists)
    }
}

async fn output(
    go: &Go,
    dir: &Utf8Path,
    gowork: Option<&str>,
    args: &[&str],
) -> Result<std::process::Output, CoreError> {
    let bin = go.program();
    tracing::debug!(bin, args = ?args, dir = %dir, "spawn go");
    let started = std::time::Instant::now();
    let mut command = Command::new(resolve_program(bin));
    command
        .current_dir(dir)
        .args(args)
        .envs(go.environment(dir, gowork).await?);
    let result = supervised_output(&mut command, bin, || format!("{bin} {}", args.join(" "))).await;
    tracing::debug!(
        bin,
        args = ?args,
        elapsed_ms = started.elapsed().as_millis(),
        ok = result.is_ok(),
        "go finished"
    );
    result
}

fn stdout(bin: &str, out: &std::process::Output) -> Result<String, CoreError> {
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(CoreError::Tool {
            tool: bin.to_owned(),
            termination: ToolTermination::from_exit_status(out.status),
            stderr: failure_detail(out),
        })
    }
}

impl GoProject {
    /// The module's root directory.
    #[must_use]
    pub fn root(&self) -> &Utf8Path {
        &self.root
    }

    /// The workspace file that lists the module, if one does.
    #[must_use]
    pub fn workspace(&self) -> Option<&Utf8Path> {
        self.workspace.as_deref()
    }

    fn gowork(&self) -> &str {
        self.workspace.as_deref().map_or("off", Utf8Path::as_str)
    }

    async fn output(&self, args: &[&str]) -> Result<std::process::Output, CoreError> {
        output(&self.go, &self.root, Some(self.gowork()), args).await
    }

    async fn run(&self, args: &[&str]) -> Result<String, CoreError> {
        stdout(&self.go.bin, &self.output(args).await?)
    }

    /// The resolved module graph (`go list -m -json all`). The main module is marked `main: true`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::ToolSpawn`] if the `go` command fails to spawn, [`CoreError::Tool`] if
    /// it exits non-zero, or [`CoreError::LockUnreadable`] if its JSON output cannot be parsed.
    pub async fn list_modules(&self) -> Result<Vec<GoModule>, CoreError> {
        let stdout = self.run(&["list", "-m", "-json", "all"]).await?;
        let mut out = Vec::new();
        let de = serde_json::Deserializer::from_str(&stdout);
        for v in de.into_iter::<ModuleJson>() {
            let m = v.map_err(|e| CoreError::LockUnreadable(format!("go list -m -json: {e}")))?;
            let (replace_path, replace_version) = match &m.replace {
                Some(r) => (Some(r.path.clone()), r.version.clone()),
                None => (None, None),
            };
            out.push(GoModule {
                path: m.path,
                version: m.version,
                main: m.main.unwrap_or(false),
                replace_path,
                replace_version,
            });
        }
        Ok(out)
    }

    async fn version_paths(
        &self,
        facts: Option<&gomod::GoModFacts>,
    ) -> Result<Vec<String>, CoreError> {
        // Target the actual dependency module paths, never `all`: `go list -m -versions all` also
        // tries to resolve versions for the local main module (and any local-path replacements),
        // which have no published versions, so the whole command fails. Resolve the dependency
        // paths first, then ask Go for just their versions.
        let modules = self.list_modules().await?;
        let mut paths: Vec<String> = modules
            .iter()
            .filter(|module| !module.main && !module.is_local_replace())
            .map(|module| module.effective_path().to_string())
            .collect();
        if self.workspace.is_some()
            && let Some(facts) = facts
        {
            // The list has another version of what the module requires where a sibling requires a
            // later one, and nothing where one excludes it.
            let unpublished: HashSet<&str> = modules
                .iter()
                .filter(|module| module.main || module.is_local_replace())
                .map(|module| module.path.as_str())
                .collect();
            let required = facts
                .requires
                .iter()
                .filter(|(path, _)| !unpublished.contains(path.as_str()));
            paths.extend(required.filter_map(|(path, required)| {
                match facts.effective_replacement(path, &required.version) {
                    // A directory has no versions.
                    Some(target) => target.version.is_some().then(|| target.path.clone()),
                    None => Some(path.clone()),
                }
            }));
        }
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    /// Go's authoritative available-version list per module (`go list -m -versions`), as a map
    /// from module path to the versions Go itself would consider.
    ///
    /// This is the single source of truth for *which versions exist* — unlike the raw GOPROXY
    /// `@v/list`, it applies Go's own selection rules. A module-aware module (one that adopted a
    /// `go.mod`) never lists its ancient pre-module tags: `k8s.io/client-go` reports only its
    /// `v0.x` line, never `v1.5.2` or `v11.0.0+incompatible`, while `github.com/docker/cli` (no
    /// `go.mod`) correctly keeps its `+incompatible` line. Sourcing candidates from here is what
    /// makes cooldown "only suggest what Go would".
    async fn list_versions(&self, paths: &[String]) -> Result<GoVersions, CoreError> {
        if paths.is_empty() {
            return Ok(HashMap::new());
        }
        let mut lists: GoVersions = paths.iter().map(|path| (path.clone(), None)).collect();
        // With `-e`, a module whose versions cannot be listed does not take those of the others along.
        let mut flags = vec!["list", "-m", "-e", "-versions", "-json"];
        // Determining which versions Go would select means fetching each module's go.mod, which can
        // require go.sum entries the lock does not yet carry — so it needs `-mod=mod`, which writes
        // those (benign, additive) entries. To keep this a pure read, point `go` at a throwaway copy of
        // the lock via `-modfile` (its checksum file is the sibling `.sum`); the real go.mod and go.sum
        // are never touched. The copy lives in the module's root so relative `replace` paths still
        // resolve, and a Drop guard removes it on every exit path.
        // In a workspace, `go` records the checksums it still needs in `go.work.sum`, never in the
        // module, and it refuses `-modfile`.
        let temp = if self.workspace.is_none() {
            Some(TempModfile::create(&self.root)?)
        } else {
            None
        };
        let modfile = temp
            .as_ref()
            .map(|temp| format!("-modfile={}", temp.modfile_name));
        if let Some(modfile) = &modfile {
            flags.extend(["-mod=mod", modfile]);
        }
        // Windows allows no more than 32,767 characters for a command.
        let longest = paths.iter().map(String::len).max().unwrap_or_default();
        for paths in paths.chunks((24_000 / (longest + 1)).max(1)) {
            let args: Vec<&str> = (flags.iter().copied())
                .chain(paths.iter().map(String::as_str))
                .collect();
            let stdout = self.run(&args).await?;
            let de = serde_json::Deserializer::from_str(&stdout);
            for value in de.into_iter::<ModuleJson>() {
                let module = value.map_err(|e| {
                    CoreError::LockUnreadable(format!("go list -m -versions -json: {e}"))
                })?;
                if module.error.is_none() {
                    let versions = module.versions.unwrap_or_default();
                    lists.insert(module.path, Some(versions));
                }
            }
        }
        Ok(lists)
    }

    /// The module requirement graph as `go mod graph` prints it, one requirement per line.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::ToolSpawn`] if `go mod graph` fails to spawn, or [`CoreError::Tool`]
    /// if it exits non-zero.
    pub(crate) async fn mod_graph(&self) -> Result<String, CoreError> {
        self.run(&["mod", "graph"]).await
    }

    /// Whether `go.mod`/`go.sum` are current relative to source (`go mod tidy -diff`, Go ≥ 1.23).
    /// `Ok(true)` = clean; `Ok(false)` = stale; `Err` = the probe itself failed.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::ToolSpawn`] if `go mod tidy -diff` fails to spawn, or
    /// [`CoreError::Tool`] if it fails for a reason other than reporting a diff (e.g. the flag is
    /// unsupported on an older Go).
    pub async fn mod_tidy_is_clean(&self) -> Result<bool, CoreError> {
        let out = self.output(&["mod", "tidy", "-diff"]).await?;
        if out.status.success() {
            return Ok(true);
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        if !stdout.trim().is_empty() {
            return Ok(false); // a diff was printed → stale
        }
        Err(CoreError::Tool {
            tool: self.go.bin.clone(),
            termination: ToolTermination::from_exit_status(out.status),
            stderr: failure_detail(&out),
        })
    }

    /// `go get <module>@<version>` — updates `go.mod` and re-runs MVS.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::ToolSpawn`] if `go get` fails to spawn, or [`CoreError::Tool`] if it
    /// exits non-zero (e.g. the resolver rejects the requested version).
    pub async fn get(&self, module: &str, version: &str) -> Result<(), CoreError> {
        self.get_many(&[(module.to_string(), version.to_string())])
            .await
    }

    /// `go get module1@v1 module2@v2 …` — the batched whole-graph form: every `module@version`
    /// target is passed to one invocation so Go runs a single minimal-version-selection (MVS) pass
    /// that settles all candidates jointly, rather than a sequence of per-module re-resolves.
    ///
    /// Each argument raises that module's `require` to an MVS *floor* (`max(all requirements)`), so
    /// the joint result is deterministic and convergent — there is no `<` upper bound for two
    /// candidates to push each other below forever. A no-op call (`targets` empty) is skipped.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::ToolSpawn`] if `go get` fails to spawn, or [`CoreError::Tool`] if it
    /// exits non-zero (e.g. the joint resolve/compile rejects the requested set).
    pub async fn get_many(&self, targets: &[(String, String)]) -> Result<(), CoreError> {
        if targets.is_empty() {
            return Ok(());
        }
        let specs: Vec<String> = targets
            .iter()
            .map(|(module, version)| format!("{module}@{version}"))
            .collect();
        let mut args = vec!["get"];
        args.extend(specs.iter().map(String::as_str));
        self.run(&args).await.map(|_| ())
    }

    /// `go mod edit -json`: Go's own parse of the project's `go.mod`, as JSON.
    /// It reads the file without writing it or resolving anything.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::ToolSpawn`] if `go` fails to spawn, or [`CoreError::Tool`] if it exits
    /// non-zero, for example on a `go.mod` it cannot parse.
    pub async fn mod_edit_json(&self) -> Result<String, CoreError> {
        self.run(&["mod", "edit", "-json"]).await
    }

    /// `go mod tidy` — prune/add indirects and sync `go.sum`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::ToolSpawn`] if `go mod tidy` fails to spawn, or [`CoreError::Tool`] if
    /// it exits non-zero.
    pub async fn mod_tidy(&self) -> Result<(), CoreError> {
        self.run(&["mod", "tidy"]).await.map(|_| ())
    }

    /// `go build ./...` — the opt-in compile verification (`--build`).
    ///
    /// A build failure is reported in the returned [`VerifyReport`] (with `ok: false`),
    /// not as an `Err`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::ToolSpawn`] only if the `go` binary cannot be spawned at all.
    pub async fn build(&self) -> Result<VerifyReport, CoreError> {
        let out = self.output(&["build", "./..."]).await?;
        Ok(VerifyReport {
            ok: out.status.success(),
            detail: if out.status.success() {
                "go build ./... succeeded".to_string()
            } else {
                failure_detail(&out)
            },
        })
    }
}
