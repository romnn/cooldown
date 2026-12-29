use super::releases::{build_releases, classify_kind, classify_quality, major_key_for_path};
use super::*;
use crate::proxy::ProxySettings;
use camino::Utf8PathBuf;
use color_eyre::eyre;
use cooldown_core::{
    CandidateScope, Change, CoreError, Dependency, MajorKey, PackageId, Plan, RawRelease,
    ReleaseQuality, UpdateKind, Version,
};
use cooldown_registry::{HttpOptions, SharedHttp};
use indoc::{formatdoc, indoc, writedoc};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[test]
fn advisory_mapping_matches_osv() {
    let cache = tempfile::tempdir().expect("cache");
    let tool =
        GoTool::from_http(SharedHttp::new(cache.path(), HttpOptions::default()).expect("http"));
    assert_eq!(tool.capabilities().advisory_ecosystem, Some("Go"));
    assert_eq!(tool.advisory_version("0.31.0"), "v0.31.0");
    assert_eq!(tool.advisory_version("v0.31.0"), "v0.31.0");
}

struct TestServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl TestServer {
    fn new(routes: HashMap<String, (u16, &'static str)>) -> Self {
        Self::spawn(routes, None)
    }

    fn new_with_delay(
        routes: HashMap<String, (u16, &'static str)>,
        path: &'static str,
        delay: Duration,
    ) -> Self {
        Self::spawn(routes, Some((path, delay)))
    }

    fn spawn(
        routes: HashMap<String, (u16, &'static str)>,
        delayed_response: Option<(&'static str, Duration)>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let addr = listener.local_addr().expect("local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok(_) if stop_thread.load(Ordering::Relaxed) => break,
                    Ok((mut stream, _)) => {
                        let mut request_line = String::new();
                        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                        let _ = reader.read_line(&mut request_line);
                        let path = request_line
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("/")
                            .to_string();
                        if let Some((delayed_path, delay)) = delayed_response
                            && path == delayed_path
                        {
                            thread::sleep(delay);
                        }
                        let (status, body) =
                            routes.get(&path).copied().unwrap_or((404, "not found"));
                        let reason = match status {
                            200 => "OK",
                            500 => "Internal Server Error",
                            _ => "Not Found",
                        };
                        let _ = writedoc! {stream, "
                            HTTP/1.1 {status} {reason}\r
                            Content-Length: {}\r
                            Connection: close\r
                            \r
                            {body}", body.len()};
                        let _ = stream.flush();
                    }
                    Err(_) => break,
                }
            }
        });
        TestServer {
            base_url: format!("http://{addr}"),
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(self.base_url.trim_start_matches("http://"));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn rr(version: &str, published_at: Option<&str>) -> RawRelease {
    RawRelease {
        version: Version::new(version),
        published_at: published_at.map(|value| value.parse().unwrap()),
        yanked: false,
        artifacts: Vec::new(),
    }
}

#[test]
fn quality_classification() {
    assert_eq!(classify_quality("v1.2.3"), ReleaseQuality::Stable);
    assert_eq!(classify_quality("v1.2.3-rc1"), ReleaseQuality::Prerelease);
    assert_eq!(
        classify_quality("v3.0.0+incompatible"),
        ReleaseQuality::Incompatible
    );
    assert_eq!(
        classify_quality("v3.0.0-rc.1+incompatible"),
        ReleaseQuality::Prerelease
    );
    assert_eq!(
        classify_quality("v0.0.0-20191109021931-daa7c04131f5"), // spellcheck:ignore-line
        ReleaseQuality::Pseudo
    );
}

#[test]
fn kind_classification() {
    assert_eq!(classify_kind("v1.2.3", "v1.2.4"), Some(UpdateKind::Patch));
    assert_eq!(classify_kind("v1.2.3", "v1.3.0"), Some(UpdateKind::Minor));
    assert_eq!(classify_kind("v1.2.3", "v2.0.0"), Some(UpdateKind::Major));
    assert_eq!(
        classify_kind("v1.2.3", "v3.0.0+incompatible"),
        Some(UpdateKind::Major)
    );
}

#[test]
fn major_key_is_per_path() {
    assert_eq!(
        major_key_for_path("example.com/foo"),
        MajorKey(String::new())
    );
    assert_eq!(
        major_key_for_path("example.com/foo/v2"),
        MajorKey("/v2".into())
    );
}

#[test]
fn build_releases_orders_dedupes_and_tags() {
    let raw = vec![
        (
            "example.com/foo".to_string(),
            rr("v1.1.0", Some("2026-02-01T00:00:00Z")),
        ),
        (
            "example.com/foo".to_string(),
            rr("v1.0.0", Some("2026-01-01T00:00:00Z")),
        ),
        (
            "example.com/foo".to_string(),
            rr("v1.1.0", Some("2026-02-01T00:00:00Z")),
        ),
        (
            "example.com/foo/v2".to_string(),
            rr("v2.0.0", Some("2026-03-01T00:00:00Z")),
        ),
        ("example.com/foo".to_string(), rr("not-semver", None)),
    ];
    let releases = build_releases("v1.0.0", raw);
    let versions: Vec<&str> = releases
        .iter()
        .map(|release| release.version.as_str())
        .collect();
    assert_eq!(
        versions,
        vec!["v1.0.0", "v1.1.0", "v2.0.0"],
        "sorted + deduped + invalid dropped"
    );
    assert!(releases[0].order < releases[1].order && releases[1].order < releases[2].order);
    assert_eq!(releases[2].major, MajorKey("/v2".into()));
    assert_eq!(releases[1].kind_from_current, Some(UpdateKind::Minor));
    assert_eq!(releases[2].kind_from_current, Some(UpdateKind::Major));
}

#[test]
fn build_releases_applies_go_incompatible_rule() {
    // A module-aware pin (a compatible, go.mod-bearing v0.x version like k8s.io/client-go) must
    // never see a bare `+incompatible` tag as a candidate: `go list -m -versions` hides the ancient
    // v11.0.0+incompatible because client-go adopted go.mod, so cooldown must too.
    let compatible = vec![
        (
            "k8s.io/client-go".to_string(),
            rr("v0.36.1", Some("2026-01-01T00:00:00Z")),
        ),
        (
            "k8s.io/client-go".to_string(),
            rr("v0.36.2", Some("2026-02-01T00:00:00Z")),
        ),
        (
            "k8s.io/client-go".to_string(),
            rr("v11.0.0+incompatible", Some("2018-01-01T00:00:00Z")),
        ),
    ];
    let compatible = build_releases("v0.36.1", compatible);
    let versions: Vec<&str> = compatible
        .iter()
        .map(|release| release.version.as_str())
        .collect();
    assert_eq!(
        versions,
        vec!["v0.36.1", "v0.36.2"],
        "a compatible pin drops the bare +incompatible tag"
    );

    // A pin already on the `+incompatible` line (github.com/docker/cli has no go.mod) keeps moving
    // within it — Go lists and selects the higher `+incompatible` patch.
    let incompatible = vec![
        (
            "github.com/docker/cli".to_string(),
            rr("v29.5.2+incompatible", Some("2026-01-01T00:00:00Z")),
        ),
        (
            "github.com/docker/cli".to_string(),
            rr("v29.5.3+incompatible", Some("2026-02-01T00:00:00Z")),
        ),
    ];
    let incompatible = build_releases("v29.5.2+incompatible", incompatible);
    let versions: Vec<&str> = incompatible
        .iter()
        .map(|release| release.version.as_str())
        .collect();
    assert_eq!(
        versions,
        vec!["v29.5.2+incompatible", "v29.5.3+incompatible"],
        "an +incompatible pin keeps the +incompatible line"
    );
}

#[test]
fn old_import_path_for_cross_major() {
    let change = Change {
        package: PackageId::new(GO_ID, "example.com/foo/v2", None),
        from: Version::new("v1.5.0"),
        to: Version::new("v2.0.0"),
        kind: UpdateKind::Major,
        downgrade: false,
        direct: true,
        members: Vec::new(),
    };
    assert_eq!(
        crate::mutation::old_import_path(&change),
        Some("example.com/foo".to_string())
    );

    let change3 = Change {
        package: PackageId::new(GO_ID, "example.com/foo/v3", None),
        from: Version::new("v2.3.0"),
        to: Version::new("v3.0.0"),
        kind: UpdateKind::Major,
        downgrade: false,
        direct: true,
        members: Vec::new(),
    };
    assert_eq!(
        crate::mutation::old_import_path(&change3),
        Some("example.com/foo/v2".to_string())
    );
}

#[test]
fn old_import_path_for_cross_major_downgrade() {
    // `fix --major` rolling /v3 back to /v2: the old path is derived from `from`'s major, the new
    // path is the rewritten package name.
    let to_v2 = Change {
        package: PackageId::new(GO_ID, "example.com/foo/v2", None),
        from: Version::new("v3.0.1"),
        to: Version::new("v2.9.0"),
        kind: UpdateKind::Major,
        downgrade: false,
        direct: true,
        members: Vec::new(),
    };
    assert_eq!(
        crate::mutation::old_import_path(&to_v2),
        Some("example.com/foo/v3".to_string())
    );

    // /v2 back to the v1 base path: the rewritten package name carries no `/vN` suffix, but the old
    // `/v2` imports must still be rewritten to the base — the case the old `path_major.is_empty()`
    // guard wrongly skipped.
    let to_v1 = Change {
        package: PackageId::new(GO_ID, "example.com/foo", None),
        from: Version::new("v2.0.1"),
        to: Version::new("v1.9.0"),
        kind: UpdateKind::Major,
        downgrade: false,
        direct: true,
        members: Vec::new(),
    };
    assert_eq!(
        crate::mutation::old_import_path(&to_v1),
        Some("example.com/foo/v2".to_string())
    );

    // A same-major downgrade changes no import path (old == new).
    let same_major = Change {
        package: PackageId::new(GO_ID, "example.com/foo/v2", None),
        from: Version::new("v2.0.1"),
        to: Version::new("v2.0.0"),
        kind: UpdateKind::Patch,
        downgrade: false,
        direct: true,
        members: Vec::new(),
    };
    assert_eq!(crate::mutation::old_import_path(&same_major), None);
}

fn dep(name: &str, current: &str) -> Dependency {
    Dependency {
        package: PackageId::new(GO_ID, name, None),
        advisory_identity: Some(name.to_string()),
        current: Version::new(current),
        current_quality: classify_quality(current),
        direct: true,
        artifacts: Vec::new(),
        graph_floor: None,
        graph_ceiling: None,
        declared_bound: None,
        members: Vec::new(),
        pinned: false,
        hold_edges: Vec::new(),
    }
}

#[test]
fn mutation_journal_restore_reverts_import_rewrites_and_removes_created_go_sum() -> eyre::Result<()>
{
    let repo = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(repo.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let manifest = root.join("go.mod");
    let source = root.join("main.go");
    std::fs::write(
        &manifest,
        indoc! {"
        module example.com/demo

        go 1.24
    "},
    )?;
    std::fs::write(
        &source,
        indoc! {r#"
        package main

        import "example.com/foo"
    "#},
    )?;
    // The journal is captured without a workspace: `GoTool::mutation_journal` would ask a real
    // `go` for one.
    let journal = mutation::mutation_journal(
        &root,
        &Plan {
            changes: vec![Change {
                package: PackageId::new(GO_ID, "example.com/foo/v2", None),
                from: Version::new("v1.0.0"),
                to: Version::new("v2.0.0"),
                kind: UpdateKind::Major,
                downgrade: false,
                direct: true,
                members: Vec::new(),
            }],
            rewrite: cooldown_core::RewriteMode::default(),
            ..Plan::default()
        },
        None,
    )?;
    std::fs::write(
        &source,
        indoc! {r#"
        package main

        import "example.com/foo/v2"
    "#},
    )?;
    std::fs::write(root.join("go.sum"), "generated")?;

    journal.restore()?;
    assert_eq!(
        std::fs::read_to_string(&source)?,
        indoc! {r#"
            package main

            import "example.com/foo"
        "#}
    );
    assert!(!root.join("go.sum").exists());
    Ok(())
}

#[cfg(unix)]
fn workspace_tool(workspace: &camino::Utf8Path) -> eyre::Result<(GoTool, Project)> {
    use std::os::unix::fs::PermissionsExt as _;

    let root = workspace.join("app");
    std::fs::create_dir_all(&root)?;
    std::fs::write(root.join("go.mod"), "module example.com/app\n")?;
    let work = workspace.join("go.work");
    std::fs::write(
        &work,
        indoc! {"
        go 1.24.0

        use ./app
    "},
    )?;
    let script = workspace.join("go");
    std::fs::write(
        &script,
        indoc::formatdoc! {r#"
            #!/bin/sh
            case "$*" in
              "env GOWORK") cat "{reported}" ;;
              "work edit -json {work}") cat "{listed}" ;;
              "list -m -json all")
                echo "go: proxy unreachable" >&2
                exit 1 ;;
              "mod tidy -diff")
                echo "$GOWORK" >> probes
                if test -f diff; then
                  echo "diff current/go.mod tidy/go.mod"
                else
                  echo "go: proxy unreachable" >&2
                fi
                exit 1 ;;
              *) exit 1 ;;
            esac
        "#, reported = workspace.join("reported"), listed = workspace.join("listed")},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    let http = SharedHttp::new(workspace.as_std_path(), HttpOptions::default())?;
    let tool = GoTool {
        go: Go::new(false).with_program(script.as_str()),
        ..GoTool::from_http(http)
    };
    let project = Project {
        manifest: root.join("go.mod"),
        root,
        kind: GO_ID,
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };

    Ok((tool, project))
}

/// The workspace `go env GOWORK` reports is both the shared file a run leases and the one the
/// mutation journal covers, unless it does not list the module or `GOWORK=off` disables it.
#[cfg(unix)]
#[tokio::test]
async fn the_reported_workspace_is_leased_and_journaled() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let workspace = Utf8PathBuf::from_path_buf(std::fs::canonicalize(directory.path())?)
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let (tool, project) = workspace_tool(&workspace)?;
    let work = workspace.join("go.work");

    // A workspace with the module, also behind a `..` that `go` drops with the link before it
    let elsewhere = tempfile::tempdir()?;
    std::os::unix::fs::symlink(elsewhere.path(), workspace.join("link"))?;
    std::fs::write(workspace.join("reported"), format!("{work}\n"))?;
    for module in ["./app", "./link/../app"] {
        let listed =
            format!(r#"{{"Use": [{{"DiskPath": "./other"}}, {{"DiskPath": "{module}"}}]}}"#);
        std::fs::write(workspace.join("listed"), listed)?;
        assert_eq!(
            tool.shared_write_files(&project).await?,
            std::slice::from_ref(&work)
        );
        let journal = tool.mutation_journal(&project, &Plan::default()).await?;
        assert_eq!(journal.shared_files().collect::<Vec<_>>(), [work.as_path()]);
    }

    // A workspace of other modules, one of none, and workspace mode turned off
    for (reported, listed) in [
        (work.as_str(), r#"{"Use": [{"DiskPath": "./other"}]}"#),
        (work.as_str(), r#"{"Use": null}"#),
        ("off", ""),
    ] {
        std::fs::write(workspace.join("reported"), reported)?;
        std::fs::write(workspace.join("listed"), listed)?;
        assert_eq!(
            tool.shared_write_files(&project).await?,
            Vec::<Utf8PathBuf>::new(),
            "{reported} with {listed}"
        );
        let journal = tool.mutation_journal(&project, &Plan::default()).await?;
        assert_eq!(journal.shared_files().count(), 0);
        tool.check_update(&project).await?;
    }
    assert!(!project.root.join("probes").exists());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_workspace_update_accepts_a_tidy_diff_but_stops_on_a_failed_probe() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let workspace = Utf8PathBuf::from_path_buf(std::fs::canonicalize(directory.path())?)
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let (tool, project) = workspace_tool(&workspace)?;
    let work = workspace.join("go.work");
    std::fs::write(workspace.join("reported"), work.as_str())?;
    std::fs::write(
        workspace.join("listed"),
        r#"{"Use":[{"DiskPath":"./app"}]}"#,
    )?;

    // A network error must not be blamed on a missing sibling.
    let error = tool.check_update(&project).await.expect_err("tidy failed");
    assert!(matches!(error, cooldown_core::CoreError::UnverifiedLock(_)));
    assert!(error.to_string().contains("go: proxy unreachable"));
    assert!(
        error
            .to_string()
            .contains("If you import an unpublished sibling")
    );

    let go = tool.go.project(&project.root).await?;
    let error = graph::dependencies(&go, |_| None, DepScope::Graph)
        .await
        .expect_err("go list failed");
    assert!(error.to_string().contains("go: proxy unreachable"));
    assert!(!error.to_string().contains("sibling"));

    // An update can repair a real diff.
    std::fs::write(project.root.join("diff"), "")?;
    tool.check_update(&project).await?;
    let report = tool.verify_lock_current(&project).await?;
    assert_eq!(report.status, cooldown_core::LockStatus::Stale);

    Ok(())
}

/// An edit to `go.mod` or `go.sum` saved while `go` looks up versions outlives the lookup, which
/// removes its own copies and nothing else.
#[cfg(unix)]
#[tokio::test]
async fn an_edit_saved_during_the_version_lookup_is_kept() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().join("app"))
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    std::fs::create_dir(&root)?;
    std::fs::write(root.join("go.mod"), "module example.com/app\n")?;
    // The scripted `go` records a checksum beside the copy, as `go` does, and stands in for
    // whoever edits `go.mod` and saves the project's first `go.sum` meanwhile.
    let script = root.with_file_name("go");
    std::fs::write(
        &script,
        indoc! {r#"
            #!/bin/sh
            case "$*" in
              "env GOWORK") ;;
              "env -json GOPROXY GONOPROXY GOSUMDB")
                echo '{"GOPROXY":"off","GONOPROXY":"","GOSUMDB":"off"}' ;;
              "mod edit -json") echo '{}' ;;
              "list -m -json all")
                echo '{"Path":"example.com/dep","Version":"v1.0.0"}' ;;
              *-modfile=*)
                for argument; do
                  case "$argument" in
                    -modfile=*) copy="${argument#-modfile=}" ;;
                  esac
                done
                echo "example.com/dep v1.1.0 h1:looked-up" >> "${copy%.mod}.sum"
                echo "// saved meanwhile" >> go.mod
                echo "example.com/dep v1.0.0 h1:saved" > go.sum
                echo '{"Path":"example.com/dep","Versions":["v1.0.0","v1.1.0"]}' ;;
              *) exit 1 ;;
            esac
        "#},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;

    let go = Go::new(false).with_program(script.as_str());
    let lister = go.version_lister(&root).await?;
    let versions = lister.versions(&lister.graph, directory.path()).await?;

    assert_eq!(
        versions,
        HashMap::from([(
            "example.com/dep".to_string(),
            Some(vec!["v1.0.0".to_string(), "v1.1.0".to_string()])
        )])
    );
    assert_eq!(
        std::fs::read_to_string(root.join("go.mod"))?,
        indoc! {"
            module example.com/app
            // saved meanwhile
        "}
    );
    assert_eq!(
        std::fs::read_to_string(root.join("go.sum"))?,
        "example.com/dep v1.0.0 h1:saved\n"
    );
    let mut files: Vec<_> = std::fs::read_dir(&root)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<_, _>>()?;
    files.sort();
    assert_eq!(files, ["go.mod", "go.sum"]);
    Ok(())
}

#[tokio::test]
async fn releases_skip_cross_major_probe_when_scope_is_current_major_only() {
    let routes = HashMap::from([
        ("/example.com/mod/@v/list".to_string(), (200, "v1.0.0\n")),
        (
            "/example.com/mod/@v/v1.0.0.info".to_string(),
            (200, r#"{"Version":"v1.0.0","Time":"2026-01-01T00:00:00Z"}"#),
        ),
        (
            "/example.com/mod/v2/@v/list".to_string(),
            (500, "cross-major probe should be skipped"),
        ),
    ]);
    let server = TestServer::new(routes);
    let proxied = ProxyFixture::new(&server, HttpOptions::default()).expect("proxy fixture");

    let releases = proxied
        .releases(
            &dep("example.com/mod", "v1.0.0"),
            CandidateScope::CurrentMajorOnly,
        )
        .await
        .expect("same-major release fetch");
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].version.as_str(), "v1.0.0");
}

/// A preview's copy has the workspace file and every directory that the module, a sibling or the
/// workspace names by a relative path, whether or not the build uses it now.
#[cfg(unix)]
#[tokio::test]
async fn what_go_reads_beside_a_module_is_named_by_its_files() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    let base = Utf8PathBuf::from_path_buf(std::fs::canonicalize(directory.path())?)
        .map_err(|path| eyre::eyre!("non-UTF-8 path {}", path.display()))?;
    let replace = |to: &str| {
        format!(r#"{{"Replace": [{{"Old": {{"Path": "example.com/x"}}, "New": {to}}}]}}"#)
    };
    for (name, go_mod) in [
        ("app", replace(r#"{"Path": "../from-app"}"#)),
        ("sibling", replace(r#"{"Path": "../from-sibling"}"#)),
        ("from-app", String::new()),
        ("from-sibling", String::new()),
        ("from-work", String::new()),
        ("unrelated", String::new()),
    ] {
        std::fs::create_dir(base.join(name))?;
        std::fs::write(base.join(name).join("go.mod.json"), go_mod)?;
    }
    let work = base.join("go.work");
    std::fs::write(&work, "")?;
    std::fs::write(base.join("go.work.sum"), "")?;
    let script = base.join("go");
    std::fs::write(
        &script,
        indoc::formatdoc! {r#"
            #!/bin/sh
            case "$*" in
              "env GOWORK") echo {work} ;;
              "work edit -json {work}") cat <<'EOF' ;;
            {{
              "Use": [{{"DiskPath": "./app"}}, {{"DiskPath": "./sibling"}},
                      {{"DiskPath": "{base}/unrelated"}}],
              "Replace": [
                {{"Old": {{"Path": "example.com/a"}}, "New": {{"Path": "./from-work"}}}},
                {{"Old": {{"Path": "example.com/b"}}, "New": {{"Path": "./missing"}}}},
                {{"Old": {{"Path": "example.com/c"}},
                  "New": {{"Path": "unrelated", "Version": "v1.0.0"}}}}
              ]
            }}
            EOF
              "mod edit -json") cat go.mod.json ;;
              *) exit 1 ;;
            esac
        "#},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;

    let go = Go::new(false).with_program(script.as_str());
    let beside = go.beside(&base.join("app")).await?;

    assert_eq!(
        beside,
        [
            "go.work.sum",
            "go.work",
            "from-app",
            "from-sibling",
            "from-work",
            "sibling"
        ]
        .map(|name| base.join(name))
    );
    Ok(())
}

/// Go's effective settings decide which proxy is asked for a module: the one `go env` names, and
/// none for a module `GONOPROXY` covers, whose path never reaches a proxy.
#[cfg(unix)]
#[tokio::test]
async fn the_proxies_go_env_names_are_asked_and_none_for_a_private_module() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    // The proxy answers for the private module too, so a question about it would show in the result.
    let info = r#"{"Version":"v1.0.0","Time":"2026-01-01T00:00:00Z"}"#;
    let server = TestServer::new(HashMap::from(
        [
            ("/example.com/public/@v/v1.0.0.info", info),
            ("/example.com/public/v2/@v/list", "v2.1.0\n"),
            ("/example.com/public/v2/@v/v2.1.0.info", info),
            ("/corp.example/secret/v2/@v/v2.0.0.info", info),
            ("/corp.example/secret/v2/@v/list", "v2.0.0\nv2.1.0\n"),
            ("/corp.example/secret/v2/@v/v2.1.0.info", info),
            ("/corp.example/secret/v3/@v/list", "v3.0.0\n"),
            ("/corp.example/secret/v3/@v/v3.0.0.info", info),
        ]
        .map(|(path, body)| (path.to_string(), (200, body))),
    ));
    let directory = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let script = root.join("go");
    // `GONOPROXY` names one major of the private module, whose other majors are no less private.
    std::fs::write(
        &script,
        formatdoc! {r#"
            #!/bin/sh
            case "$*" in
              "env -json GOPROXY GONOPROXY GOSUMDB")
                echo '{{"GOPROXY":"{proxy},direct","GONOPROXY":"corp.example/secret/v2","GOSUMDB":"off"}}' ;;
              "env GOWORK") ;;
              "mod graph")
                echo 'example.com/app example.com/public@v1.0.0'
                echo 'example.com/app corp.example/secret/v2@v2.0.0' ;;
              "mod edit -json")
                echo '{{"Go":"1.16","Require":[{{"Path":"example.com/public","Version":"v1.0.0"}},'
                echo '{{"Path":"corp.example/secret/v2","Version":"v2.0.0"}}]}}' ;;
              "list -m -json all")
                echo '{{"Path":"example.com/public","Version":"v1.0.0"}}'
                echo '{{"Path":"corp.example/secret/v2","Version":"v2.0.0"}}' ;;
              "list -m -e -versions "*example.com/public/v2)
                echo '{{"Path":"example.com/public/v2","Versions":["v2.1.0"]}}' ;;
              "list -m -e -versions "*)
                echo '{{"Path":"example.com/public","Versions":["v1.0.0"]}}'
                echo '{{"Path":"corp.example/secret/v2","Versions":["v2.0.0"]}}' ;;
              *) exit 1 ;;
            esac
        "#, proxy = server.base_url},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    std::fs::write(root.join("go.mod"), "")?;
    let cache = tempfile::tempdir()?;
    let tool = GoTool {
        go: Go::new(false).with_program(script.as_str()),
        ..GoTool::from_http(SharedHttp::new(cache.path(), HttpOptions::default())?)
    };
    let project = Project {
        manifest: root.join("go.mod"),
        root,
        kind: GO_ID,
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    };
    let fetch = FetchContext {
        project: &project,
        artifacts: cooldown_core::ArtifactScope::Environment,
        batch: None,
    };

    let mut found = Vec::new();
    for dep in tool.dependencies(&project, DepScope::Graph).await? {
        let locked = tool.locked_release(&dep, &fetch).await?;
        let releases = tool
            .releases(&dep, &fetch, CandidateScope::AllowCrossMajor)
            .await?;
        found.push((
            dep.package.name,
            dep.package.registry,
            locked.published_at.is_some(),
            releases
                .iter()
                .any(|release| release.version != dep.current),
        ));
    }

    // Only the public module has a publish time and another version, its next major.
    assert_eq!(
        found,
        [
            ("corp.example/secret/v2".to_string(), None, false, false),
            (
                "example.com/public".to_string(),
                Some("127.0.0.1".to_string()),
                true,
                true
            ),
        ]
    );
    Ok(())
}

/// A missing v3 between an unanswered v2 and a real v4 is only one confirmed gap.
/// The two gaps after v4 end the search before v7.
#[tokio::test]
async fn an_unanswered_major_does_not_hide_a_later_release() -> eyre::Result<()> {
    let module = "example.com/sedge";
    let mut routes = declaring_routes(module, &[("v1.0.0", Some(module))]);
    routes.insert(format!("/{module}/v2/@v/list"), (500, "try again"));
    for (path, version) in [
        ("example.com/sedge/v4", "v4.0.0"),
        ("example.com/sedge/v7", "v7.0.0"),
    ] {
        routes.extend(declaring_routes(path, &[(version, Some(path))]));
    }
    let server = TestServer::new(routes);
    // Exercise discovery without spending the HTTP retry budget on the deliberate 500.
    let proxied = ProxyFixture::new(
        &server,
        HttpOptions {
            retry_for: Duration::ZERO,
            ..HttpOptions::default()
        },
    )?;
    let scope = CandidateScope::AllowCrossMajor;
    let v4 = "example.com/sedge/v4";
    // Go can list both paths in one project.
    // The same gap affects the upward search from v1 and the downward search from v4.
    for locked in [
        dep(module, "v1.0.0"),
        dep(v4, "v4.0.0"),
        dep(module, "v1.0.0"),
    ] {
        let releases = proxied.releases(&locked, scope).await?;
        assert_eq!(release_versions(&releases), ["v1.0.0", "v4.0.0"]);
    }
    let gaps = proxied.unanswered.lock();
    assert_eq!(gaps.len(), 2);
    for name in [module, v4] {
        assert!(!gaps[name].out_of_time);
        assert_eq!(
            gaps[name].paths,
            BTreeSet::from(["example.com/sedge/v2".to_string()])
        );
    }
    Ok(())
}

/// The listener never replies.
#[tokio::test(start_paused = true)]
async fn older_majors_that_hang_leave_newer_ones_their_ten_seconds() -> eyre::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let cache = tempfile::tempdir()?;
    let proxy = client(&format!("http://{}", listener.local_addr()?), &cache, false)?;
    let module = "example.com/elm/v3";
    let unanswered = UnansweredMajors::default();
    let start = tokio::time::Instant::now();
    let majors = releases::other_majors(&proxy, module, &unanswered).await?;
    assert_eq!(start.elapsed(), Duration::from_secs(20));
    assert!(majors.is_empty(), "{majors:?}");
    let gaps = unanswered.lock();
    assert!(gaps[module].out_of_time);
    let asked = ["elm", "elm/v2", "elm/v4", "elm/v5"].map(|path| format!("example.com/{path}"));
    assert_eq!(gaps[module].paths, BTreeSet::from(asked));
    Ok(())
}

#[tokio::test]
async fn releases_do_not_fetch_info_for_versions_older_than_the_current_pin() {
    // The `.info` route for the below-current tag returns 500: if release fetching ever requested a
    // publish time for a version older than the current pin, that stray request would surface as a
    // transient error and fail the call. A clean result proves only the pin and newer versions are
    // timed — the fix that keeps a many-versioned module (e.g. the Azure SDK) from bursting the proxy
    // with one `.info` per historical tag.
    let routes = HashMap::from([
        (
            "/example.com/mod/@v/list".to_string(),
            (
                200,
                indoc! {"
                v1.0.0
                v1.2.0
                v1.3.0
            "},
            ),
        ),
        (
            "/example.com/mod/@v/v1.0.0.info".to_string(),
            (500, "below-current version must not be timed"),
        ),
        (
            "/example.com/mod/@v/v1.2.0.info".to_string(),
            (200, r#"{"Version":"v1.2.0","Time":"2026-01-01T00:00:00Z"}"#),
        ),
        (
            "/example.com/mod/@v/v1.3.0.info".to_string(),
            (200, r#"{"Version":"v1.3.0","Time":"2026-02-01T00:00:00Z"}"#),
        ),
    ]);
    let server = TestServer::new(routes);
    let proxied = ProxyFixture::new(&server, HttpOptions::default()).expect("proxy fixture");

    let releases = proxied
        .releases(
            &dep("example.com/mod", "v1.2.0"),
            CandidateScope::CurrentMajorOnly,
        )
        .await
        .expect("below-current versions must not be timed");

    let versions: Vec<&str> = releases.iter().map(|r| r.version.as_str()).collect();
    assert_eq!(versions, vec!["v1.0.0", "v1.2.0", "v1.3.0"]);
    // The below-current tag is present (so ordering holds) but carries no publish time.
    let older = releases
        .iter()
        .find(|r| r.version.as_str() == "v1.0.0")
        .expect("older release present");
    assert!(older.published_at.is_none());
    let newer = releases
        .iter()
        .find(|r| r.version.as_str() == "v1.3.0")
        .expect("newer release present");
    assert!(newer.published_at.is_some());
}

#[tokio::test]
async fn releases_discover_lower_major_paths_for_cross_major_downgrade() {
    // A /v2 module under `--major`: discovery walks DOWN to the v1 base path so `fix` can roll a
    // too-fresh pin back across the major boundary. The upward probes find nothing (empty lists).
    let routes = HashMap::from([
        ("/example.com/mod/v2/@v/list".to_string(), (200, "v2.0.0\n")),
        (
            "/example.com/mod/v2/@v/v2.0.0.info".to_string(),
            (200, r#"{"Version":"v2.0.0","Time":"2026-03-01T00:00:00Z"}"#),
        ),
        ("/example.com/mod/v3/@v/list".to_string(), (200, "")),
        ("/example.com/mod/v4/@v/list".to_string(), (200, "")),
        ("/example.com/mod/@v/list".to_string(), (200, "v1.9.0\n")),
        (
            "/example.com/mod/@v/v1.9.0.info".to_string(),
            (200, r#"{"Version":"v1.9.0","Time":"2026-01-01T00:00:00Z"}"#),
        ),
    ]);
    // Discovery must tolerate ordinary scheduling delays below its production timeout.
    let server = TestServer::new_with_delay(
        routes,
        "/example.com/mod/@v/list",
        Duration::from_millis(250),
    );
    let proxied = ProxyFixture::new(&server, HttpOptions::default()).expect("proxy fixture");

    let releases = proxied
        .releases(
            &dep("example.com/mod/v2", "v2.0.0"),
            CandidateScope::AllowCrossMajor,
        )
        .await
        .expect("cross-major downgrade discovery");

    let versions: Vec<&str> = releases.iter().map(|r| r.version.as_str()).collect();
    assert!(
        versions.contains(&"v1.9.0"),
        "the lower-major downgrade candidate is discovered: {versions:?}"
    );
    assert!(
        versions.contains(&"v2.0.0"),
        "the current pin is present: {versions:?}"
    );
    // The lower-major candidate is attributed to the v1 base path (an empty path-major).
    let v1 = releases
        .iter()
        .find(|r| r.version.as_str() == "v1.9.0")
        .expect("v1.9.0 present");
    assert_eq!(v1.major.0, "");
}

/// A client of `url` over the HTTP cache in `cache`.
fn client(url: &str, cache: &tempfile::TempDir, offline: bool) -> Result<GoProxy> {
    let options = HttpOptions {
        offline,
        ..HttpOptions::default()
    };
    let settings = ProxySettings {
        goproxy: url.to_string(),
        gonoproxy: String::new(),
    };
    Ok(GoProxy::new(
        SharedHttp::new(cache.path(), options)?,
        settings,
    ))
}

/// Only Go knows which versions of a module are retracted. A proxy lists them all, so without Go's
/// answer the module stays where it is.
#[tokio::test]
async fn the_list_of_a_proxy_offers_no_version_that_go_does_not_name() -> eyre::Result<()> {
    let module = "example.com/fern";
    let own = Some(module);
    let server = TestServer::new(declaring_routes(
        module,
        &[("v1.0.0", own), ("v1.1.0", own)],
    ));
    let fixture = ProxyFixture::new(&server, HttpOptions::default())?;
    let locked = dep(module, "v1.0.0");
    for (native, unlisted) in [(Some(Vec::new()), false), (None, true)] {
        let (proxy, gaps) = (&fixture.proxy, &fixture.unanswered);
        let lists = vec![listed(module, native.clone())];
        let releases = releases::releases(proxy, &locked, lists, gaps).await?;
        assert_eq!(release_versions(&releases), ["v1.0.0"]);
        let reported = gaps.lock().get(module).is_some_and(|gaps| gaps.unlisted);
        assert_eq!(reported, unlisted, "{native:?}");
    }
    Ok(())
}

/// An offline run needs the module's own list, dates and declarations.
/// An uncached answer for another major leaves a gap but keeps the known releases.
#[tokio::test]
async fn offline_releases_come_from_the_cached_list() -> eyre::Result<()> {
    let module = "example.com/fern";
    let own = Some(module);
    let server = TestServer::new(declaring_routes(
        module,
        &[("v1.0.0", own), ("v1.1.0", own), ("v1.2.0", own)],
    ));
    let cache = tempfile::tempdir()?;
    let online = client(&server.base_url, &cache, false)?;
    let offline = client(&server.base_url, &cache, true)?;
    let scope = CandidateScope::AllowCrossMajor;
    let locked = dep(module, "v1.1.0");
    let unanswered = UnansweredMajors::default();
    let native = || ["v1.0.0", "v1.1.0", "v1.2.0"].map(str::to_string).to_vec();
    let candidates =
        async || proxied_releases(&offline, &locked, native(), scope, &unanswered).await;

    // Warm one answer at a time so each failure identifies the missing file.
    online.info(module, "v1.1.0").await?;
    std::assert_matches!(
        candidates().await,
        Err(CoreError::OfflineMiss(url)) if url.ends_with("v1.2.0.info")
    );
    online.info(module, "v1.2.0").await?;
    std::assert_matches!(
        candidates().await,
        Err(CoreError::OfflineMiss(url)) if url.ends_with("v1.1.0.mod")
    );
    online.declared_path(module, "v1.1.0").await?;
    std::assert_matches!(
        candidates().await,
        Err(CoreError::OfflineMiss(url)) if url.ends_with("v1.2.0.mod")
    );

    let gaps = UnansweredMajors::default();
    let warmed = proxied_releases(&online, &locked, native(), scope, &gaps).await?;
    let mut listed = candidates().await?;
    assert_eq!(release_versions(&warmed), ["v1.0.0", "v1.1.0", "v1.2.0"]);
    assert_eq!(release_versions(&listed), release_versions(&warmed));

    // Only a rollback needs the older tag's date.
    let older = |release: &Release| release.version.as_str() == "v1.0.0";
    std::assert_matches!(
        releases::date_older(&offline, &locked, &mut listed, &older, &|_| true).await,
        Err(CoreError::OfflineMiss(url)) if url.ends_with("v1.0.0.info")
    );

    // A pin newer than the cached list needs its own lookup.
    std::assert_matches!(
        proxied_releases(&offline, &dep(module, "v1.3.0"), native(), scope, &unanswered).await,
        Err(CoreError::OfflineMiss(url)) if url.ends_with("v1.3.0.info")
    );
    Ok(())
}

/// Offline, an answer that cannot change the result may be missing: the date that a pseudo-version
/// carries itself, and anything about a tag that Go would not select.
/// The cache has v4 but no listings for v2 or v3 in between.
#[tokio::test]
async fn an_offline_run_does_without_answers_that_cannot_matter() -> eyre::Result<()> {
    const BASE: &str = "example.com/moss";
    const V4: &str = "example.com/moss/v4";
    const UNTAGGED: &str = "example.com/untagged";
    const PSEUDO: &str = "v0.0.0-20240101000000-aaaaaaaaaaaa";
    let mut routes = declaring_routes(
        BASE,
        &[("v1.0.0", Some(BASE)), ("v2.0.0+incompatible", None)],
    );
    routes.extend(declaring_routes(V4, &[("v4.1.0", Some(V4))]));
    let server = TestServer::new(routes);
    let cache = tempfile::tempdir()?;
    let online = client(&server.base_url, &cache, false)?;
    for (module, version) in [(BASE, "v1.0.0"), (V4, "v4.1.0")] {
        online.list(module).await?;
        online.info(module, version).await?;
        online.declared_path(module, version).await?;
    }

    let offline = client(&server.base_url, &cache, true)?;
    for (module, locked, native, listed) in [
        (
            BASE,
            "v1.0.0",
            &["v1.0.0", "v2.0.0+incompatible"][..],
            &["v1.0.0", "v4.1.0"][..],
        ),
        (V4, "v4.1.0", &["v4.1.0"], &["v1.0.0", "v4.1.0"]),
        (UNTAGGED, PSEUDO, &[], &[PSEUDO]),
    ] {
        let native: Vec<_> = native.iter().map(ToString::to_string).collect();
        let scope = CandidateScope::AllowCrossMajor;
        let gaps = UnansweredMajors::default();
        let releases =
            proxied_releases(&offline, &dep(module, locked), native, scope, &gaps).await?;
        assert_eq!(release_versions(&releases), listed);
        let dated = |release: &Release| release.published_at.is_some();
        assert!(releases.iter().all(dated), "{releases:?}");
    }
    Ok(())
}

/// Discovery with a fresh cache, where the proxy's list stands in for Go's.
struct ProxyFixture {
    proxy: GoProxy,
    unanswered: UnansweredMajors,
    #[expect(
        dead_code,
        reason = "dropping the guard deletes the HTTP cache directory"
    )]
    cache: tempfile::TempDir,
}

impl ProxyFixture {
    fn new(server: &TestServer, options: HttpOptions) -> eyre::Result<Self> {
        let cache = tempfile::tempdir()?;
        let http = SharedHttp::new(cache.path(), options)?;
        let proxy = GoProxy::new(
            http,
            ProxySettings {
                goproxy: server.base_url.clone(),
                gonoproxy: String::new(),
            },
        );
        Ok(Self {
            proxy,
            unanswered: UnansweredMajors::default(),
            cache,
        })
    }

    async fn releases(
        &self,
        dependency: &Dependency,
        scope: CandidateScope,
    ) -> Result<Vec<Release>> {
        let own = self.proxy.list(&dependency.package.name).await?;
        proxied_releases(&self.proxy, dependency, own, scope, &self.unanswered).await
    }
}

/// The releases of `dependency` where Go lists `own` for its path, and the proxy's lists stand in for
/// what Go lists for its other majors.
async fn proxied_releases(
    proxy: &GoProxy,
    dependency: &Dependency,
    own: Vec<String>,
    scope: CandidateScope,
    unanswered: &UnansweredMajors,
) -> Result<Vec<Release>> {
    let module = &dependency.package.name;
    let mut lists = vec![listed(module, Some(own))];
    if scope == CandidateScope::AllowCrossMajor {
        for path in releases::other_majors(proxy, module, unanswered).await? {
            let versions = proxy.list(&path).await?;
            lists.push(listed(&path, Some(versions)));
        }
    }
    releases::releases(proxy, dependency, lists, unanswered).await
}

fn listed(path: &str, versions: Option<Vec<String>>) -> PathVersions {
    PathVersions {
        path: path.to_owned(),
        versions,
    }
}

/// Proxy routes serving `module` at `versions`, each `(version, declared module path)`: a `.info`
/// for every version, and a `.mod` declaring that path unless it is `None`.
fn declaring_routes(
    module: &str,
    versions: &[(&str, Option<&str>)],
) -> HashMap<String, (u16, &'static str)> {
    let mut list: String = versions
        .iter()
        .map(|(version, _)| *version)
        .collect::<Vec<_>>()
        .join("\n");
    list.push('\n');
    let mut routes = HashMap::from([(format!("/{module}/@v/list"), (200, leak(list)))]);
    for (version, declared) in versions {
        routes.insert(
            format!("/{module}/@v/{version}.info"),
            (
                200,
                leak(format!(
                    r#"{{"Version":"{version}","Time":"2026-01-01T00:00:00Z"}}"#
                )),
            ),
        );
        if let Some(declared) = declared {
            routes.insert(
                format!("/{module}/@v/{version}.mod"),
                (
                    200,
                    leak(formatdoc! {"
                    module {declared}

                    go 1.22
                "}),
                ),
            );
        }
    }
    routes
}

/// The test server serves `&'static str` bodies.
fn leak(body: String) -> &'static str {
    Box::leak(body.into_boxed_str())
}

fn release_versions(releases: &[Release]) -> Vec<&str> {
    releases.iter().map(|r| r.version.as_str()).collect()
}

/// `github.com/google/cel-go` v0.32.0 declares `cel.dev/cel-go`, so `go get` refuses it.
/// Planning must see the versions around it, including a later one back on the original path.
#[tokio::test]
async fn a_version_whose_go_mod_declares_another_path_is_not_a_release() -> eyre::Result<()> {
    let mut routes = declaring_routes(
        "example.com/mod",
        &[
            ("v0.29.2", Some("example.com/mod")),
            ("v0.30.0", None),
            ("v0.31.0", Some("example.com/mod")),
            ("v0.32.0", Some("example.dev/mod")),
            ("v0.33.0", Some("example.com/mod")),
        ],
    );
    // A higher major's path is checked against its own path.
    routes.extend(declaring_routes(
        "example.com/mod/v2",
        &[
            ("v2.0.0", Some("example.com/mod/v2")),
            ("v2.1.0", Some("example.dev/mod/v2")),
        ],
    ));
    let server = TestServer::new(routes);
    let proxied = ProxyFixture::new(&server, HttpOptions::default())?;

    let releases = proxied
        .releases(
            &dep("example.com/mod", "v0.29.2"),
            CandidateScope::AllowCrossMajor,
        )
        .await?;

    // The foreign declarations are gone; a version without a readable `go.mod` stays.
    assert_eq!(
        release_versions(&releases),
        ["v0.29.2", "v0.30.0", "v0.31.0", "v0.33.0", "v2.0.0"]
    );
    Ok(())
}

/// Older versions are dated on request, down to the first that has matured and that `go get`
/// accepts, or to the one another module requires.
/// The walk passes an unwanted version without a request, one without a readable date, one that is
/// too young itself, and one whose `go.mod` declares another path.
#[tokio::test]
async fn older_versions_are_dated_down_to_the_first_usable_one() -> eyre::Result<()> {
    let own = Some("example.com/mod");
    let mut routes = declaring_routes(
        "example.com/mod",
        &[
            ("v0.29.0", own),
            ("v0.30.0", own),
            ("v0.31.0", Some("example.dev/mod")),
            ("v0.32.0", own),
            ("v0.33.0-rc.1", own),
            ("v0.33.0", own),
            ("v0.34.0", own),
        ],
    );
    for (version, answer) in [
        ("v0.29.0", (500, "below the first usable version")),
        ("v0.32.0", (200, "no JSON")),
        ("v0.33.0-rc.1", (500, "unwanted")),
        (
            "v0.33.0",
            (
                200,
                r#"{"Version":"v0.33.0","Time":"2026-03-01T00:00:00Z"}"#,
            ),
        ),
        (
            "v0.34.0",
            (
                200,
                r#"{"Version":"v0.34.0","Time":"2026-03-02T00:00:00Z"}"#,
            ),
        ),
    ] {
        routes.insert(format!("/example.com/mod/@v/{version}.info"), answer);
    }
    let server = TestServer::new(routes);
    let proxied = ProxyFixture::new(&server, HttpOptions::default())?;
    let locked = dep("example.com/mod", "v0.34.0");
    let listed = proxied
        .releases(&locked, CandidateScope::CurrentMajorOnly)
        .await?;
    let wanted = |release: &Release| {
        release.version != locked.current && release.quality == ReleaseQuality::Stable
    };
    let cutoff: jiff::Timestamp = "2026-02-01T00:00:00Z".parse()?;
    let matured = |release: &Release| release.published_at.is_some_and(|date| date <= cutoff);
    for (floor, found) in [
        (Some("v0.31.0"), None),
        (Some("v0.30.0"), Some("v0.30.0")),
        (None, Some("v0.30.0")),
    ] {
        let mut dep = locked.clone();
        dep.graph_floor = floor.map(Version::new);
        let mut releases = listed.clone();

        let proxy = &proxied.proxy;
        let dated = releases::date_older(proxy, &dep, &mut releases, &wanted, &matured).await?;

        assert_eq!(dated, found.is_some(), "floor {floor:?}");
        let dated: Vec<_> = releases
            .iter()
            .filter(|release| release.published_at.is_some())
            .map(|release| release.version.as_str())
            .collect();
        let expected: Vec<_> = found.into_iter().chain(["v0.34.0"]).collect();
        assert_eq!(dated, expected, "floor {floor:?}");
    }
    Ok(())
}

/// A fork that a `replace` points at keeps its upstream's `module` line, which Go accepts.
#[tokio::test]
async fn a_module_whose_current_version_declares_another_path_keeps_every_release()
-> eyre::Result<()> {
    let server = TestServer::new(declaring_routes(
        "example.com/fork",
        &[
            ("v1.0.0", Some("example.com/upstream")),
            ("v1.1.0", Some("example.com/upstream")),
        ],
    ));
    let proxied = ProxyFixture::new(&server, HttpOptions::default())?;

    let releases = proxied
        .releases(
            &dep("example.com/fork", "v1.0.0"),
            CandidateScope::CurrentMajorOnly,
        )
        .await?;

    assert_eq!(release_versions(&releases), ["v1.0.0", "v1.1.0"]);
    Ok(())
}

/// An up-to-date module has no other release to check, so the path check fetches nothing: the
/// current version's `.mod` answers 500, which would fail the call if it were requested.
#[tokio::test]
async fn an_up_to_date_module_fetches_no_go_mod() -> eyre::Result<()> {
    let mut routes = declaring_routes("example.com/mod", &[("v1.0.0", None), ("v1.2.0", None)]);
    routes.insert(
        "/example.com/mod/@v/v1.2.0.mod".to_string(),
        (500, "the current version must not be checked"),
    );
    let server = TestServer::new(routes);
    let proxied = ProxyFixture::new(&server, HttpOptions::default())?;

    let releases = proxied
        .releases(
            &dep("example.com/mod", "v1.2.0"),
            CandidateScope::CurrentMajorOnly,
        )
        .await?;

    assert_eq!(release_versions(&releases), ["v1.0.0", "v1.2.0"]);
    Ok(())
}

#[cfg(unix)]
fn workspace_go(base: &camino::Utf8Path, proxy: &str) -> eyre::Result<Utf8PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;

    let script = base.join("go");
    std::fs::write(
        &script,
        formatdoc! {r#"
            #!/bin/sh
            set -eu
            if test -f ../offline; then
              test "$GOTOOLCHAIN" = local
              test "$GOFLAGS" = -mod=readonly
              case "$*" in
                "list -m -json all"|"mod graph"|"mod tidy -diff"|"mod edit -json")
                  test "$GOWORK" = "$(cd .. && pwd)/go.work"
                  test "$GOPROXY" = off
                  test "$GONOPROXY" = none
                  test "$GOSUMDB" = "mirror.example+key file:///nonexistent" ;;
                *-versions*) touch ../unexpected; exit 1 ;;
              esac
            fi
            case "$*" in
              "env GOWORK") echo "$(cd .. && pwd)/go.work" ;;
              "work edit -json "*) cat ../go.work.json ;;
              "env -json GOPROXY GONOPROXY GOSUMDB")
                echo '{{"GOPROXY":"{proxy}","GONOPROXY":"",'
                echo '"GOSUMDB":"mirror.example+key https://mirror.example"}}' ;;
              "mod edit -json")
                test "$GOWORK" = "$(cd .. && pwd)/go.work"
                cat go.mod.json ;;
              "mod graph"|"mod tidy -diff") ;;
              "list -m -json all")
                test ! -f ../graph-error
                echo '{{"Path":"example.org/moss","Version":"v1.0.0"}}'
                echo '{{"Path":"example.org/lichen","Version":"v1.0.0"}}'
                test ! -f ../added || echo '{{"Path":"example.org/reed","Version":"v1.0.0"}}' ;;
              *-versions*example.org/moss/v2)
                echo '{{"Path":"example.org/moss/v2","Versions":["v2.0.0"]}}' ;;
              *-versions*example.org/reed)
                echo '{{"Path":"example.org/reed","Versions":["v1.0.0"]}}' ;;
              *-versions*)
                echo '{{"Path":"example.org/moss","Versions":["v1.0.0","v1.1.0"]}}'
                echo '{{"Path":"example.org/lichen","Error":{{"Err":"unavailable"}}}}' ;;
              *) exit 1 ;;
            esac
        "#},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    Ok(script)
}

#[cfg(unix)]
fn workspace_project(root: Utf8PathBuf) -> Project {
    Project {
        manifest: root.join("go.mod"),
        root,
        kind: GO_ID,
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn online_version_probes_survive_missing_rules_and_keep_graph_failures() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let base = Utf8PathBuf::try_from(directory.path().to_path_buf())?;
    let root = base.join("pond");
    std::fs::create_dir(&root)?;
    std::fs::create_dir(base.join("hill"))?;
    std::fs::write(root.join("go.mod.json"), "{}")?;
    std::fs::write(
        base.join("go.work.json"),
        r#"{"Use":[{"DiskPath":"./pond"},{"DiskPath":"./hill"}]}"#,
    )?;
    let script = workspace_go(&base, "off")?;
    let cache = tempfile::tempdir()?;
    let client = || -> Result<GoTool> {
        let mut tool = GoTool::from_http(SharedHttp::new(cache.path(), HttpOptions::default())?);
        tool.go = tool.go.with_program(script.as_str());
        Ok(tool)
    };
    let project = workspace_project(root);
    // The sibling has no readable manifest, so the list belongs to this run alone.
    let tool = client()?;
    let own_list = async |module| -> Result<_> {
        let (versions, _) = tool.listed_versions(&project, module).await?;
        Ok(versions)
    };
    let (moss, lichen, reed) = ("example.org/moss", "example.org/lichen", "example.org/reed");
    let versions = Some(vec!["v1.0.0".to_string(), "v1.1.0".to_string()]);
    assert_eq!(own_list(moss).await?, versions);
    // One question covers every module, also one that Go gives no answer for.
    let failure = base.join("graph-error");
    std::fs::write(&failure, "")?;
    assert_eq!(own_list(lichen).await?, None);
    std::fs::remove_file(&failure)?;
    // A trial can bring in a module that the first question did not cover.
    std::fs::write(base.join("added"), "")?;
    let versions = Some(vec!["v1.0.0".to_string()]);
    assert_eq!(own_list(reed).await?, versions);
    let versions = Some(vec!["v1.0.0".to_string(), "v1.1.0".to_string()]);
    assert_eq!(own_list(moss).await?, versions);
    std::fs::write(base.join("hill/go.mod.json"), "{}")?;
    let go = Go::new(true).with_program(script.as_str());
    let lister = go.version_lister(&project.root).await?;
    let replayed = lister.versions(&lister.graph, cache.path()).await?;
    assert!(replayed.values().all(Option::is_none), "{replayed:?}");

    let tool = client()?;
    std::fs::write(&failure, "")?;
    assert!(tool.listed_versions(&project, moss).await.is_err());
    // The other modules of the project get the same answer without another attempt.
    std::fs::remove_file(failure)?;
    assert!(tool.listed_versions(&project, lichen).await.is_err());
    Ok(())
}

/// Only Go's filtered list can reproduce its answer, even with the proxy's raw list cached.
/// For another major the proxy only shows that it exists: it lists v2.1.0, and Go does not.
#[cfg(unix)]
#[tokio::test]
async fn offline_lists_follow_the_workspace_rules_for_each_module() -> eyre::Result<()> {
    let module = "example.org/moss";
    let next = "example.org/moss/v2";
    let mut routes = declaring_routes(
        module,
        &[
            ("v1.0.0", Some(module)),
            ("v1.1.0", Some(module)),
            ("v1.2.0", Some(module)),
        ],
    );
    routes.extend(declaring_routes(
        next,
        &[("v2.0.0", Some(next)), ("v2.1.0", Some(next))],
    ));
    let server = TestServer::new(routes);
    let directory = tempfile::tempdir()?;
    let base = Utf8PathBuf::try_from(directory.path().to_path_buf())?;
    let root = base.join("pond");
    let sibling = base.join("hill");
    std::fs::create_dir(&root)?;
    std::fs::create_dir(&sibling)?;
    std::fs::write(root.join("go.mod.json"), "{}")?;
    let rules = sibling.join("go.mod.json");
    let work = base.join("go.work.json");
    let members = serde_json::json!([{"DiskPath":"./pond"},{"DiskPath":"./hill"}]);
    let exclude = serde_json::json!([{"Path":module,"Version":"v1.2.0"}]);
    let replace =
        serde_json::json!([{"Old":{"Path":module,"Version":"v1.1.0"},"New":{"Path":"./fork"}}]);
    std::fs::write(&work, serde_json::json!({"Use":members}).to_string())?;
    let original = serde_json::json!({"Exclude":exclude,"Replace":replace}).to_string();
    std::fs::write(&rules, &original)?;
    let script = workspace_go(&base, &server.base_url)?;
    let cache = tempfile::tempdir()?;
    let client = |offline| -> Result<GoTool> {
        let options = HttpOptions {
            offline,
            ..HttpOptions::default()
        };
        let mut tool = GoTool::from_http(SharedHttp::new(cache.path(), options)?);
        tool.go = tool.go.with_program(script.as_str());
        Ok(tool)
    };
    let project = workspace_project(root);
    let fetch = FetchContext {
        project: &project,
        artifacts: cooldown_core::ArtifactScope::Environment,
        batch: None,
    };
    let scope = CandidateScope::AllowCrossMajor;
    let locked = dep(module, "v1.0.0");
    let online = client(false)?;
    let listed = online.releases(&locked, &fetch, scope).await?;
    assert_eq!(release_versions(&listed), ["v1.0.0", "v1.1.0", "v2.0.0"]);
    online.proxy(&project).await?.list(module).await?;

    std::fs::write(base.join("offline"), "")?;
    std::fs::write(project.root.join("go.mod.json"), r#"{"Go":"1.23"}"#)?;
    let offline = client(true)?;
    assert!(offline.version_command().is_none());
    offline.verify_lock_current(&project).await?;
    offline.dependencies(&project, DepScope::Graph).await?;
    let replayed = offline.releases(&locked, &fetch, scope).await?;
    assert_eq!(release_versions(&replayed), release_versions(&listed));
    std::assert_matches!(
        offline.releases(&dep("example.org/lichen", "v1.0.0"), &fetch, scope).await,
        Err(CoreError::OfflineMiss(message)) if message.contains("Go version list")
    );

    for (file, changed) in [
        (&rules, serde_json::json!({"Replace":replace})),
        (&rules, serde_json::json!({"Exclude":exclude})),
        (&work, serde_json::json!({"Use":members,"Replace":replace})),
    ] {
        std::fs::write(file, changed.to_string())?;
        std::assert_matches!(
            client(true)?.releases(&locked, &fetch, scope).await,
            Err(CoreError::OfflineMiss(message)) if message.contains("Go version list")
        );
        std::fs::write(&rules, &original)?;
    }
    // Without the answer for another major, the module's own versions stay.
    let exclude =
        serde_json::json!([{"Path":module,"Version":"v1.2.0"},{"Path":next,"Version":"v2.0.0"}]);
    let changed = serde_json::json!({"Exclude":exclude,"Replace":replace});
    std::fs::write(&work, serde_json::json!({"Use":members}).to_string())?;
    std::fs::write(&rules, changed.to_string())?;
    let offline = client(true)?;
    let replayed = offline.releases(&locked, &fetch, scope).await?;
    assert_eq!(release_versions(&replayed), ["v1.0.0", "v1.1.0"]);
    assert!(offline.unanswered.lock()[module].paths.contains(next));
    assert!(!base.join("unexpected").exists());
    Ok(())
}
