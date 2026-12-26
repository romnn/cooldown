use super::GO_ID;
use super::releases::{classify_quality, major_key_for_path};
use crate::gocmd::{GoModule, GoProject};
use crate::gomod::{self, GoModFacts};
use crate::modgraph::ModuleGraph;
use crate::proxy::GoProxy;
use cooldown_core::{
    DepScope, Dependency, LockStatus, LockVerifyReport, PackageId, PackageRegistry, Release,
    ReleaseOrder, Result, Version,
};

pub(super) async fn dependencies(
    go: &GoProject,
    registry_of: impl Fn(&str) -> Option<String>,
    scope: DepScope,
) -> Result<Vec<Dependency>> {
    let modules = go.list_modules().await?;
    let facts = gomod::from_json(&go.mod_edit_json().await?)?;
    let output = go.mod_graph().await?;
    let graph = ModuleGraph::of(&facts.path, &output);
    let deps = modules
        .iter()
        .filter_map(|module| dependency_of(module, &facts, &graph, &registry_of));
    Ok(deps
        .filter(|dep| dep.direct || scope == DepScope::Graph)
        .collect())
}

pub(super) async fn locked_release(proxy: &GoProxy, dep: &Dependency) -> Result<Release> {
    let time = proxy.published_at(&dep.package, &dep.current, &[]).await?;
    Ok(Release {
        version: dep.current.clone(),
        order: ReleaseOrder(Vec::new()),
        major: major_key_for_path(&dep.package.name),
        major_number: crate::semver::major_number(dep.current.as_str()),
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

/// The dependency of the project that `module` of `go list -m all` is, or `None` if it is none.
///
/// A module that `go.mod` does not require is only in the module graph: its `go.mod` was read
/// while selecting versions, but no package of it is compiled, its version follows the modules
/// that require it, and `go mod tidy` drops a requirement an upgrade would add for it.
/// So it is none when `go.mod` is known to require every module that provides a package (see
/// [`requires_every_build_module`](GoModFacts::requires_every_build_module)).
fn dependency_of(
    module: &GoModule,
    facts: &GoModFacts,
    graph: &ModuleGraph<'_>,
    registry_of: impl Fn(&str) -> Option<String>,
) -> Option<Dependency> {
    if module.main || module.is_local_replace() {
        return None;
    }
    // `go.mod` and the graph have a module under its own path, before any `replace`.
    let required = facts.requires.get(&module.path);
    if required.is_none() && facts.requires_every_build_module() {
        return None;
    }
    let own_version = graph.version(&module.path)?;
    let path = module.effective_path().to_string();
    let selected = module.effective_version()?;
    let (version, floor) = if module.replace_path.is_some() {
        (selected, graph.floor(&path))
    } else if graph.is_required(&path, selected) {
        // Another module of the workspace may require a newer version, which is that one's to judge.
        (own_version, graph.floor(&path))
    } else {
        // Only dependencies require the version the build has, so it is judged here, and held.
        (selected, Some(selected))
    };
    let registry = registry_of(&path);
    Some(Dependency {
        // A Go module's path *is* its global identity — OSV's `Go` ecosystem keys on it — so
        // origin is provable by construction, whatever proxy served the bytes.
        advisory_identity: Some(path.clone()),
        package: PackageId::new(GO_ID, path, registry),
        current: Version::new(version),
        current_quality: classify_quality(version),
        direct: required.is_some_and(|required| !required.indirect),
        artifacts: Vec::new(),
        graph_floor: floor.map(Version::new),
        // Go's module graph yields only a floor (MVS minimum); it does not impose an `==`-style
        // upper bound on a transitive module, so there is no ceiling to record.
        graph_ceiling: None,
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
    use color_eyre::eyre;
    use indoc::{formatdoc, indoc};

    /// A project with a scripted `go` that prints a fixed module graph and `go.mod`.
    struct ScriptedGraph {
        #[expect(dead_code, reason = "dropping the guard deletes the project directory")]
        directory: tempfile::TempDir,
        root: camino::Utf8PathBuf,
        go: Go,
    }

    /// The scripted graph: the main module, a direct requirement, an indirect requirement, a
    /// module only the graph holds, and a requirement replaced by a fork.
    /// `go_directive` is the `go.mod`'s `go` line (JSON).
    fn scripted_graph(go_directive: &str) -> eyre::Result<ScriptedGraph> {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir()?;
        let root = camino::Utf8PathBuf::from_path_buf(directory.path().to_path_buf())
            .map_err(|path| eyre::eyre!("non-UTF-8 path {}", path.display()))?;
        std::fs::write(
            root.join("list.json"),
            indoc! {r#"
                {"Path": "example.com/demo", "Main": true}
                {"Path": "example.com/direct", "Version": "v1.0.0"}
                {"Path": "example.com/indirect", "Version": "v1.1.0", "Indirect": true}
                {"Path": "example.com/graph-only", "Version": "v0.21.0", "Indirect": true}
                {"Path": "example.com/forked", "Version": "v1.2.0",
                 "Replace": {"Path": "example.com/fork", "Version": "v1.2.1"}}
            "#},
        )?;
        std::fs::write(
            root.join("graph.txt"),
            indoc! {"
                example.com/demo example.com/direct@v1.0.0
                example.com/demo example.com/indirect@v1.1.0
                example.com/demo example.com/forked@v1.2.0
                example.com/direct@v1.0.0 example.com/indirect@v1.0.0
                example.com/direct@v1.0.0 example.com/graph-only@v0.21.0
            "},
        )?;
        std::fs::write(
            root.join("gomod.json"),
            formatdoc! {r#"
                {{
                    "Module": {{"Path": "example.com/demo"}},
                    "Go": {go_directive},
                    "Require": [
                        {{"Path": "example.com/direct", "Version": "v1.0.0"}},
                        {{"Path": "example.com/indirect", "Version": "v1.1.0", "Indirect": true}},
                        {{"Path": "example.com/forked", "Version": "v1.2.0"}}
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
        Ok(ScriptedGraph {
            directory,
            root,
            go: Go::with_program(script.as_str()),
        })
    }

    /// Each dependency as `name version`, with the version it is held at, if any.
    async fn pins(graph: &ScriptedGraph) -> eyre::Result<Vec<String>> {
        let project = graph.go.project_in(&graph.root, None);
        let deps = dependencies(&project, |_| None, DepScope::Graph).await?;
        let pins = deps.into_iter().map(|dep| {
            let held = dep.graph_floor.map(|floor| format!(" >= {floor}"));
            let name = dep.package.name;
            format!("{name} {}{}", dep.current, held.unwrap_or_default())
        });
        Ok(pins.collect())
    }

    /// A pruned `go.mod` requires every module the build compiles, so a module only the graph
    /// holds is no dependency: nothing of it builds and `go mod tidy` drops any requirement on it.
    #[tokio::test]
    async fn a_module_go_mod_does_not_require_is_no_dependency() -> eyre::Result<()> {
        let graph = scripted_graph(r#""1.21""#)?;

        // The replaced requirement matches by its own path and is reported under the fork's.
        assert_eq!(
            pins(&graph).await?,
            [
                "example.com/direct v1.0.0",
                "example.com/indirect v1.1.0 >= v1.0.0",
                "example.com/fork v1.2.1"
            ]
        );
        Ok(())
    }

    /// Below `go 1.17`, `go.mod` does not name every module the build compiles, so every module of
    /// the graph stays a dependency.
    #[tokio::test]
    async fn every_module_stays_when_go_mod_may_not_list_the_build() -> eyre::Result<()> {
        for go_directive in [r#""1.16""#, "null"] {
            let graph = scripted_graph(go_directive)?;
            assert_eq!(
                pins(&graph).await?,
                [
                    "example.com/direct v1.0.0",
                    "example.com/indirect v1.1.0 >= v1.0.0",
                    "example.com/graph-only v0.21.0 >= v0.21.0",
                    "example.com/fork v1.2.1"
                ],
                "go {go_directive}"
            );
        }
        Ok(())
    }

    /// In a workspace `go list` prints the versions its modules get together.
    /// A module is judged at the version its own requirements lead to, unless the build has one
    /// that no `go.mod` requires, which would be judged nowhere.
    #[tokio::test]
    async fn a_workspace_module_is_judged_by_its_own_requirements() -> eyre::Result<()> {
        let graph = scripted_graph(r#""1.21""#)?;
        std::fs::write(
            graph.root.join("list.json"),
            indoc! {r#"
                {"Path": "example.com/demo", "Main": true}
                {"Path": "example.com/sibling", "Main": true}
                {"Path": "example.com/direct", "Version": "v1.3.0"}
                {"Path": "example.com/indirect", "Version": "v1.4.0"}
                {"Path": "example.com/forked", "Version": "v1.2.0",
                 "Replace": {"Path": "example.com/fork", "Version": "v1.2.1"}}
                {"Path": "example.com/other", "Version": "v1.0.0"}
            "#},
        )?;
        std::fs::write(
            graph.root.join("graph.txt"),
            indoc! {"
                example.com/demo example.com/direct@v1.0.0
                example.com/demo example.com/indirect@v1.1.0
                example.com/demo example.com/forked@v1.2.0
                example.com/sibling example.com/direct@v1.3.0
                example.com/sibling example.com/other@v1.0.0
                example.com/other@v1.0.0 example.com/indirect@v1.4.0
            "},
        )?;

        assert_eq!(
            pins(&graph).await?,
            [
                "example.com/direct v1.0.0",
                "example.com/indirect v1.4.0 >= v1.4.0",
                "example.com/fork v1.2.1"
            ]
        );
        Ok(())
    }
}
