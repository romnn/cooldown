//! Default diagnostic recording, isolated storage, and result-preserving failure behavior.

use color_eyre::eyre;
use indoc::indoc;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn run(root: &Path, config: &Path, args: &[&str]) -> eyre::Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_cooldown"))
        .current_dir(root)
        .env_remove("COOLDOWN_NO_TRACE")
        .env_remove("COOLDOWN_TRACE_DIR")
        .env_remove("COOLDOWN_FULL_TRACE")
        .env("XDG_CONFIG_HOME", config)
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("COOLDOWN_NPM", root.join("missing-npm"))
        .args(args)
        .output()?)
}

fn traces(config: &Path) -> eyre::Result<Vec<PathBuf>> {
    let directory = config.join("cooldown").join("traces");
    if !directory.exists() {
        return Ok(Vec::new());
    }
    Ok(std::fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()?)
}

/// Every record of a finished trace, which must not be cut short.
fn records(path: &Path) -> eyre::Result<Vec<Value>> {
    let mut records = cooldown::trace::records(path)?;
    let read = records.by_ref().collect::<Result<Vec<_>, _>>()?;
    assert!(
        !records.truncated(),
        "trace {} is truncated",
        path.display()
    );
    Ok(read)
}

#[test]
fn default_trace_keeps_json_stdout_and_captures_setup_failure() -> eyre::Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join(".git"))?;
    let config = root.path().join("config");
    let output = run(
        root.path(),
        &config,
        &["outdated", "--json", "--no-progress"],
    )?;
    assert_eq!(
        output.status.code(),
        Some(cooldown::app::Exit::NoTool.code()),
        "{output:?}"
    );
    let _: Value = serde_json::from_slice(&output.stdout)?;
    assert!(String::from_utf8_lossy(&output.stderr).contains("trace recorded at"));
    let files = traces(&config)?;
    assert_eq!(files.len(), 1);
    let file = files.first().ok_or_else(|| eyre::eyre!("missing trace"))?;
    // The trace is a zstd stream, compact unless a full trace is requested.
    assert!(
        file.to_string_lossy().ends_with(".jsonl.zst"),
        "{}",
        file.display()
    );
    assert!(std::fs::read(file)?.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]));
    let events = records(file)?;
    assert_eq!(
        events.first().map(|event| &event["event"]["kind"]),
        Some(&Value::from("run_started"))
    );
    assert_eq!(
        events.first().map(|event| &event["event"]["detail"]),
        Some(&Value::from("compact"))
    );
    assert_eq!(
        events.last().map(|event| &event["event"]["kind"]),
        Some(&Value::from("run_finished"))
    );
    let output = run(root.path(), &config, &["outdated", "--min-age", "invalid"])?;
    assert!(!output.status.success());
    let files = traces(&config)?;
    assert_eq!(files.len(), 2);
    assert!(
        files
            .iter()
            .map(|path| records(path))
            .collect::<eyre::Result<Vec<_>>>()?
            .iter()
            .any(|events| events.last().is_some_and(
                |event| event["event"]["exitCode"] != 0 && event["event"]["error"].is_string()
            ))
    );
    Ok(())
}

#[test]
fn opt_out_and_storage_failure_preserve_command_result() -> eyre::Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join(".git"))?;
    let config = root.path().join("config");
    let output = run(root.path(), &config, &["outdated", "--json", "--no-trace"])?;
    assert_eq!(
        output.status.code(),
        Some(cooldown::app::Exit::NoTool.code())
    );
    assert_eq!(traces(&config)?, Vec::<PathBuf>::new());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("trace recorded"));
    let blocked = root.path().join("blocked-trace-directory");
    std::fs::write(&blocked, "a file cannot contain a trace directory")?;
    let output = run(
        root.path(),
        &config,
        &[
            "outdated",
            "--json",
            "--trace-dir",
            blocked
                .to_str()
                .ok_or_else(|| eyre::eyre!("UTF-8 path expected"))?,
        ],
    )?;
    assert_eq!(
        output.status.code(),
        Some(cooldown::app::Exit::NoTool.code())
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot record run trace"));
    let _: Value = serde_json::from_slice(&output.stdout)?;
    Ok(())
}

#[test]
fn baseline_binds_the_exact_native_graph_and_preserves_input_bytes() -> eyre::Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join(".git"))?;
    std::fs::write(
        root.path().join("package.json"),
        r#"{"name":"sample","version":"1.0.0"}"#,
    )?;
    let lock = r#"{"name":"sample","lockfileVersion":3,"packages":{"":{"name":"sample","version":"1.0.0"}}}"#;
    std::fs::write(root.path().join("package-lock.json"), lock)?;
    let config = root.path().join("config");
    let output = run(
        root.path(),
        &config,
        &[
            "outdated",
            "--offline",
            "--json",
            "--no-progress",
            "--no-advisories",
        ],
    )?;
    assert!(output.status.success(), "{output:?}");
    let _: Value = serde_json::from_slice(&output.stdout)?;
    let files = traces(&config)?;
    let events = records(files.first().ok_or_else(|| eyre::eyre!("missing trace"))?)?;
    assert!(
        events
            .iter()
            .any(|record| record["event"]["kind"] == "snapshot_started"
                && record["event"]["phase"] == "initial")
    );
    let graph = events
        .iter()
        .find(|record| {
            record["event"]["kind"] == "artifact_started"
                && record["event"]["source"]["path"]
                    .as_str()
                    .is_some_and(|path| {
                        Path::new(path).canonicalize().ok()
                            == root.path().join("package-lock.json").canonicalize().ok()
                    })
        })
        .ok_or_else(|| eyre::eyre!("graph artifact missing"))?;
    let artifact = &graph["event"]["artifact"];
    assert!(
        events
            .iter()
            .any(|record| &record["event"]["artifact"] == artifact
                && record["event"]["kind"] == "artifact_chunk"
                && record["event"]["content"]["data"] == lock)
    );
    assert!(
        events
            .iter()
            .any(|record| record["event"]["kind"] == "tool_version")
    );
    Ok(())
}

/// A token in the home directory's `.npmrc` never reaches the trace, neither through the run's
/// evidence nor through the copy a Yarn Classic landing resolves in, which reads that file in
/// place: the trace records the file by its length and digest alone.
///
/// Only Linux lands a Yarn Classic version, and so copies the project.
#[cfg(target_os = "linux")]
#[test]
fn rc_file_credentials_never_reach_the_trace() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    const TOKEN: &str = "cooldown-trace-secret";
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let project = home.join("project");
    std::fs::create_dir_all(project.join(".git"))?;
    // The copy's scratch directory lies below the home directory, as the project does.
    std::fs::create_dir_all(home.join("tmp"))?;
    let npmrc = home.join(".npmrc");
    std::fs::write(
        &npmrc,
        format!("//registry.npmjs.org/:_authToken={TOKEN}\n"),
    )?;
    std::fs::write(
        project.join("package.json"),
        r#"{"name":"sample","version":"1.0.0","dependencies":{"dep":"^1.0.0"}}"#,
    )?;
    std::fs::write(
        project.join("yarn.lock"),
        indoc! {r#"
            # yarn lockfile v1


            dep@^1.0.0:
              version "1.0.0"
              resolved "https://registry.yarnpkg.com/dep/-/dep-1.0.0.tgz"
        "#},
    )?;
    cooldown_registry::cache::write_entry(
        &root.path().join("cache").join("cooldown"),
        "https://registry.npmjs.org/dep",
        &cooldown_registry::cache::CacheEntry {
            fetched_at: jiff::Timestamp::now().to_string(),
            etag: None,
            status: 200,
            body: dep_document(),
            request_body: None,
            last_modified: None,
        },
    )?;
    // A Yarn Classic whose installs fail, so the landing copies the project and lands nothing.
    let yarn = root.path().join("yarn");
    std::fs::write(
        &yarn,
        indoc! {r#"
            #!/bin/sh
            if [ "$1" = --version ]; then echo 1.22.22; exit 0; fi
            exit 1
        "#},
    )?;
    std::fs::set_permissions(&yarn, std::fs::Permissions::from_mode(0o755))?;
    let config = root.path().join("config");

    let output = Command::new(env!("CARGO_BIN_EXE_cooldown"))
        .current_dir(&project)
        .env_remove("COOLDOWN_NO_TRACE")
        .env_remove("COOLDOWN_TRACE_DIR")
        .env_remove("COOLDOWN_FULL_TRACE")
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("HOME", &home)
        .env("TMPDIR", home.join("tmp"))
        .env("COOLDOWN_YARN", &yarn)
        .args([
            "upgrade",
            "--offline",
            "--no-advisories",
            "--json",
            "--no-progress",
        ])
        .output()?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Yarn refused the landing"), "{output:?}");
    let files = traces(&config)?;
    let file = files.first().ok_or_else(|| eyre::eyre!("missing trace"))?;
    let events = records(file)?;
    for record in &events {
        assert!(!record.to_string().contains(TOKEN), "{record}");
    }
    let npmrc = npmrc.to_string_lossy();
    assert!(
        events.iter().any(|record| {
            record["event"]["kind"] == "artifact_summary"
                && record["event"]["source"]["path"] == *npmrc
        }),
        "the .npmrc is recorded by its digest"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn go_settings_stay_out_of_traces_even_on_failure() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    let root = directory.path();
    std::fs::create_dir(root.join(".git"))?;
    std::fs::write(root.join("go.mod"), "module example.org/brook\n")?;
    let go = root.join("go");
    std::fs::write(
        &go,
        indoc! {r#"
            #!/bin/sh
            case "$*" in
              "env -json "*)
                test "$GOPROXY" = "https://proxy.example" || exit 5
                test "$GONOPROXY" = "fern.example" || exit 5
                test "$GOSUMDB" = "sum.golang.org" || exit 5
                echo '{"GOPROXY":"https://user:pond-login@proxy.example","GONOPROXY":"",'
                echo '"GOSUMDB":"sum.golang.org https://user:hill-login@mirror.example"}'
                echo 'grove-login' >&2
                exit "$QUERY_STATUS" ;;
              "mod edit -json") echo '{}' ;;
            esac
        "#},
    )?;
    std::fs::set_permissions(&go, std::fs::Permissions::from_mode(0o755))?;
    for status in [0, 1] {
        let config = root.join(status.to_string());
        let output = Command::new(env!("CARGO_BIN_EXE_cooldown"))
            .current_dir(root)
            .env("COOLDOWN_GO", &go)
            .env("QUERY_STATUS", status.to_string())
            .env("GOPROXY", "https://proxy.example")
            .env("GONOPROXY", "fern.example")
            .env("GOSUMDB", "sum.golang.org")
            .env("COOLDOWN_NO_TRACE", "false")
            .env_remove("COOLDOWN_TRACE_DIR")
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_CACHE_HOME", root.join("cache"))
            .args([
                "outdated",
                "--offline",
                "--full-trace",
                "--no-progress",
                "--no-global",
            ])
            .output()?;
        let files = traces(&config)?;
        let events = records(files.first().ok_or_else(|| eyre::eyre!("missing trace"))?)?;
        let query = events
            .iter()
            .find(|r| {
                r["event"]["kind"] == "command_started"
                    && r["event"]["arguments"].to_string().contains("GOSUMDB")
            })
            .ok_or_else(|| eyre::eyre!("missing Go settings query: {output:?}"))?;
        assert!(
            events
                .iter()
                .any(|r| r["event"]["kind"] == "command_finished"
                    && r["event"]["operation"] == query["event"]["operation"]
                    && r["event"]["exitCode"] == status)
        );
        assert!(!serde_json::to_string(&events)?.contains("-login"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("-login"));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("-login"));
    }
    Ok(())
}

/// A registry token in the effective configuration npm and pnpm list for the advisory
/// confirmation never reaches the trace: the trace records the listing by its length and digest
/// alone.
#[cfg(unix)]
#[test]
fn config_listing_credentials_never_reach_the_trace() -> eyre::Result<()> {
    const TOKEN: &str = "cooldown-listing-secret";
    let listing = format!(
        r#"{{"registry":"https://registry.npmjs.org/","//registry.npmjs.org/:_authToken":"{TOKEN}"}}"#
    );
    let printed = format!("{listing}\n");
    let npm_lock = serde_json::json!({
        "name": "sample", "lockfileVersion": 3,
        "packages": {
            "": {"name": "sample", "dependencies": {"dep": "^1.0.0"}},
            "node_modules/dep": {"version": "1.0.0", "resolved": "https://registry.npmjs.org/dep/-/dep-1.0.0.tgz"},
        },
    })
    .to_string();
    let pnpm_lock = indoc! {"
        lockfileVersion: '9.0'
        importers:
          .:
            dependencies:
              dep:
                specifier: ^1.0.0
                version: 1.0.0
        packages:
          dep@1.0.0:
            resolution: {integrity: sha512-AAAA}
        snapshots:
          dep@1.0.0: {}
    "};
    for manager in [
        ListingManager {
            name: "NPM",
            lockfile: "package-lock.json",
            lock: &npm_lock,
            version: "10.9.0",
        },
        ListingManager {
            name: "PNPM",
            lockfile: "pnpm-lock.yaml",
            lock: pnpm_lock,
            version: "10.14.0",
        },
    ] {
        let name = manager.name;
        let events = listing_trace(&manager, &listing)?;
        for record in &events {
            assert!(!record.to_string().contains(TOKEN), "{name}: {record}");
        }
        // The listing ran and succeeded, and the trace holds the digest of exactly what it printed.
        let started = events
            .iter()
            .find(|record| {
                record["event"]["kind"] == "command_started"
                    && record["event"]["arguments"]
                        .as_array()
                        .is_some_and(|arguments| {
                            arguments
                                .iter()
                                .take(2)
                                .eq([&Value::from("config"), &Value::from("list")])
                        })
            })
            .ok_or_else(|| eyre::eyre!("{name}: no configuration listing"))?;
        let operation = &started["event"]["operation"];
        let finished = events
            .iter()
            .find(|record| {
                record["event"]["kind"] == "command_finished"
                    && &record["event"]["operation"] == operation
            })
            .ok_or_else(|| eyre::eyre!("{name}: the listing never finished"))?;
        assert_eq!(finished["event"]["exitCode"], 0, "{name}: {finished}");
        let summary = events
            .iter()
            .find(|record| {
                record["event"]["kind"] == "artifact_summary"
                    && record["event"]["source"]["kind"] == "stdout"
                    && &record["event"]["source"]["operation"] == operation
            })
            .ok_or_else(|| eyre::eyre!("{name}: the listing's output is not summarized"))?;
        assert_eq!(
            summary["event"]["sha256"],
            cooldown_core::fs::hex_sha256(printed.as_bytes()),
            "{name}: {summary}"
        );
        assert_eq!(
            summary["event"]["bytes"],
            printed.len(),
            "{name}: {summary}"
        );
    }
    Ok(())
}

/// A Node package manager a configuration listing test fakes, with the project it locks.
#[cfg(unix)]
struct ListingManager<'a> {
    /// The manager's name in its `COOLDOWN_<NAME>` override.
    name: &'a str,
    lockfile: &'a str,
    lock: &'a str,
    version: &'a str,
}

/// The trace records of an offline `outdated` run with advisories of one dependency locked by
/// `manager`, a fake that prints `listing` as its effective configuration.
#[cfg(unix)]
fn listing_trace(manager: &ListingManager<'_>, listing: &str) -> eyre::Result<Vec<Value>> {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join(".git"))?;
    std::fs::write(
        root.path().join("package.json"),
        r#"{"name":"sample","dependencies":{"dep":"^1.0.0"}}"#,
    )?;
    std::fs::write(root.path().join(manager.lockfile), manager.lock)?;
    cooldown_registry::cache::write_entry(
        &root.path().join("cache").join("cooldown"),
        "https://registry.npmjs.org/dep",
        &cooldown_registry::cache::CacheEntry {
            fetched_at: jiff::Timestamp::now().to_string(),
            etag: None,
            status: 200,
            body: dep_document(),
            request_body: None,
            last_modified: None,
        },
    )?;
    let fake = root.path().join("manager");
    let version = manager.version;
    std::fs::write(
        &fake,
        indoc::formatdoc! {r#"
            #!/bin/sh
            case "$*" in
              "config list --json"*)
                printf '%s\n' '{listing}' ;;
              --version)
                echo {version} ;;
              *)
                exit 1 ;;
            esac
        "#},
    )?;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755))?;
    let config = root.path().join("config");
    let home = root.path().join("home");
    std::fs::create_dir(&home)?;

    let mut command = Command::new(env!("CARGO_BIN_EXE_cooldown"));
    // The host's npm configuration must not reroute the dependency, which would leave it no
    // advisory identity for the listing to confirm.
    for (variable, _) in std::env::vars_os() {
        if variable
            .to_string_lossy()
            .to_ascii_lowercase()
            .starts_with("npm_config_")
        {
            command.env_remove(variable);
        }
    }
    let output = command
        .env("HOME", &home)
        .current_dir(root.path())
        .env_remove("COOLDOWN_NO_TRACE")
        .env_remove("COOLDOWN_TRACE_DIR")
        .env_remove("COOLDOWN_FULL_TRACE")
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env(format!("COOLDOWN_{}", manager.name), &fake)
        .args([
            "outdated",
            "--offline",
            "--advisories",
            "--json",
            "--no-progress",
        ])
        .output()?;
    let files = traces(&config)?;
    let file = files
        .first()
        .ok_or_else(|| eyre::eyre!("missing trace: {output:?}"))?;
    records(file)
}

/// The cached npm package document of the offline evaluation's dependency, with three releases.
fn dep_document() -> String {
    serde_json::json!({
        "name": "dep", "dist-tags": {"latest": "2.0.0"},
        "time": {"1.0.0": "2020-01-01T00:00:00Z", "1.1.0": "2020-02-01T00:00:00Z", "2.0.0": "2020-03-01T00:00:00Z"},
        "versions": {"1.0.0": {"version": "1.0.0"}, "1.1.0": {"version": "1.1.0"}, "2.0.0": {"version": "2.0.0"}},
    })
    .to_string()
}

/// One offline `outdated` evaluation of a single npm dependency with three releases, recorded at
/// the given trace detail.
fn offline_evaluation(detail_args: &[&str]) -> eyre::Result<OfflineEvaluation> {
    let (output, events) = offline_outdated(&dep_document(), detail_args)?;
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout)?;
    Ok(OfflineEvaluation { report, events })
}

/// One offline `outdated` run of a single npm dependency whose cached package document is
/// `document`, with its trace's records.
fn offline_outdated(document: &str, detail_args: &[&str]) -> eyre::Result<(Output, Vec<Value>)> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join(".git"))?;
    std::fs::write(
        root.path().join("package.json"),
        r#"{"name":"sample","dependencies":{"dep":"^1.0.0"}}"#,
    )?;
    let lock = serde_json::json!({
        "name": "sample", "lockfileVersion": 3,
        "packages": {
            "": {"name": "sample", "dependencies": {"dep": "^1.0.0"}},
            "node_modules/dep": {"version": "1.0.0", "resolved": "https://registry.npmjs.org/dep/-/dep-1.0.0.tgz"},
        },
    });
    std::fs::write(
        root.path().join("package-lock.json"),
        serde_json::to_vec(&lock)?,
    )?;
    cooldown_registry::cache::write_entry(
        &root.path().join("cache").join("cooldown"),
        "https://registry.npmjs.org/dep",
        &cooldown_registry::cache::CacheEntry {
            fetched_at: jiff::Timestamp::now().to_string(),
            etag: None,
            status: 200,
            body: document.to_string(),
            request_body: None,
            last_modified: None,
        },
    )?;
    let config = root.path().join("config");
    let mut args = vec![
        "outdated",
        "--offline",
        "--no-advisories",
        "--json",
        "--no-progress",
    ];
    args.extend_from_slice(detail_args);
    let output = run(root.path(), &config, &args)?;
    let files = traces(&config)?;
    let events = records(files.first().ok_or_else(|| eyre::eyre!("missing trace"))?)?;
    Ok((output, events))
}

/// The concatenated chunk text of every artifact recorded for the cached npm document.
fn npm_document_bytes(events: &[Value]) -> String {
    let field = |record: &'_ Value, pointer: &str| record.pointer(pointer).cloned();
    let artifacts: Vec<Option<Value>> = events
        .iter()
        .filter(|record| {
            field(record, "/event/kind") == Some("artifact_started".into())
                && field(record, "/event/source/key")
                    == Some("https://registry.npmjs.org/dep".into())
        })
        .map(|record| field(record, "/event/artifact"))
        .collect();
    events
        .iter()
        .filter(|record| {
            field(record, "/event/kind") == Some("artifact_chunk".into())
                && artifacts.contains(&field(record, "/event/artifact"))
        })
        .filter_map(|record| record.pointer("/event/content/data")?.as_str())
        .collect()
}

struct OfflineEvaluation {
    report: Value,
    events: Vec<Value>,
}

impl OfflineEvaluation {
    fn events(&self, kind: &str) -> Vec<&Value> {
        self.events
            .iter()
            .filter_map(|record| record.get("event"))
            .filter(|event| event.get("kind").is_some_and(|value| value == kind))
            .collect()
    }

    /// The upgrade evaluation of `dep`, whose release list includes the locked 1.0.0.
    fn evaluation(&self) -> eyre::Result<&Value> {
        self.events("evaluation")
            .into_iter()
            .chain(
                self.events("evaluation_definition")
                    .into_iter()
                    .filter_map(|definition| definition.get("evaluation")),
            )
            .find(|event| {
                event
                    .pointer("/decision/kind")
                    .is_some_and(|value| value == "upgrade")
            })
            .ok_or_else(|| eyre::eyre!("missing upgrade evaluation"))
    }
}

#[test]
fn offline_evaluation_keeps_metadata_filter_reasons_and_the_printed_report() -> eyre::Result<()> {
    let compact = offline_evaluation(&[])?;
    let full = offline_evaluation(&["--full-trace"])?;
    for trace in [&compact, &full] {
        assert!(
            trace
                .events("report")
                .iter()
                .any(|event| event["report"] == trace.report)
        );
        for (sequence, record) in trace.events.iter().enumerate() {
            assert_eq!(record["sequence"].as_u64(), Some(u64::try_from(sequence)?));
            assert!(
                record["timestamp"]
                    .as_str()
                    .is_some_and(|value| value.parse::<jiff::Timestamp>().is_ok())
            );
        }
    }
    // A compact trace records the decoded package document by its source, length and hash, and
    // leaves out its bytes.
    let summaries = compact.events("artifact_summary");
    let [summary] = summaries.as_slice() else {
        eyre::bail!("one npm document summary expected, got {summaries:?}");
    };
    let document = dep_document();
    assert_eq!(summary["source"]["kind"], "http");
    assert_eq!(summary["source"]["key"], "https://registry.npmjs.org/dep");
    assert_eq!(summary["source"]["status"], 200);
    assert_eq!(summary["source"]["fromCache"], true);
    assert_eq!(summary["bytes"], document.len());
    assert_eq!(summary["sha256"].as_str().map(str::len), Some(64));
    assert_eq!(npm_document_bytes(&compact.events), "");

    // A full trace keeps the document's exact bytes and no summary.
    assert_eq!(npm_document_bytes(&full.events), document);
    assert_eq!(full.events("artifact_summary"), Vec::<&Value>::new());

    let compact_evaluation = compact.evaluation()?;
    let full_evaluation = full.evaluation()?;

    // Both details state why each release was rejected, in the evaluation itself.
    assert!(
        compact_evaluation["filtered"]
            .as_array()
            .is_some_and(|filtered| filtered
                .iter()
                .any(|release| release["version"] == "1.0.0"
                    && release["reason"] == "current_or_older"))
    );
    assert_eq!(compact_evaluation["filtered"], full_evaluation["filtered"]);

    // A compact trace records the release list once, before the evaluation that refers to it by
    // hash, and no per-release rejection records.
    let sets = compact.events("release_set");
    let [set] = sets.as_slice() else {
        eyre::bail!("one release set expected, got {sets:?}");
    };
    assert_eq!(compact_evaluation["releaseSet"], set["sha256"]);
    assert!(compact_evaluation.get("releases").is_none());
    assert_eq!(compact.events("release_filtered"), Vec::<&Value>::new());

    // A compact trace names the dependency's member list by hash; a full trace inlines it.
    let member_sets = compact.events("member_set");
    let [member_set] = member_sets.as_slice() else {
        eyre::bail!("one member set expected, got {member_sets:?}");
    };
    assert_eq!(
        compact_evaluation["dependency"]["memberSet"],
        member_set["sha256"]
    );
    assert!(compact_evaluation["dependency"].get("members").is_none());
    assert_eq!(
        full_evaluation["dependency"]["members"],
        member_set["members"]
    );
    assert!(full_evaluation["dependency"].get("memberSet").is_none());
    assert_eq!(full.events("member_set"), Vec::<&Value>::new());

    // A full trace inlines the same release list and adds one record per rejected release.
    assert_eq!(full_evaluation["releases"], set["releases"]);
    assert!(full_evaluation.get("releaseSet").is_none());
    assert_eq!(full.events("release_set"), Vec::<&Value>::new());
    assert!(
        full.events("release_filtered")
            .iter()
            .any(|event| event["reason"] == "current_or_older")
    );
    assert_eq!(
        full.events("run_started")
            .first()
            .map(|event| &event["detail"]),
        Some(&Value::from("full"))
    );
    Ok(())
}

/// A compact trace keeps the bytes of an npm document cooldown could not decode, which show why.
#[test]
fn a_malformed_npm_document_keeps_its_bytes_in_a_compact_trace() -> eyre::Result<()> {
    let (_, events) = offline_outdated("not a package document", &[])?;
    assert_eq!(npm_document_bytes(&events), "not a package document");
    // The body the npm adapter records after the request returned keeps the request's operation.
    let started = events
        .iter()
        .find(|record| {
            record["event"]["kind"] == "artifact_started"
                && record["event"]["source"]["key"] == "https://registry.npmjs.org/dep"
        })
        .ok_or_else(|| eyre::eyre!("no artifact for the npm document"))?;
    assert!(
        started["spans"]
            .as_array()
            .is_some_and(|spans| spans.iter().any(|span| span["name"] == "registry_request")),
        "{started}"
    );
    assert!(
        !events
            .iter()
            .any(|record| record["event"]["kind"] == "artifact_summary")
    );
    Ok(())
}

#[test]
fn directory_override_and_command_prefix_do_not_affect_other_commands() -> eyre::Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join(".git"))?;
    let config = root.path().join("config");
    let custom = root.path().join("custom-traces");
    for command in ["upgrade", "fix", "outdated"] {
        let output = run(
            root.path(),
            &config,
            &[
                command,
                "--trace-dir",
                custom
                    .to_str()
                    .ok_or_else(|| eyre::eyre!("UTF-8 path expected"))?,
            ],
        )?;
        assert_eq!(
            output.status.code(),
            Some(cooldown::app::Exit::NoTool.code())
        );
        assert!(
            std::fs::read_dir(&custom)?.any(|entry| entry.is_ok_and(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with(&format!("{command}-"))))
        );
    }
    assert_eq!(traces(&config)?, Vec::<PathBuf>::new());
    let output = run(root.path(), &config, &["schema"])?;
    assert!(output.status.success());
    assert_eq!(traces(&config)?, Vec::<PathBuf>::new());
    let output = run(
        root.path(),
        &config,
        &["outdated", "--trace-dir", "disabled", "--no-trace"],
    )?;
    assert_eq!(
        output.status.code(),
        Some(cooldown::app::Exit::NoTool.code())
    );
    assert!(!root.path().join("disabled").exists());
    let output = run(
        root.path(),
        &config,
        &[
            "prune",
            "--trace-dir",
            custom
                .to_str()
                .ok_or_else(|| eyre::eyre!("UTF-8 path expected"))?,
            "--older-than",
            "0s",
            "--dry-run",
            "--json",
        ],
    )?;
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report["summary"]["traces"], 3);
    assert_eq!(std::fs::read_dir(&custom)?.count(), 3);
    Ok(())
}

#[test]
fn trace_directory_environment_and_relative_flag_obey_precedence() -> eyre::Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join(".git"))?;
    let from_environment = root.path().join("environment");
    for args in [
        vec!["outdated"],
        vec!["outdated", "--trace-dir", "relative-flag"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_cooldown"))
            .current_dir(root.path())
            .env("COOLDOWN_NO_TRACE", "false")
            .env("COOLDOWN_TRACE_DIR", &from_environment)
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .args(args)
            .output()?;
        assert_eq!(
            output.status.code(),
            Some(cooldown::app::Exit::NoTool.code())
        );
    }
    assert_eq!(std::fs::read_dir(from_environment)?.count(), 1);
    assert_eq!(
        std::fs::read_dir(root.path().join("relative-flag"))?.count(),
        1
    );
    Ok(())
}

/// An index URL with a registry token in it, which no trace may record.
const SECRET_INDEX: &str = "https://user:s3cr3t-token@private.invalid/simple";
/// The SHA-256 of [`SECRET_INDEX`].
const SECRET_INDEX_SHA256: &str =
    "92a6bc17bbaff301e52c12e9e7622ec5b55366240ece36f710ba7e5d7d67b794";

#[test]
fn uv_trace_summarizes_ambient_routing_evidence() -> eyre::Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join(".git"))?;
    std::fs::write(
        root.path().join("pyproject.toml"),
        indoc! {"
        [project]
        name = 'sample'
        version = '1.0.0'
    "},
    )?;
    std::fs::write(root.path().join("uv.lock"), "version = 1\n")?;
    let explicit = root.path().join("external-uv.toml");
    std::fs::write(&explicit, format!("index-url = '{SECRET_INDEX}'\n"))?;
    let config = root.path().join("config");
    let output = Command::new(env!("CARGO_BIN_EXE_cooldown"))
        .current_dir(root.path())
        .env_remove("COOLDOWN_TRACE_DIR")
        .env("COOLDOWN_NO_TRACE", "false")
        .env("XDG_CONFIG_HOME", &config)
        .env("UV_CONFIG_FILE", &explicit)
        .env("UV_NO_INDEX", "1")
        .env("UV_INDEX_URL", SECRET_INDEX)
        .env("COOLDOWN_UV", root.path().join("missing-uv"))
        .args(["outdated", "--offline", "--no-advisories", "--no-progress"])
        .output()?;
    let files = traces(&config)?;
    let events = records(
        files
            .first()
            .ok_or_else(|| eyre::eyre!("missing uv trace: {output:?}"))?,
    )?;
    // The index URL carries a token, so the trace records its length and digest alone.
    assert!(events.iter().any(|record| {
        record["event"]["evidence"]["environment"]
            .as_array()
            .is_some_and(|values| {
                values.iter().any(|value| {
                    value["name"] == "UV_INDEX_URL"
                        && value["summary"]["bytes"] == SECRET_INDEX.len()
                        && value["summary"]["sha256"] == SECRET_INDEX_SHA256
                })
            })
    }));
    assert!(
        events
            .iter()
            .all(|record| !record.to_string().contains("s3cr3t-token"))
    );
    // So does the configuration file of any name that holds it.
    assert!(summarizes(&events, &explicit));
    Ok(())
}

/// Whether `events` record the file at `path` by its length and digest.
fn summarizes(events: &[Value], path: &Path) -> bool {
    let path = path.canonicalize().ok();
    events
        .iter()
        .filter_map(|record| record.get("event"))
        .filter(|event| event.get("kind").and_then(Value::as_str) == Some("artifact_summary"))
        .filter_map(|event| event.pointer("/source/path").and_then(Value::as_str))
        .any(|recorded| Path::new(recorded).canonicalize().ok() == path)
}

/// A password in a package manager's configuration file never reaches the trace, while the
/// project's manifest and lock are recorded whole.
#[test]
fn configuration_file_credentials_never_reach_the_trace() -> eyre::Result<()> {
    const PASSWORD: &str = "cooldown-trace-secret";
    for (tool, manifest, lock, configuration) in [
        ("pip", None, "requirements.txt", "pip.conf"),
        ("uv", Some("pyproject.toml"), "uv.lock", "uv.toml"),
        ("bundler", Some("Gemfile"), "Gemfile.lock", ".bundle/config"),
        (
            "gradle",
            Some("build.gradle"),
            "gradle.lockfile",
            "gradle.properties",
        ),
        (
            "cargo",
            Some("Cargo.toml"),
            "Cargo.lock",
            ".cargo/config.toml",
        ),
    ] {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join(".git"))?;
        let marker = format!("# lock of {tool}\n");
        std::fs::write(root.path().join(lock), &marker)?;
        if let Some(manifest) = manifest {
            std::fs::write(root.path().join(manifest), "")?;
        }
        let secret = root.path().join(configuration);
        std::fs::create_dir_all(secret.parent().unwrap_or(root.path()))?;
        std::fs::write(
            &secret,
            format!("# https://user:{PASSWORD}@example.com/simple\n"),
        )?;
        let config = root.path().join("config");
        Command::new(env!("CARGO_BIN_EXE_cooldown"))
            .current_dir(root.path())
            .env_remove("COOLDOWN_TRACE_DIR")
            .env("COOLDOWN_NO_TRACE", "false")
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .args([
                "outdated",
                "--tool",
                tool,
                "--offline",
                "--no-advisories",
                "--no-progress",
            ])
            .output()?;

        let files = traces(&config)?;
        let events = records(
            files
                .first()
                .ok_or_else(|| eyre::eyre!("{tool}: no trace"))?,
        )?;
        assert!(summarizes(&events, &secret), "{tool}");
        assert!(
            events
                .iter()
                .all(|record| !record.to_string().contains(PASSWORD)),
            "{tool}"
        );
        assert!(
            events
                .iter()
                .any(|record| record["event"]["content"]["data"] == *marker),
            "{tool}: the lock is recorded whole"
        );
    }
    Ok(())
}

#[test]
fn uv_relative_configuration_preserves_both_routing_and_native_inputs() -> eyre::Result<()> {
    let root = tempfile::tempdir()?;
    let working = root.path().join("repository");
    let project = working.join("packages").join("app");
    std::fs::create_dir_all(&project)?;
    std::fs::create_dir(working.join(".git"))?;
    std::fs::write(
        project.join("pyproject.toml"),
        indoc! {"
        [project]
        name = 'app'
        version = '1.0.0'
    "},
    )?;
    std::fs::write(project.join("uv.lock"), "version = 1\n")?;
    let routing = root.path().join("native-settings.toml");
    let native = working.join("packages").join("native-settings.toml");
    std::fs::write(&routing, "index-url = 'https://routing.invalid/simple'\n")?;
    std::fs::write(&native, "index-url = 'https://native.invalid/simple'\n")?;
    let config = root.path().join("config");
    let output = Command::new(env!("CARGO_BIN_EXE_cooldown"))
        .current_dir(&working)
        .env_remove("COOLDOWN_TRACE_DIR")
        .env("COOLDOWN_NO_TRACE", "false")
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("UV_CONFIG_FILE", "../native-settings.toml")
        .env("COOLDOWN_UV", root.path().join("missing-uv"))
        .args([
            "outdated",
            "--dir",
            "packages/app",
            "--offline",
            "--no-advisories",
            "--no-progress",
        ])
        .output()?;
    let files = traces(&config)?;
    let events = records(
        files
            .first()
            .ok_or_else(|| eyre::eyre!("missing trace: {output:?}"))?,
    )?;
    for expected in [routing, native] {
        let canonical = expected.canonicalize()?;
        assert!(summarizes(&events, &canonical));
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn automatic_sync_failure_keeps_its_structured_diagnostics() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join(".git"))?;
    std::fs::write(root.path().join("package.json"), r#"{"name":"sample"}"#)?;
    std::fs::write(
        root.path().join("pnpm-lock.yaml"),
        indoc! {"
        lockfileVersion: '9.0'
        importers:
          .: {}
        packages: {}
    "},
    )?;
    let fake = root.path().join("pnpm");
    // Setup reads a missing native configuration; the version query makes its later write fail.
    std::fs::write(
        &fake,
        indoc! {r#"
        #!/bin/sh
        mkdir "$(dirname "$0")/pnpm-workspace.yaml"
        echo 10.0.0
    "#},
    )?;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755))?;
    let config = root.path().join("config");
    let output = Command::new(env!("CARGO_BIN_EXE_cooldown"))
        .current_dir(root.path())
        .env_remove("COOLDOWN_TRACE_DIR")
        .env("COOLDOWN_NO_TRACE", "false")
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("COOLDOWN_PNPM", &fake)
        .args([
            "outdated",
            "--sync",
            "--offline",
            "--no-advisories",
            "--no-progress",
        ])
        .output()?;
    assert!(!output.status.success());
    let files = traces(&config)?;
    let events = records(files.first().ok_or_else(|| eyre::eyre!("missing trace"))?)?;
    let sync = events
        .iter()
        .find(|record| {
            record["event"]["kind"] == "report"
                && record["event"]["report"]["phase"] == "before_command"
        })
        .ok_or_else(|| eyre::eyre!("missing automatic sync report: {output:?}"))?;
    assert!(
        sync["event"]["report"]["items"]
            .as_array()
            .is_some_and(|items| items
                .iter()
                .any(|item| item["error"]["message"].is_string()))
    );
    Ok(())
}

#[test]
fn uv_simple_index_reports_missing_dates_and_login_pages_without_disclosing_links()
-> eyre::Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join(".git"))?;
    std::fs::write(
        root.path().join("pyproject.toml"),
        indoc! {"
        [project]
        name = 'harbor'
        version = '1'
        dependencies = ['sky-stamp', 'sea-ink', 'fog']
    "},
    )?;
    std::fs::write(
        root.path().join("uv.lock"),
        indoc! {"
        version = 1
        [[package]]
        name = 'harbor'
        version = '1'
        source = { virtual = '.' }
        dependencies = [{name='sky-stamp'}, {name='sea-ink'}, {name='fog'}]
        [[package]]
        name = 'sky-stamp'
        version = '1.0'
        source = { registry = 'https://jetty.invalid/simple/' }
        [[package]]
        name = 'sea-ink'
        version = '1.0'
        source = { registry = 'https://jetty.invalid/simple' }
        [[package]]
        name = 'fog'
        version = '1.0'
        source = { registry = 'https://jetty.invalid/simple' }
    "},
    )?;
    for (name, body) in [
        (
            "sky-stamp",
            indoc! {r#"
            {"files":[
              {"filename":"sky_stamp-1.0.tar.gz","upload-time":"2020-01-01T00:00:00Z"},
              {"filename":"sky_stamp-1.1+blue-py3-none-any.whl","upload-time":"2020-01-02T00:00:00Z","url":"https://jetty.invalid/file?token=s3cr3t-token"},
              {"filename":"sky_stamp-1.2.tar.gz","upload-time":"2020-01-03T00:00:00Z","yanked":""}
            ]}
        "#},
        ),
        (
            "sea-ink",
            r#"{"files":[{"filename":"sea_ink-1.0.tar.gz"}]}"#,
        ),
        ("fog", "<html><form>Sign in with s3cr3t-token</form></html>"),
    ] {
        cooldown_registry::cache::write_entry(
            &root.path().join("cache").join("cooldown"),
            &format!("https://jetty.invalid/simple/{name}/"),
            &cooldown_registry::cache::CacheEntry {
                fetched_at: jiff::Timestamp::now().to_string(),
                etag: None,
                status: 200,
                body: body.into(),
                request_body: None,
                last_modified: None,
            },
        )?;
    }
    let config = root.path().join("config");
    let output = run(
        root.path(),
        &config,
        &[
            "outdated",
            "--offline",
            "--json",
            "--no-advisories",
            "--full-trace",
        ],
    )?;
    let report: Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{output:?}"));
    let rows = report["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{report}"));
    let row = |name: &str| {
        rows.iter()
            .find(|row| row["name"] == name)
            .unwrap_or_else(|| panic!("{report}"))
    };
    assert_eq!(row("sky-stamp")["adoptableTarget"], "1.1+blue", "{report}");
    assert_eq!(row("sky-stamp")["registry"], "pypi");
    assert_eq!(row("sea-ink")["status"], "unknown_age");
    assert_eq!(row("fog")["status"], "error");
    assert!(row("fog").to_string().contains("login"));
    assert!(!report.to_string().contains("s3cr3t-token"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("s3cr3t-token"));
    assert!(!serde_json::to_string(&records(&traces(&config)?[0])?)?.contains("s3cr3t-token"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn uv_trace_keeps_download_errors_without_the_signature() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join(".git"))?;
    std::fs::write(
        root.path().join("pyproject.toml"),
        indoc! {"
        [project]
        name = 'haven'
        version = '1.0'
    "},
    )?;
    std::fs::write(root.path().join("uv.lock"), "version = 1\n")?;
    let uv = root.path().join("uv");
    std::fs::write(
        &uv,
        indoc! {"
        #!/bin/sh
        case $1 in --version) echo 'uv 0.11.23'; exit 0 ;; esac
        echo 'Caused by: HTTP status client error (403 Forbidden) for url (https://files.invalid/deck.whl?X-Amz-Signature=demo-signature)' >&2
        exit 1
    "},
    )?;
    std::fs::set_permissions(&uv, std::fs::Permissions::from_mode(0o755))?;
    let config = root.path().join("config");
    let output = Command::new(env!("CARGO_BIN_EXE_cooldown"))
        .current_dir(root.path())
        .env_remove("COOLDOWN_TRACE_DIR")
        .env("COOLDOWN_NO_TRACE", "false")
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("COOLDOWN_UV", uv)
        .args([
            "upgrade",
            "--offline",
            "--no-advisories",
            "--full-trace",
            "--json",
        ])
        .output()?;
    let events = records(&traces(&config)?[0])?;
    assert!(!serde_json::to_string(&events)?.contains("demo-signature"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("demo-signature"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("demo-signature"));
    assert!(events.iter().any(|record| {
        record["event"]["content"]["data"]
            .as_str()
            .is_some_and(|text| {
                text.contains("403 Forbidden") && text.contains("deck.whl?X-Amz-Signature=REDACTED")
            })
    }));
    Ok(())
}
