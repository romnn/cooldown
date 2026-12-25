//! The Deno [`Tool`](cooldown_core::Tool): detection by
//! `deno.lock`, the resolved graph read from that lock, and publish
//! times routed per dependency to the registry that owns it.
//! Unlike npm/pnpm/yarn/bun, a Deno project mixes two registries — `jsr:` specifiers
//! resolve from [`JsrRegistry`] and `npm:` specifiers from [`NpmRegistry`] — so this
//! adapter carries both clients and dispatches on each dependency's recorded registry.
//! Both registries speak `SemVer`, so the version model is shared.

use crate::jsr::{JSR, JsrRegistry};
use crate::lock::{NameVersion, split_name_version};
use crate::nodecmd::{EnvOverride, NodeCmd};
use crate::registry::{NPM, NpmRegistry, copy_artifact};
use crate::tool::{build_releases, classify_quality};
use crate::version;
use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_adapter_util::{canonical_path, outside_project, supervised_output};
use cooldown_core::{
    ApplyAttempt, ApplyObserver, ApplyReport, ArtifactId, CandidateScope, Capabilities, Change,
    CoreError, DepScope, Dependency, FetchContext, LockStatus, LockVerifyReport, NativePolicyLayer,
    PackageId, PackageRegistry, Plan, PreparedMutation, Project, ProjectMarker,
    ProjectMutationFile, ProjectMutationJournal, ProjectMutationState, Release, ReleaseFetcher,
    ReleaseOrder, Result, SkipReason, Skipped, ToolId, ToolRead, ToolWrite, UpdateKind,
    VerifyReport, Version, failure_detail,
};
use cooldown_registry::SharedHttp;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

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
            self.jsr.releases(&dep.package).await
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

/// The registry-backed parts of a `deno.lock` specifier.
#[derive(Debug, PartialEq)]
struct SpecifierParts {
    /// The registry the specifier's scheme names: [`NPM`] or [`JSR`].
    registry: &'static str,
    /// The package name, with a scope's leading `@` preserved.
    name: String,
    /// The requested version.
    version: String,
}

/// Splits a `deno.lock` specifier (`npm:lodash@4.17.15`, `jsr:@std/path@1.0.0`) into its registry,
/// package name, and requested version. An unknown scheme (e.g. an `https:` import) yields `None`,
/// so only registry-backed dependencies are surfaced.
fn split_specifier(spec: &str) -> Option<SpecifierParts> {
    let (scheme, rest) = spec.split_once(':')?;
    let registry = match scheme {
        "npm" => NPM,
        "jsr" => JSR,
        _ => return None,
    };
    let NameVersion { name, version, .. } = split_name_version(rest)?;
    Some(SpecifierParts {
        registry,
        name,
        version,
    })
}

/// The resolved lock's `name -> (registry, newest version)` map, the snapshot `apply` diffs
/// before/after the whole-graph re-resolve so *every* net version change is reported (the planned
/// moves, the collateral churn the joint resolve forced on other packages, and the candidates left
/// held below their target). A Deno graph spans two registries, so both the `jsr` and `npm` sections
/// are read; a name that resolves to several copies keeps its newest, so a moved direct declaration
/// is never masked by a stale transitive copy of the same name. An unparsable lock yields an empty
/// map, so a package that moved is still reported (never silent).
fn locked_versions(content: &str) -> HashMap<String, (&'static str, String)> {
    let Ok(lock) = serde_json::from_str::<serde_json::Value>(content) else {
        return HashMap::new();
    };
    let mut out: HashMap<String, (&'static str, String)> = HashMap::new();
    for registry in [JSR, NPM] {
        let Some(section) = lock.get(registry).and_then(|v| v.as_object()) else {
            continue;
        };
        for key in section.keys() {
            let Some(NameVersion { name, version, .. }) = split_name_version(key) else {
                continue;
            };
            match out.entry(name) {
                Entry::Occupied(mut slot) => {
                    if version::compare(&version, &slot.get().1).is_gt() {
                        *slot.get_mut() = (registry, version);
                    }
                }
                Entry::Vacant(slot) => {
                    slot.insert((registry, version));
                }
            }
        }
    }
    out
}

/// Whether a planned candidate landed at or beyond its target in `after`, respecting the move's
/// direction: a forward move must reach at/above its target, a downgrade at/below it. A package the
/// resolve dropped from the lock (no entry) counts as not reached.
fn reached(after: &HashMap<String, (&'static str, String)>, change: &Change) -> bool {
    after.get(&change.package.name).is_some_and(|(_, landed)| {
        let ordering = version::compare(landed, change.to.as_str());
        if change.downgrade {
            ordering.is_le()
        } else {
            ordering.is_ge()
        }
    })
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

/// The held skip for a candidate the joint resolve could not place at its target. Deno's resolver
/// imposes no transitive `==` ceiling (the npm family floats a transitive up unless a manifest pins
/// it), so there is no structural blocker to attribute — the candidate names itself, yielding the
/// unattributed graph-ceiling message.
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
fn collateral_changes(
    before: &HashMap<String, (&'static str, String)>,
    after: &HashMap<String, (&'static str, String)>,
    applied: &[Change],
) -> Vec<Change> {
    let reported = |name: &str, to: &str| {
        applied.iter().any(|change| {
            change.package.name == name && version::compare(change.to.as_str(), to).is_eq()
        })
    };
    let mut changes: Vec<Change> = before
        .iter()
        .filter_map(|(name, (_, from))| {
            let (registry, to) = after.get(name)?;
            (version::compare(from, to).is_ne() && !reported(name, to))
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
fn unreached_hold(change: &Change, after: &HashMap<String, (&'static str, String)>) -> Skipped {
    let to = &change.to;
    // The map keeps one registry's entry per name, so a version from another registry is not
    // what this move left.
    let landed = after
        .get(&change.package.name)
        .filter(|(registry, _)| change.package.registry.as_deref() == Some(*registry));
    let detail = match landed {
        Some((_, landed)) => format!("requested {to}, resolved {landed}"),
        // Absent, or only another registry's entry is known: nothing shows what this move left.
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

/// Pin the `deno.json`/`deno.jsonc` import that resolves `(scheme, name)` to the exact `target`,
/// rewriting its specifier to `<scheme>:<name>@<target>`.
///
/// Deno's `deno install` is conservative — it keeps an existing lock pin even when the window would
/// exclude it, and a range like `^1.4.0` re-resolves to the window-newest, not cooldown's per-package
/// target. So the only way to land exactly `change.to` (the version cooldown computed under this
/// package's own window) is to narrow its declared specifier to that exact version; the resolve then
/// pins it there in both directions (a forward move or a `fix` downgrade). This mirrors cargo's
/// `--precise`/pnpm's `update <pkg>@<target>` — the per-package target encodes the per-package window,
/// so pinning it enforces that window exactly while the `--minimum-dependency-age` cutoff floors the
/// transitives. A candidate not declared in the manifest (a transitive) has no import to pin and is
/// left to the cutoff. The edit rewrites only this import's value, leaving the rest of the file
/// byte-identical so a converged graph re-applies stably.
///
/// The manifests are the ones `state` carries, read as `state` expects them, and the edit lands
/// through [`ProjectMutationState::write_owned`], so it is cooldown's own write and never one over a
/// change someone else made.
fn pin_import(
    state: &mut ProjectMutationState,
    scheme: &str,
    name: &str,
    target: &str,
) -> Result<()> {
    let manifests: Vec<Utf8PathBuf> = state
        .files()
        .iter()
        .map(ProjectMutationFile::path)
        .filter(|path| *path != Utf8Path::new("deno.lock"))
        .map(Utf8Path::to_owned)
        .collect();
    for rel in manifests {
        let Some(content) = state
            .file(&rel)
            .and_then(ProjectMutationFile::contents)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
        else {
            continue;
        };
        let Ok(doc) = serde_json::from_str::<serde_json::Value>(content) else {
            continue; // a deno.jsonc with comments is not plain JSON; leave it to the cutoff
        };
        let Some(imports) = doc.get("imports").and_then(|v| v.as_object()) else {
            continue;
        };
        // The import alias whose specifier resolves this package, paired with that specifier. Keying
        // the edit on the alias (not just the specifier text) targets exactly this import's value even
        // when the alias equals the specifier or the same string appears under `scopes`.
        let entry = imports.iter().find_map(|(alias, value)| {
            let spec = value.as_str()?;
            split_specifier(spec)
                .is_some_and(|parts| parts.registry == scheme && parts.name == name)
                .then(|| (alias.clone(), spec.to_string()))
        });
        let Some((alias, old_spec)) = entry else {
            continue;
        };
        let new_spec = format!("{scheme}:{name}@{target}");
        if old_spec == new_spec {
            return Ok(()); // already at the target — no edit keeps the file byte-stable
        }
        // Reuse the package.json range editor: a byte-targeted rewrite of the `imports` → `alias`
        // value that leaves the rest of the file untouched.
        if let Some(updated) = crate::manifest::replace_declared_range(
            content, "imports", &alias, &old_spec, &new_spec,
        ) {
            state.write_owned(&rel, updated.as_bytes())?;
        }
        return Ok(());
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

/// Every direct specifier the workspace declares, keyed by `(registry, name)`: the root
/// `workspace.dependencies` unioned with each `workspace.members.<name>.dependencies`. deno records a
/// member's own direct imports under its member entry (the root list carries only the root package's),
/// so a dependency a member alone declares must still count as direct — otherwise it is misclassified
/// as transitive and dropped from the default (direct-only) scope, so the upgrade never moves it.
fn workspace_direct_specifiers(lock: &serde_json::Value) -> HashSet<(&'static str, String)> {
    let mut direct = HashSet::new();
    let mut collect = |array: Option<&serde_json::Value>| {
        for spec in array
            .and_then(|value| value.as_array())
            .into_iter()
            .flatten()
        {
            if let Some(spec) = spec.as_str()
                && let Some(SpecifierParts { registry, name, .. }) = split_specifier(spec)
            {
                direct.insert((registry, name));
            }
        }
    };
    collect(lock.pointer("/workspace/dependencies"));
    if let Some(members) = lock
        .pointer("/workspace/members")
        .and_then(|value| value.as_object())
    {
        for member in members.values() {
            collect(member.get("dependencies"));
        }
    }
    direct
}

impl DenoTool {
    /// Re-resolve the **whole** dependency graph once under cooldown's window, pinning every planned
    /// candidate to its EXACT per-package target, then report the full before/after `deno.lock` diff
    /// — the cargo/pnpm whole-graph pattern, with deno's native publish-date cutoff doing the
    /// windowing (the uv model) instead of out-of-band transitive pins.
    ///
    /// Each planned candidate's declared `deno.json` specifier is narrowed to its exact `change.to`
    /// (the version cooldown-core computed under that package's own window), then a single
    /// `deno install --lockfile-only --minimum-dependency-age <cutoff>` settles the entire graph —
    /// direct *and* transitive — in one pass. The cutoff is handed to deno verbatim as its native
    /// floor, so a fresh transitive the pins drag in is capped to the project-default window, exactly
    /// as pnpm's `minimumReleaseAge`; transitives floated past it are reconciled down by the caller's
    /// transitive-cooldown gate. The report is the diff of the journal's pre-apply lock against the
    /// result, so every planned candidate is reported reached or held and every collateral move of an
    /// unplanned package surfaces as its own row — no version change is ever silent. A resolver
    /// failure marks all candidates held and lets the caller restore the journal.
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

        let before = journal
            .files()
            .iter()
            .find(|file| file.path() == Utf8Path::new("deno.lock"))
            .and_then(ProjectMutationFile::contents)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .map(locked_versions)
            .unwrap_or_default();

        // Pin each planned candidate to its exact per-package target in the manifest so the
        // conservative resolve lands that target, not the range/window-newest. A transitive (no import
        // to pin) is windowed by the cutoff alone.
        for change in &plan.changes {
            let scheme = change.package.registry.as_deref().unwrap_or(NPM);
            pin_import(state, scheme, &change.package.name, change.to.as_str())?;
        }

        let mut args = vec!["install".to_string(), "--lockfile-only".to_string()];
        if let Some(cutoff) = deno_cutoff_arg(project.exclude_newer.as_deref()) {
            args.push("--minimum-dependency-age".to_string());
            args.push(cutoff);
        }
        // `deno install --lockfile-only` writes `deno.lock` alone.
        let resolved = state
            .run_native(
                &[Utf8Path::new("deno.lock")],
                self.cmd.run(&project.root, &args),
                Result::is_ok,
            )
            .await?;
        match resolved {
            Ok(()) => {}
            Err(err) if err.is_tool_spawn_failure() => return Err(err),
            // The joint resolve is unsatisfiable as a whole.
            // Let `apply_resilient` isolate the offending candidate instead of holding the
            // complete batch; its preserving transaction restores partial work.
            Err(err) => return Err(err),
        }

        let after = locked_versions(&std::fs::read_to_string(project.root.join("deno.lock"))?);

        for change in &plan.changes {
            let name = change.package.name.as_str();
            // Whether the lock's version for this name actually moved. Reporting only genuine moves
            // keeps the report set equal to the lock-diff set, so a converged re-run reports zero
            // applied (no oscillation).
            let moved = match (before.get(name), after.get(name)) {
                (Some((_, from)), Some((_, to))) => version::compare(from, to).is_ne(),
                (None, Some(_)) | (Some(_), None) => true,
                (None, None) => false,
            };
            if reached(&after, change) {
                if moved {
                    report.applied.push(change.clone());
                }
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

    fn read_deps(project: &Project, scope: DepScope) -> Result<Vec<Dependency>> {
        let content = std::fs::read_to_string(project.root.join("deno.lock"))?;
        let lock: serde_json::Value = serde_json::from_str(&content)
            .map_err(|e| cooldown_core::CoreError::Parse(format!("deno.lock: {e}")))?;

        // The workspace's declared specifiers are the direct set, keyed by (registry, name).
        let direct = workspace_direct_specifiers(&lock);
        // From version 5 on, an entry names its tarball unless that is the public registry's.
        let names_tarballs = lock
            .get("version")
            .and_then(|version| version.as_str())
            .and_then(|version| version.parse::<u32>().ok())
            .is_some_and(|version| version >= 5);

        let mut seen = HashSet::new();
        let mut deps = Vec::new();
        // The `jsr` and `npm` sections key every resolved package by its `name@version` identity.
        for registry in [JSR, NPM] {
            let Some(section) = lock.get(registry).and_then(|v| v.as_object()) else {
                continue;
            };
            for (key, entry) in section {
                let Some(NameVersion { name, version, .. }) = split_name_version(key) else {
                    continue;
                };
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
                let is_direct = direct.contains(&(registry, name.clone()));
                if scope == DepScope::Direct && !is_direct {
                    continue;
                }
                if !seen.insert((name.clone(), version.clone())) {
                    continue;
                }
                deps.push(Dependency {
                    package: PackageId::new(DENO_ID, name, known.then(|| registry.to_string())),
                    // No advisory ecosystem covers the mixed jsr/npm identity space (see
                    // `capabilities`), so no deno package carries an advisory identity.
                    advisory_identity: None,
                    current: Version::new(version.clone()),
                    current_quality: classify_quality(&version),
                    direct: is_direct,
                    artifacts,
                    graph_floor: None,
                    graph_ceiling: None,
                    declared_bound: None,
                    members: Vec::new(),
                    pinned: false,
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

    fn classify_update_kind(&self, from: &str, to: &str) -> Option<UpdateKind> {
        version::classify_kind(from, to)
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
        let pinned = MANIFEST.replace("npm:debug@^4.0.0", "npm:debug@4.3.6");
        assert_eq!(expected("deno.json"), Some(pinned.into_bytes()));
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
    fn splits_npm_and_jsr_specifiers() {
        assert_eq!(
            split_specifier("npm:lodash@4.17.15"),
            Some(SpecifierParts {
                registry: NPM,
                name: "lodash".into(),
                version: "4.17.15".into()
            })
        );
        assert_eq!(
            split_specifier("jsr:@std/path@1.0.0"),
            Some(SpecifierParts {
                registry: JSR,
                name: "@std/path".into(),
                version: "1.0.0".into()
            })
        );
        assert_eq!(split_specifier("https://example.com/mod.ts"), None);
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

    const LOCK: &str = indoc! {r#"
        {
            "version": "5",
            "specifiers": { "npm:debug@4": "4.3.6", "jsr:@std/path@1": "1.0.3" },
            "jsr": { "@std/path@1.0.3": { "integrity": "p" } },
            "npm": {
                "debug@4.3.6": { "integrity": "d" },
                "ms@2.1.2": { "integrity": "m1" },
                "ms@2.1.3": { "integrity": "m2" }
            }
        }"#};

    #[test]
    fn locked_versions_unions_registries_and_keeps_newest_copy() {
        let pins = locked_versions(LOCK);
        assert_eq!(pins.get("debug"), Some(&(NPM, "4.3.6".to_string())));
        assert_eq!(pins.get("@std/path"), Some(&(JSR, "1.0.3".to_string())));
        // `ms` resolves to two copies; the newest is kept so a moved direct is never masked.
        assert_eq!(pins.get("ms"), Some(&(NPM, "2.1.3".to_string())));
        // An unparsable lock is empty (a moved package is still reported, never silent).
        assert!(locked_versions("not json").is_empty());
    }

    fn change(name: &str, registry: &str, to: &str, downgrade: bool) -> Change {
        Change {
            package: PackageId::new(DENO_ID, name, Some(registry.to_string())),
            from: Version::new("0.0.0"),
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
        let mut after: HashMap<String, (&'static str, String)> = HashMap::new();
        after.insert("debug".to_string(), (NPM, "4.3.6".to_string()));

        let short = unreached_hold(&change("debug", NPM, "4.4.0", false), &after);
        assert_eq!(short.reason, SkipReason::ResolverConflict);
        assert_eq!(short.offending, None);
        assert_eq!(
            short.detail.as_deref(),
            Some("requested 4.4.0, resolved 4.3.6")
        );
        let dropped = unreached_hold(&change("ms", NPM, "2.1.3", false), &after);
        assert_eq!(
            dropped.detail.as_deref(),
            Some("requested 2.1.3, which the resolve did not land")
        );
        // A same-named entry from the other registry is not what the move left.
        let other = unreached_hold(&change("debug", JSR, "4.4.0", false), &after);
        assert_eq!(
            other.detail.as_deref(),
            Some("requested 4.4.0, which the resolve did not land")
        );
    }

    #[test]
    fn reached_respects_move_direction() {
        let mut after: HashMap<String, (&'static str, String)> = HashMap::new();
        after.insert("debug".to_string(), (NPM, "4.3.6".to_string()));

        assert!(reached(&after, &change("debug", NPM, "4.3.6", false))); // forward, exact
        assert!(reached(&after, &change("debug", NPM, "4.3.0", false))); // forward, landed higher
        assert!(!reached(&after, &change("debug", NPM, "4.4.0", false))); // forward, short
        assert!(reached(&after, &change("debug", NPM, "4.4.0", true))); // downgrade, landed lower
        assert!(!reached(&after, &change("debug", NPM, "4.3.0", true))); // downgrade, not low enough
        assert!(!reached(&after, &change("absent", NPM, "1.0.0", false))); // dropped from the lock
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
        let before = HashMap::from([("debug".to_string(), (NPM, "4.3.5".to_string()))]);
        let after = HashMap::from([("debug".to_string(), (NPM, "4.3.7".to_string()))]);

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

    /// `json` as `deno.json` once [`pin_import`] pinned `(scheme, name)` to `target` in it.
    fn pin(root: &camino::Utf8Path, json: &str, scheme: &str, name: &str, target: &str) -> String {
        std::fs::write(root.join("deno.json"), json).expect("write");
        let journal =
            ProjectMutationJournal::capture(root, [Utf8Path::new("deno.json")]).expect("journal");
        let mut state = journal.state_for(&journal).expect("state");
        pin_import(&mut state, scheme, name, target).expect("pin");
        std::fs::read_to_string(root.join("deno.json")).expect("read")
    }

    #[test]
    fn pin_import_narrows_only_the_matching_specifier() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        let manifest = indoc! {r#"
            {
              "imports": {
                "debug": "npm:debug@^4.0.0",
                "path": "jsr:@std/path@^1.0.0"
              }
            }
        "#};
        let after = pin(&root, manifest, NPM, "debug", "4.3.6");
        assert!(after.contains(r#""debug": "npm:debug@4.3.6""#));
        // Only the matched specifier changed; the jsr import and the alias keys are untouched.
        assert!(after.contains(r#""path": "jsr:@std/path@^1.0.0""#));

        // A package not declared in any import is a no-op (a transitive left to the cutoff).
        assert_eq!(pin(&root, &after, NPM, "leftpad", "1.0.0"), after);
    }

    #[test]
    fn pin_import_targets_the_value_not_a_matching_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        // A bare-specifier import whose alias *equals* its specifier: the edit must rewrite the value,
        // not the key, or the resolve overshoots/never converges.
        let manifest = indoc! {r#"
            {
              "imports": {
                "npm:debug@^4.0.0": "npm:debug@^4.0.0"
              }
            }
        "#};
        let after = pin(&root, manifest, NPM, "debug", "4.3.6");
        assert!(
            after.contains(r#""npm:debug@^4.0.0": "npm:debug@4.3.6""#),
            "the key must stay and only the value pin to the target, got: {after}"
        );
    }

    #[test]
    fn pin_import_ignores_an_identical_specifier_under_scopes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        // A `scopes` entry carrying the same specifier *before* `imports`: the edit must rewrite the
        // `imports` value, leaving the scoped copy untouched.
        let manifest = indoc! {r#"
            {
              "scopes": {
                "https://example.com/": { "debug": "npm:debug@^4.0.0" }
              },
              "imports": {
                "debug": "npm:debug@^4.0.0"
              }
            }
        "#};
        let after = pin(&root, manifest, NPM, "debug", "4.3.6");
        assert!(
            after.contains(r#""debug": "npm:debug@4.3.6""#),
            "the imports value must pin to the target"
        );
        assert!(
            after.contains(r#""debug": "npm:debug@^4.0.0""#),
            "the scoped copy must be left untouched, got: {after}"
        );
    }
}
