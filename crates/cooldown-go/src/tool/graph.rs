use super::GO_ID;
use super::releases::{classify_quality, major_key_for_path};
use crate::gocmd::{GoModule, GoProject};
use crate::gomod::{self, GoModFacts, Require};
use crate::proxy::GoProxy;
use crate::semver;
use cooldown_core::{
    DepScope, Dependency, LockStatus, LockVerifyReport, PackageId, PackageRegistry, Release,
    ReleaseOrder, Result, Version,
};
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
    let graph = Requirements::read(&output);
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
    // Outside a workspace, a `go.mod` that requires every module providing a package to the build
    // leaves only modules whose `go.mod` was read while selecting versions: nothing of them is
    // compiled, and `go mod tidy` drops a requirement an upgrade would add for one.
    // In a workspace a sibling's requirement can change which packages are compiled.
    if in_workspace || !facts.requires_every_build_module() {
        let unowned = modules
            .iter()
            .filter(|module| !module.main && !graph.is_required_by_a_main_module(module));
        deps.extend(
            unowned
                .filter_map(|module| unowned_version(module, in_workspace, &graph, &registry_of)),
        );
    }
    deps.retain(|dep| dep.direct || scope == DepScope::Graph);
    // Stable, so where one replacement serves two versions or modules, the project's own requirement
    // stays, and it is direct if any of them is.
    deps.sort_by(|a, b| {
        let by_name = a.package.name.cmp(&b.package.name);
        by_name.then_with(|| semver::compare(a.current.as_str(), b.current.as_str()))
    });
    deps.dedup_by(|dep, kept| {
        let same = dep.package == kept.package && dep.current == kept.current;
        kept.direct |= same && dep.direct;
        same
    });
    Ok(deps)
}

/// What the modules in the output of `go mod graph` require.
///
/// Each line is a module and one it requires, as `path@version`, or the path alone for a main
/// module: the project, and in a workspace also its siblings.
struct Requirements<'g> {
    /// What the `go.mod` files of the main modules require, as `path@version`.
    own: HashSet<&'g str>,
    /// The highest version of each module that a dependency requires.
    floors: HashMap<&'g str, &'g str>,
}

impl<'g> Requirements<'g> {
    fn read(output: &'g str) -> Self {
        let mut requirements = Self {
            own: HashSet::new(),
            floors: HashMap::new(),
        };
        for (module, required) in output.lines().filter_map(|line| line.split_once(' ')) {
            if !module.contains('@') {
                requirements.own.insert(required);
            } else if let Some((path, version)) = required.split_once('@') {
                let floor = requirements.floors.entry(path).or_insert(version);
                if semver::compare(version, floor) == Ordering::Greater {
                    *floor = version;
                }
            }
        }
        requirements
    }

    fn is_required_by_a_main_module(&self, module: &GoModule) -> bool {
        let version = module.version.as_deref().unwrap_or_default();
        let selected = format!("{}@{version}", module.path);
        self.own.contains(selected.as_str())
    }

    fn floor(&self, path: &str) -> Option<Version> {
        self.floors.get(path).copied().map(Version::new)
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
    // The build's replacement serves both versions, since `go list` does not tell a rule for one
    // version from a rule for all.
    let (path, version) = match built.or(own) {
        Some((path, version)) => (path, version?),
        None => (path, required.version.as_str()),
    };
    Some(Dependency {
        direct: !required.indirect,
        ..dependency(path, version, graph, registry_of)
    })
}

/// The version of `module` in the build, which no `go.mod` of the project or its workspace requires.
///
/// Every module of a workspace has it, since none of them answers for it alone.
/// It follows the dependencies that require it, so there an upgrade leaves it in place.
fn unowned_version(
    module: &GoModule,
    in_workspace: bool,
    graph: &Requirements<'_>,
    registry_of: impl Fn(&str) -> Option<String>,
) -> Option<Dependency> {
    if module.is_local_replace() {
        return None;
    }
    let version = module.effective_version()?;
    let dep = dependency(module.effective_path(), version, graph, registry_of);
    Some(Dependency {
        graph_ceiling: in_workspace.then(|| dep.current.clone()),
        ..dep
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
        Err(error) => Err(error),
    }
}

fn dependency(
    path: &str,
    version: &str,
    graph: &Requirements<'_>,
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
        graph_floor: graph.floor(path),
        // Go's module graph yields only a floor (MVS minimum); it does not impose an `==`-style
        // upper bound on a transitive module.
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

    /// The dependencies of a module with a direct, an indirect and a forked requirement, each as
    /// `name version`, followed by `direct`, `>=` its floor and `<=` its ceiling where it has them.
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
        let go = Go::with_program(script.as_str()).project_in(&root, work.map(Utf8Path::new));
        let deps = dependencies(&go, |_| None, DepScope::Graph).await?;
        let pins = deps.into_iter().map(|dep| {
            let direct = dep.direct.then(|| " direct".to_string());
            let floor = dep.graph_floor.map(|floor| format!(" >={floor}"));
            let ceiling = dep.graph_ceiling.map(|ceiling| format!(" <={ceiling}"));
            let bounds: String = [direct, floor, ceiling].into_iter().flatten().collect();
            format!("{} {}{bounds}", dep.package.name, dep.current)
        });
        Ok(pins.collect())
    }

    /// A pruned `go.mod` requires every module the build compiles, so a module only the graph
    /// holds is no dependency: nothing of it builds and `go mod tidy` drops any requirement on it.
    #[tokio::test]
    async fn a_module_go_mod_does_not_require_is_no_dependency() -> eyre::Result<()> {
        // The replaced requirement matches by its own path and is reported under the fork's.
        assert_eq!(
            pins(r#""1.21""#, REQUIRES, LIST, GRAPH, None).await?,
            [
                "example.com/direct v1.0.0 direct",
                "example.com/fork v1.2.1 direct",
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
                    "example.com/fork v1.2.1 direct",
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
    /// module from a directory. What one fork stands for is listed once.
    /// Every module also has the versions in the build that no `go.mod` requires, and leaves them
    /// in place, whatever its `go` line.
    #[tokio::test]
    async fn a_workspace_module_is_judged_by_its_own_requirements() -> eyre::Result<()> {
        let requires = formatdoc! {r#"
            {REQUIRES},
            {{"Path": "example.com/excluded", "Version": "v1.0.0"}},
            {{"Path": "example.com/forked-too", "Version": "v1.0.0"}},
            {{"Path": "example.com/forked-as-well", "Version": "v1.0.0", "Indirect": true}},
            {{"Path": "example.com/local", "Version": "v1.0.0"}},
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
            {"Path": "example.com/unowned", "Version": "v1.5.0"}
            {"Path": "example.com/forked-too", "Version": "v1.1.0",
             "Replace": {"Path": "example.com/fork-too", "Version": "v1.0.1"}}
            {"Path": "example.com/forked-as-well", "Version": "v1.0.0",
             "Replace": {"Path": "example.com/fork-too", "Version": "v1.0.1"}}
        "#};
        // Go leaves out the requirement of a version that a module of the workspace excludes, here
        // those of `demo` on `example.com/indirect` v1.1.0 and on `example.com/excluded`.
        let graph = indoc! {"
            example.com/demo example.com/direct@v1.0.0
            example.com/demo example.com/forked@v1.2.0
            example.com/demo example.com/local@v1.0.0
            example.com/sibling example.com/direct@v1.3.0
            example.com/sibling example.com/forked@v1.4.0
            example.com/sibling example.com/local@v1.1.0
            example.com/sibling example.com/other@v1.0.0
            example.com/direct@v1.0.0 example.com/indirect@v1.0.5
            example.com/direct@v1.0.0 example.com/forked-too@v1.1.0
            example.com/other@v1.0.0 example.com/unowned@v1.5.0
        "};

        for go_directive in [r#""1.16""#, r#""1.21""#] {
            assert_eq!(
                pins(go_directive, &requires, list, graph, Some("/work/go.work")).await?,
                [
                    "example.com/direct v1.0.0 direct",
                    "example.com/excluded v1.0.0 direct",
                    "example.com/fork v1.2.1 direct",
                    "example.com/fork-too v1.0.1 direct",
                    "example.com/indirect v1.0.5 >=v1.0.5 <=v1.0.5",
                    "example.com/indirect v1.1.0 >=v1.0.5",
                    "example.com/unowned v1.5.0 >=v1.5.0 <=v1.5.0"
                ],
                "go {go_directive}"
            );
        }
        Ok(())
    }
}
