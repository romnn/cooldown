use super::GO_ID;
use super::releases::{classify_quality, major_key_for_path};
use crate::gocmd::{GoModule, GoProject};
use crate::gomod::{self, GoModFacts};
use crate::proxy::GoProxy;
use crate::semver;
use cooldown_core::{
    DepScope, Dependency, LockStatus, LockVerifyReport, PackageId, PackageRegistry, Release,
    ReleaseOrder, Result, Version,
};
use std::cmp::Ordering;
use std::collections::HashMap;

pub(super) async fn dependencies(
    go: &GoProject,
    registry_of: impl Fn(&str) -> Option<String>,
    scope: DepScope,
) -> Result<Vec<Dependency>> {
    let modules = go.list_modules().await?;
    let facts = gomod::from_json(&go.mod_edit_json().await?)?;
    let output = go.mod_graph().await?;
    let floors = floors_of(&facts, &output);
    let in_workspace = go.workspace().is_some();
    let deps = modules
        .iter()
        .filter_map(|module| dependency_of(module, &facts, &floors, in_workspace, &registry_of));
    Ok(deps
        .filter(|dep| dep.direct || scope == DepScope::Graph)
        .collect())
}

/// The floor that the dependencies of a module hold each of its dependencies at: the highest
/// version they require, in the graph that `go mod graph` printed as `output`.
///
/// Each line is a module and one it requires, as `path@version`.
/// In a workspace the graph also has what its other modules require, so the walk starts at the
/// requirements of the module's own `go.mod`.
fn floors_of<'g>(facts: &'g GoModFacts, output: &'g str) -> HashMap<&'g str, &'g str> {
    let mut requirements: HashMap<_, Vec<_>> = HashMap::new();
    for (module, required) in output.lines().filter_map(|line| line.split_once(' ')) {
        // A main module stands there without a version.
        if let (Some(module), Some(required)) = (module.split_once('@'), required.split_once('@')) {
            requirements.entry(module).or_default().push(required);
        }
    }
    let mut floors = HashMap::new();
    let own = facts.requires.iter();
    let mut open: Vec<_> = own
        .map(|(path, required)| (path.as_str(), required.version.as_str()))
        .collect();
    while let Some(module) = open.pop() {
        // Taken out, so a module that several require is walked once.
        for (path, version) in requirements.remove(&module).unwrap_or_default() {
            let floor = floors.entry(path).or_insert(version);
            if semver::compare(version, floor) == Ordering::Greater {
                *floor = version;
            }
            open.push((path, version));
        }
    }
    floors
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

/// The dependency on `module`, an entry of `go list -m all`, that the project's own requirements
/// lead to.
///
/// A module that `go.mod` does not require is only in the module graph: its `go.mod` was read
/// while selecting versions, but no package of it is compiled, its version follows the modules
/// that require it, and `go mod tidy` drops a requirement an upgrade would add for it.
/// So when `go.mod` is known to require every module that provides a package (see
/// [`requires_every_build_module`](GoModFacts::requires_every_build_module)), the rest are left
/// out.
///
/// In a workspace `go` lists the versions that its modules select together.
/// One of them may compile a package that only a sibling's requirements lead to, so no `go.mod` may
/// name it.
/// The modules that lead to the listed version therefore keep it, as one that follows others.
fn dependency_of(
    module: &GoModule,
    facts: &GoModFacts,
    floors: &HashMap<&str, &str>,
    in_workspace: bool,
    registry_of: impl Fn(&str) -> Option<String>,
) -> Option<Dependency> {
    // The project itself, and in a workspace a sibling, whose source is at hand
    if module.main {
        return None;
    }
    // `go.mod` and the graph have a module under its own path, before any `replace`.
    let required = facts.requires.get(&module.path);
    let floor = floors.get(module.path.as_str()).copied();
    let version = required
        .map(|required| required.version.as_str())
        .into_iter()
        .chain(floor)
        .max_by(|a, b| semver::compare(a, b))?;
    let is_listed = module.version.as_deref() == Some(version);
    let follows = required.is_none() && facts.requires_every_build_module();
    if required.is_none() && !is_listed || follows && !in_workspace {
        return None;
    }
    // The list tells the replacement of the version it has, and the `go.mod` of another.
    let own;
    let module = if is_listed {
        module
    } else {
        let replacement = facts.effective_replacement(&module.path, version);
        own = GoModule {
            path: module.path.clone(),
            version: Some(version.to_string()),
            main: false,
            replace_path: replacement.map(|target| target.path.clone()),
            replace_version: replacement.and_then(|target| target.version.clone()),
        };
        &own
    };
    if module.is_local_replace() {
        return None;
    }
    let path = module.effective_path().to_string();
    let current = Version::new(module.effective_version()?);
    let registry = registry_of(&path);
    Some(Dependency {
        // A Go module's path *is* its global identity — OSV's `Go` ecosystem keys on it — so
        // origin is provable by construction, whatever proxy served the bytes.
        advisory_identity: Some(path.clone()),
        graph_floor: floors.get(path.as_str()).copied().map(Version::new),
        // Go's module graph yields only a floor (MVS minimum) and no `==`-style upper bound, but a
        // module whose version follows others gets no requirement of its own.
        graph_ceiling: follows.then(|| current.clone()),
        package: PackageId::new(GO_ID, path, registry),
        current_quality: classify_quality(current.as_str()),
        current,
        direct: required.is_some_and(|required| !required.indirect),
        artifacts: Vec::new(),
        declared_bound: None,
        members: Vec::new(),
        pinned: false,
        hold_edges: Vec::new(),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::gocmd::Go;
    use camino::Utf8Path;
    use color_eyre::eyre;
    use indoc::{formatdoc, indoc};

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
    /// `go_directive` is the `go` line of its `go.mod` (JSON), and a scripted `go` prints `list` and
    /// `graph`, in the workspace `work` if there is one.
    async fn pins(
        go_directive: &str,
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
                    "Require": [
                        {{"Path": "example.com/direct", "Version": "v1.0.0"}},
                        {{"Path": "example.com/indirect", "Version": "v1.1.0", "Indirect": true}},
                        {{"Path": "example.com/forked", "Version": "v1.2.0"}},
                        {{"Path": "example.com/sibling", "Version": "v0.0.0"}}
                    ],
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
            pins(r#""1.21""#, LIST, GRAPH, None).await?,
            [
                "example.com/direct v1.0.0 direct",
                "example.com/indirect v1.1.0 >=v1.0.0",
                "example.com/fork v1.2.1 direct"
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
                pins(go_directive, LIST, GRAPH, None).await?,
                [
                    "example.com/direct v1.0.0 direct",
                    "example.com/indirect v1.1.0 >=v1.0.0",
                    "example.com/graph-only v0.21.0 >=v0.21.0",
                    "example.com/fork v1.2.1 direct"
                ],
                "go {go_directive}"
            );
        }
        Ok(())
    }

    /// In a workspace `go list` prints the versions that its modules select together.
    /// Each module keeps the versions its own requirements lead to, except of a sibling itself.
    /// It also has a module that no `go.mod` requires, unless a sibling leads to a newer version.
    #[tokio::test]
    async fn a_workspace_module_is_judged_by_its_own_requirements() -> eyre::Result<()> {
        let list = indoc! {r#"
            {"Path": "example.com/demo", "Main": true}
            {"Path": "example.com/sibling", "Main": true}
            {"Path": "example.com/direct", "Version": "v1.3.0"}
            {"Path": "example.com/indirect", "Version": "v1.1.0"}
            {"Path": "example.com/forked", "Version": "v1.4.0"}
            {"Path": "example.com/graph-only", "Version": "v0.21.0"}
            {"Path": "example.com/shared", "Version": "v1.5.0"}
            {"Path": "example.com/other", "Version": "v1.0.0"}
        "#};
        // Go leaves out the requirement of a version that a module of the workspace excludes, here
        // that of `demo` on `example.com/indirect`.
        let graph = indoc! {"
            example.com/demo example.com/direct@v1.0.0
            example.com/demo example.com/forked@v1.2.0
            example.com/sibling example.com/direct@v1.3.0
            example.com/sibling example.com/forked@v1.4.0
            example.com/sibling example.com/other@v1.0.0
            example.com/direct@v1.0.0 example.com/graph-only@v0.21.0
            example.com/direct@v1.0.0 example.com/shared@v1.0.0
            example.com/direct@v1.3.0 example.com/graph-only@v0.21.0
            example.com/other@v1.0.0 example.com/shared@v1.5.0
        "};

        assert_eq!(
            pins(r#""1.21""#, list, graph, Some("/work/go.work")).await?,
            [
                "example.com/direct v1.0.0 direct",
                "example.com/indirect v1.1.0",
                "example.com/fork v1.2.1 direct",
                "example.com/graph-only v0.21.0 >=v0.21.0 <=v0.21.0"
            ]
        );
        Ok(())
    }
}
