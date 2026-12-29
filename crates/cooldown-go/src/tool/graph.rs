use super::GO_ID;
use super::releases::{classify_quality, major_key_for_path};
use crate::gocmd::{GoModule, GoProject};
use crate::gomod::{self, GoModFacts, Require};
use crate::proxy::GoProxy;
use crate::semver;
use cooldown_core::{
    CoreError, DepScope, Dependency, LockStatus, LockVerifyReport, PackageId, PackageRegistry,
    Release, ReleaseOrder, Result, Version,
};
use indoc::formatdoc;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

pub(super) async fn dependencies(
    go: &GoProject,
    registry_of: impl Fn(&str) -> Option<String>,
    scope: DepScope,
) -> Result<Vec<Dependency>> {
    let modules = go.list_modules().await?;
    let facts = gomod::from_json(&go.mod_edit_json().await?)?;
    let output = go.mod_graph().await?;
    let graph = Requirements::read(&output, &facts.path);
    let in_workspace = go.workspace().is_some();

    let selected: HashMap<&str, &GoModule> = modules
        .iter()
        .map(|module| (module.path.as_str(), module))
        .collect();
    let own = facts.requires.iter().filter_map(|(path, required)| {
        let selected = selected.get(path.as_str()).copied();
        own_requirement(path, required, selected, &facts, &graph, &registry_of)
    });
    let mut deps: Vec<Dependency> = own.collect();
    // From `go 1.17` on, `go.mod` requires every module that provides a package to the build.
    // The others are in the list only because their `go.mod` was read while selecting versions:
    // nothing of them is compiled, and `go mod tidy` drops a requirement an upgrade adds for one.
    // In a workspace a sibling's requirement can change which packages are compiled.
    if in_workspace || !facts.requires_every_build_module() {
        let unowned = modules
            .iter()
            .filter(|module| !module.main && !graph.is_required_by_a_main_module(module));
        deps.extend(
            unowned.filter_map(|module| unowned_version(module, in_workspace, &registry_of)),
        );
    }
    deps.retain(|dep| dep.direct || scope == DepScope::Graph);
    // One replacement can serve two versions or modules. Of equal rows the direct one stays, else the
    // project's own requirement, which comes first. If a requirement names the version as well, it
    // can move, so the `replace` does not pin it.
    deps.sort_by(|a, b| report_order(a).cmp(&report_order(b)));
    deps.dedup_by(|dep, kept| {
        let same = dep.package == kept.package && dep.current == kept.current;
        if same {
            kept.pinned &= dep.pinned;
        }
        same
    });
    Ok(deps)
}

fn report_order(dep: &Dependency) -> (&str, &str, bool) {
    (&dep.package.name, dep.current.as_str(), !dep.direct)
}

/// What `go mod graph` prints about the requirements of one module and its dependencies.
struct Requirements<'g> {
    /// What the `go.mod` files of the main modules require, as `path@version`: that of the module,
    /// and in a workspace also those of its siblings.
    by_main_modules: HashSet<&'g str>,
    /// The highest version of each module that a dependency of the module requires.
    /// `go get` resolves the module alone, so what a sibling depends on is no floor.
    floors: HashMap<&'g str, &'g str>,
}

impl<'g> Requirements<'g> {
    /// Reads the output of `go mod graph` for the main module `path`.
    ///
    /// Each line is a module and one it requires, as `path@version`, or the path alone for a main
    /// module.
    fn read(output: &'g str, path: &str) -> Self {
        let mut requires: HashMap<&str, Vec<&str>> = HashMap::new();
        for (module, required) in output.lines().filter_map(|line| line.split_once(' ')) {
            requires.entry(module).or_default().push(required);
        }
        let main_modules = requires.iter().filter(|(module, _)| !module.contains('@'));
        let by_main_modules = main_modules.flat_map(|(_, it)| it).copied().collect();

        let mut floors: HashMap<&str, &str> = HashMap::new();
        let mut pending = requires.get(path).cloned().unwrap_or_default();
        let mut seen: HashSet<&str> = pending.iter().copied().collect();
        while let Some(dependency) = pending.pop() {
            for required in requires.get(dependency).into_iter().flatten().copied() {
                if let Some((path, version)) = required.split_once('@') {
                    let floor = floors.entry(path).or_insert(version);
                    if semver::compare(version, floor) == Ordering::Greater {
                        *floor = version;
                    }
                }
                if seen.insert(required) {
                    pending.push(required);
                }
            }
        }
        Self {
            by_main_modules,
            floors,
        }
    }

    fn is_required_by_a_main_module(&self, module: &GoModule) -> bool {
        let version = module.version.as_deref().unwrap_or_default();
        let selected = format!("{}@{version}", module.path);
        self.by_main_modules.contains(selected.as_str())
    }

    /// The version that keeps a requirement of the module on `path` at `version` from going lower.
    fn floor(&self, path: &str, version: &str) -> Option<Version> {
        let floor = self.floors.get(path).copied();
        // Go rejects a `go.mod` that requires less than its dependencies do, so a higher version
        // comes from a part of the graph that only a sibling loads.
        let own = floor.filter(|floor| semver::compare(floor, version) != Ordering::Greater);
        own.map(Version::new)
    }
}

/// The dependency that the project's own `go.mod` has on the module `path` with `required`.
///
/// In a workspace the build may have another version `selected`, which a sibling or a dependency
/// requires.
fn own_requirement(
    path: &str,
    required: &Require,
    selected: Option<&GoModule>,
    facts: &GoModFacts,
    graph: &Requirements<'_>,
    registry_of: impl Fn(&str) -> Option<String>,
) -> Option<Dependency> {
    if selected.is_some_and(|module| module.main) {
        return None;
    }
    let built = selected.and_then(|module| {
        let path = module.replace_path.as_deref()?;
        Some((path, module.replace_version.as_deref()))
    });
    let own = facts
        .effective_replacement(path, &required.version)
        .map(|target| (target.path.as_str(), target.version.as_deref()));
    // The replacement of the selected version is taken for the required one too, since `go list`
    // does not tell a rule for one version from a rule for all.
    let (source, version) = match built.or(own) {
        Some((source, version)) => (source, version?),
        None => (path, required.version.as_str()),
    };
    Some(Dependency {
        direct: !required.indirect,
        graph_floor: graph.floor(source, version),
        pinned: source != path,
        ..dependency(source, version, registry_of)
    })
}

/// The version of `module` in the build, which no `go.mod` of the project or its workspace requires.
///
/// Every module of a workspace has it, since none of them answers for it alone.
/// A dependency requires exactly this version, so it cannot go lower. In a workspace that may be a
/// dependency of another module, so there an upgrade leaves the version in place.
fn unowned_version(
    module: &GoModule,
    in_workspace: bool,
    registry_of: impl Fn(&str) -> Option<String>,
) -> Option<Dependency> {
    let version = module.effective_version()?;
    Some(Dependency {
        graph_floor: Some(Version::new(version)),
        graph_ceiling: in_workspace.then(|| Version::new(version)),
        pinned: module.effective_path() != module.path,
        ..dependency(module.effective_path(), version, registry_of)
    })
}

pub(super) async fn locked_release(proxy: &GoProxy, dep: &Dependency) -> Result<Release> {
    let time = proxy.published_at(&dep.package, &dep.current, &[]).await?;
    Ok(Release {
        version: dep.current.clone(),
        order: ReleaseOrder(Vec::new()),
        major: major_key_for_path(&dep.package.name),
        major_number: semver::major_number(dep.current.as_str()),
        kind_from_current: None,
        beyond_declared_bound: false,
        beyond_latest_tag: false,
        needs_rust: None,
        published_at: time,
        yanked: false,
        quality: dep.current_quality,
    })
}

pub(super) async fn verify_lock_current(go: &GoProject) -> Result<LockVerifyReport> {
    match go.mod_tidy_is_clean().await {
        Ok(true) => Ok(LockVerifyReport {
            status: LockStatus::Current,
            detail: "go.mod/go.sum are tidy".to_string(),
        }),
        // The detail names the module so a repository with several go modules says which one to
        // tidy (the diagnostic's own path field is not printed on the TTY).
        Ok(false) => Ok(LockVerifyReport {
            status: LockStatus::Stale,
            detail: format!(
                "go.mod/go.sum are stale in {}; run `go mod tidy`",
                go.root()
            ),
        }),
        Err(error @ CoreError::Tool { termination, .. })
            if go.workspace().is_some() && !termination.is_abnormal() =>
        {
            Err(CoreError::UnverifiedLock(formatdoc! {"
                Could not verify go.mod and go.sum with `go mod tidy -diff`.
                `go mod tidy` ignores go.work. The locked versions may be out of date.
                If you import an unpublished sibling, add a `replace` for its directory in this module's go.mod or publish the sibling.
                {error}"}))
        }
        Err(error) => Err(error),
    }
}

fn dependency(
    path: &str,
    version: &str,
    registry_of: impl Fn(&str) -> Option<String>,
) -> Dependency {
    Dependency {
        // A Go module's path *is* its global identity — OSV's `Go` ecosystem keys on it — so
        // origin is provable by construction, whatever proxy served the bytes.
        advisory_identity: Some(path.to_string()),
        package: PackageId::new(GO_ID, path, registry_of(path)),
        current: Version::new(version),
        current_quality: classify_quality(version),
        direct: false,
        artifacts: Vec::new(),
        // Go's module graph yields only a floor (MVS minimum); it does not impose an `==`-style
        // upper bound on a transitive module.
        graph_floor: None,
        graph_ceiling: None,
        declared_bound: None,
        members: Vec::new(),
        pinned: false,
        hold_edges: Vec::new(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::gocmd::Go;
    use camino::Utf8Path;
    use color_eyre::eyre;
    use indoc::{formatdoc, indoc};

    /// What the scripted `go.mod` requires.
    const REQUIRES: &str = r#"
        {"Path": "example.com/direct", "Version": "v1.0.0"},
        {"Path": "example.com/indirect", "Version": "v1.1.0", "Indirect": true},
        {"Path": "example.com/forked", "Version": "v1.2.0"}
    "#;

    /// What the scripted `go list -m all` prints.
    const LIST: &str = indoc! {r#"
        {"Path": "example.com/demo", "Main": true}
        {"Path": "example.com/direct", "Version": "v1.0.0"}
        {"Path": "example.com/indirect", "Version": "v1.1.0"}
        {"Path": "example.com/graph-only", "Version": "v0.21.0"}
        {"Path": "example.com/forked", "Version": "v1.2.0",
         "Replace": {"Path": "example.com/fork", "Version": "v1.2.1"}}
    "#};

    /// What the scripted `go mod graph` prints.
    const GRAPH: &str = indoc! {"
        example.com/demo example.com/direct@v1.0.0
        example.com/demo example.com/indirect@v1.1.0
        example.com/demo example.com/forked@v1.2.0
        example.com/direct@v1.0.0 example.com/indirect@v1.0.0
        example.com/direct@v1.0.0 example.com/graph-only@v0.21.0
    "};

    /// The dependencies of the module `example.com/demo`, each as `name version`, followed by
    /// `direct`, `pinned`, `>=` its floor and `<=` its ceiling where it has them.
    ///
    /// `go_directive` is the `go` line of its `go.mod` and `requires` what it requires (JSON), and a
    /// scripted `go` prints `list` and `graph`, in the workspace `work` if there is one.
    async fn pins(
        go_directive: &str,
        requires: &str,
        list: &str,
        graph: &str,
        work: Option<&str>,
    ) -> eyre::Result<Vec<String>> {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir()?;
        let root = camino::Utf8PathBuf::from_path_buf(directory.path().to_path_buf())
            .map_err(|path| eyre::eyre!("non-UTF-8 path {}", path.display()))?;
        std::fs::write(root.join("list.json"), list)?;
        std::fs::write(root.join("graph.txt"), graph)?;
        std::fs::write(
            root.join("gomod.json"),
            formatdoc! {r#"
                {{
                    "Module": {{"Path": "example.com/demo"}},
                    "Go": {go_directive},
                    "Require": [{requires}],
                    "Replace": [
                        {{"Old": {{"Path": "example.com/forked", "Version": "v1.2.0"}},
                          "New": {{"Path": "example.com/fork", "Version": "v1.2.1"}}}}
                    ]
                }}
            "#},
        )?;
        let script = root.join("go");
        std::fs::write(
            &script,
            indoc! {r#"
                #!/bin/sh
                case "$1 $2" in
                  "list -m") cat list.json ;;
                  "mod edit") cat gomod.json ;;
                  "mod graph") cat graph.txt ;;
                  *) exit 1 ;;
                esac
            "#},
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let go = Go::new(false)
            .with_program(script.as_str())
            .project_in(&root, work.map(Utf8Path::new));
        let deps = dependencies(&go, |_| None, DepScope::Graph).await?;
        let pins = deps.into_iter().map(|dep| {
            let direct = dep.direct.then(|| " direct".to_string());
            let pinned = dep.pinned.then(|| " pinned".to_string());
            let floor = dep.graph_floor.map(|floor| format!(" >={floor}"));
            let ceiling = dep.graph_ceiling.map(|ceiling| format!(" <={ceiling}"));
            let bounds = [direct, pinned, floor, ceiling].into_iter().flatten();
            let bounds: String = bounds.collect();
            format!("{} {}{bounds}", dep.package.name, dep.current)
        });
        Ok(pins.collect())
    }

    /// A pruned `go.mod` requires every module the build compiles, so a module only the graph
    /// holds is no dependency: nothing of it builds and `go mod tidy` drops any requirement on it.
    #[tokio::test]
    async fn a_module_go_mod_does_not_require_is_no_dependency() -> eyre::Result<()> {
        // The replaced requirement matches by its own path and is reported under the fork's, which
        // no requirement can move.
        assert_eq!(
            pins(r#""1.21""#, REQUIRES, LIST, GRAPH, None).await?,
            [
                "example.com/direct v1.0.0 direct",
                "example.com/fork v1.2.1 direct pinned",
                "example.com/indirect v1.1.0 >=v1.0.0"
            ]
        );
        Ok(())
    }

    /// Below `go 1.17`, `go.mod` does not name every module the build compiles, so every module of
    /// the graph stays a dependency.
    #[tokio::test]
    async fn every_module_stays_when_go_mod_may_not_list_the_build() -> eyre::Result<()> {
        for go_directive in [r#""1.16""#, "null"] {
            assert_eq!(
                pins(go_directive, REQUIRES, LIST, GRAPH, None).await?,
                [
                    "example.com/direct v1.0.0 direct",
                    "example.com/fork v1.2.1 direct pinned",
                    "example.com/graph-only v0.21.0 >=v0.21.0",
                    "example.com/indirect v1.1.0 >=v1.0.0"
                ],
                "go {go_directive}"
            );
        }
        Ok(())
    }

    /// In a workspace `go list` prints the versions that its modules select together.
    /// Each module keeps the versions its own `go.mod` requires, except where the build takes a
    /// module from a directory. What one fork stands for is listed once, and is not pinned if the
    /// module also requires the fork itself.
    /// What only a dependency of a sibling requires is no floor.
    /// Every module also has the versions in the build that no `go.mod` requires, and leaves them
    /// in place, whatever its `go` line.
    #[tokio::test]
    async fn a_workspace_module_is_judged_by_its_own_requirements() -> eyre::Result<()> {
        let requires = formatdoc! {r#"
            {REQUIRES},
            {{"Path": "example.com/excluded", "Version": "v1.0.0"}},
            {{"Path": "example.com/fork-too", "Version": "v1.0.1"}},
            {{"Path": "example.com/forked-too", "Version": "v1.0.0"}},
            {{"Path": "example.com/forked-as-well", "Version": "v1.0.0", "Indirect": true}},
            {{"Path": "example.com/local", "Version": "v1.0.0"}},
            {{"Path": "example.com/pruned", "Version": "v1.0.0"}},
            {{"Path": "example.com/sibling", "Version": "v0.0.0"}}
        "#};
        let list = indoc! {r#"
            {"Path": "example.com/demo", "Main": true}
            {"Path": "example.com/sibling", "Main": true}
            {"Path": "example.com/direct", "Version": "v1.3.0"}
            {"Path": "example.com/indirect", "Version": "v1.0.5"}
            {"Path": "example.com/forked", "Version": "v1.4.0"}
            {"Path": "example.com/local", "Version": "v1.1.0", "Replace": {"Path": "../local"}}
            {"Path": "example.com/other", "Version": "v1.0.0"}
            {"Path": "example.com/pruned", "Version": "v1.1.0"}
            {"Path": "example.com/unowned", "Version": "v1.5.0"}
            {"Path": "example.com/fork-too", "Version": "v1.2.0"}
            {"Path": "example.com/forked-too", "Version": "v1.1.0",
             "Replace": {"Path": "example.com/fork-too", "Version": "v1.0.1"}}
            {"Path": "example.com/forked-as-well", "Version": "v1.0.0",
             "Replace": {"Path": "example.com/fork-too", "Version": "v1.0.1"}}
        "#};
        // Go leaves out the requirement of a version that a module of the workspace excludes, here
        // those of `demo` on `example.com/indirect` v1.1.0 and on `example.com/excluded`.
        let graph = indoc! {"
            example.com/demo example.com/direct@v1.0.0
            example.com/demo example.com/fork-too@v1.0.1
            example.com/demo example.com/forked@v1.2.0
            example.com/demo example.com/local@v1.0.0
            example.com/demo example.com/pruned@v1.0.0
            example.com/sibling example.com/direct@v1.3.0
            example.com/sibling example.com/fork-too@v1.2.0
            example.com/sibling example.com/forked@v1.4.0
            example.com/sibling example.com/local@v1.1.0
            example.com/sibling example.com/other@v1.0.0
            example.com/sibling example.com/pruned@v1.1.0
            example.com/direct@v1.0.0 example.com/indirect@v1.0.5
            example.com/direct@v1.0.0 example.com/forked-too@v1.1.0
            example.com/indirect@v1.0.5 example.com/pruned@v1.1.0
            example.com/other@v1.0.0 example.com/direct@v1.0.0
            example.com/other@v1.0.0 example.com/unowned@v1.5.0
        "};

        for go_directive in [r#""1.16""#, r#""1.21""#] {
            assert_eq!(
                pins(go_directive, &requires, list, graph, Some("/work/go.work")).await?,
                [
                    "example.com/direct v1.0.0 direct",
                    "example.com/excluded v1.0.0 direct",
                    "example.com/fork v1.2.1 direct pinned",
                    "example.com/fork-too v1.0.1 direct",
                    "example.com/indirect v1.0.5 >=v1.0.5 <=v1.0.5",
                    "example.com/indirect v1.1.0 >=v1.0.5",
                    "example.com/pruned v1.0.0 direct",
                    "example.com/unowned v1.5.0 >=v1.5.0 <=v1.5.0"
                ],
                "go {go_directive}"
            );
        }
        Ok(())
    }
}
