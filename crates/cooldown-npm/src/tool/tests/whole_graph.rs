//! The pnpm whole-graph apply against a scripted `pnpm`: what the joint resolve lands, rolls
//! back, holds, and reports, judged per importer.
//! Unix-only because the fake manager binary is a shell script that needs unix permission bits.

use super::super::*;
use crate::lock::Pnpm;
use camino::Utf8PathBuf;
use color_eyre::eyre;
use cooldown_core::{JudgedPin, LockedVersion};
use indoc::{formatdoc, indoc};
use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use strum::IntoEnumIterator as _;

/// One importer of a scripted workspace: its path, package name, and the dependencies it
/// declares as `(name, specifier, version)`.
struct Importer {
    path: &'static str,
    name: &'static str,
    deps: Vec<(&'static str, &'static str, &'static str)>,
}

/// Writes each importer's `package.json` and returns the `pnpm-lock.yaml` body describing the
/// workspace, with a `packages:` entry per distinct resolved `name@version`.
fn workspace(root: &Utf8Path, importers: &[Importer]) -> eyre::Result<String> {
    let mut members = String::from("packages:\n");
    for importer in importers {
        let _ = writeln!(members, "  - {}", importer.path);
    }
    std::fs::write(root.join("pnpm-workspace.yaml"), members)?;
    let mut lock = String::from(indoc! {"
        lockfileVersion: '9.0'

        importers:
    "});
    let mut packages: BTreeSet<(String, String)> = BTreeSet::new();
    for importer in importers {
        let dir = root.join(importer.path);
        std::fs::create_dir_all(&dir)?;
        let deps = importer
            .deps
            .iter()
            .map(|(name, specifier, _)| format!(r#""{name}": "{specifier}""#))
            .collect::<Vec<_>>()
            .join(", ");
        std::fs::write(
            dir.join("package.json"),
            format!(
                r#"{{ "name": "{}", "dependencies": {{ {deps} }} }}"#,
                importer.name
            ),
        )?;
        // The YAML indentation is part of the text, which indoc! would strip.
        // ast-grep-ignore: rust-multiline-string-needs-indoc
        let _ = write!(lock, "\n  {}:\n    dependencies:\n", importer.path);
        for (name, specifier, version) in &importer.deps {
            lock.push_str(&importer_entry(name, specifier, version));
            packages.insert(((*name).to_string(), (*version).to_string()));
        }
    }
    lock.push_str("\npackages:\n");
    for (name, version) in packages {
        lock.push_str(&package_entry(&name, &version));
    }
    Ok(lock)
}

/// A lock mapping key as pnpm writes it: a scoped name (or a scoped `name@version`) starts with
/// `@`, which YAML cannot take bare, so pnpm single-quotes it.
fn yaml_key(key: &str) -> String {
    if key.starts_with('@') {
        format!("'{key}'")
    } else {
        key.to_string()
    }
}

fn importer_entry(name: &str, specifier: &str, version: &str) -> String {
    // pnpm quotes a protocol specifier (`'catalog:'`), whose colon YAML would otherwise read
    // as a nested mapping, and a comparator range (`'>=20.0.0'`), whose `>` would open a
    // folded block scalar.
    let specifier = if specifier.contains(':') || specifier.starts_with(['>', '<']) {
        format!("'{specifier}'")
    } else {
        specifier.to_string()
    };
    format!(
        // The YAML indentation is part of the text, which indoc! would strip.
        // ast-grep-ignore: rust-multiline-string-needs-indoc
        "      {}:\n        specifier: {specifier}\n        version: {version}\n",
        yaml_key(name)
    )
}

fn package_entry(name: &str, version: &str) -> String {
    format!(
        // The YAML indentation is part of the text, which indoc! would strip.
        // ast-grep-ignore: rust-multiline-string-needs-indoc
        "\n  {}:\n    resolution: {{integrity: sha512-{}}}\n",
        yaml_key(&format!("{name}@{version}")),
        format!("{name}{version}").replace(['@', '/'], "")
    )
}

/// `lock` with `importer`'s `name` entry re-recorded at `to` — specifier and version, the way
/// pnpm rewrites an importer entry after a resolve — and the `packages:` section brought in
/// line: the target's entry added when missing, the source's dropped when no importer keeps it.
fn moved(
    lock: &str,
    importer: &str,
    name: &str,
    (from_spec, from): (&str, &str),
    (to_spec, to): (&str, &str),
) -> String {
    // The importer's block: its header line, then every following line indented deeper than the
    // two spaces an importer key sits at (blank lines included).
    let header = format!("  {importer}:");
    let mut lines: Vec<String> = lock.lines().map(str::to_string).collect();
    let start = lines
        .iter()
        .position(|line| *line == header)
        .expect("the importer is in the lock");
    let end = lines[start + 1..]
        .iter()
        .position(|line| !line.is_empty() && !line.starts_with("    "))
        .map_or(lines.len(), |offset| start + 1 + offset);
    let block = lines[start..end].join("\n") + "\n";
    let old_entry = importer_entry(name, from_spec, from);
    assert!(
        block.contains(&old_entry),
        "{importer} declares {name}@{from}: {block}"
    );
    let block = block.replace(&old_entry, &importer_entry(name, to_spec, to));
    lines.splice(start..end, block.lines().map(str::to_string));
    let mut lock = lines.join("\n") + "\n";
    let target = package_entry(name, to);
    if !lock.contains(&target) {
        lock.push_str(&target);
    }
    if !lock.contains(&format!("version: {from}\n")) {
        lock = lock.replace(&package_entry(name, from), "");
    }
    lock
}

/// A scripted `pnpm` that logs every invocation, reports empty settings by default,
/// and runs `body` (a `case "$*"` arm list).
/// An unmatched invocation fails.
fn fake_pnpm(root: &Utf8Path, body: &str) -> eyre::Result<Utf8PathBuf> {
    fake_pnpm_with_exclusions(root, body, &[])
}

fn fake_pnpm_with_exclusions(
    root: &Utf8Path,
    body: &str,
    exclusions: &[&str],
) -> eyre::Result<Utf8PathBuf> {
    let exclusions = serde_json::json!({"minimumReleaseAgeExclude":exclusions});
    fake_pnpm_answering_exclusions(root, body, &format!("echo '{exclusions}'; exit 0"))
}

/// Like [`fake_pnpm`], with `exclusion_answer` as the shell answering the exclusion query.
fn fake_pnpm_answering_exclusions(
    root: &Utf8Path,
    body: &str,
    exclusion_answer: &str,
) -> eyre::Result<Utf8PathBuf> {
    let script = root.join("fake-pnpm.sh");
    std::fs::write(
        &script,
        formatdoc! {r#"
            #!/bin/sh
            # The temporary directory of macOS is behind a symbolic link.
            fixture_root="$(cd "$(dirname "$0")/.." && pwd -P)/$(basename "$PWD")"
            mkdir -p "$fixture_root/.git"
            if [ "$(pwd -P)" = "$fixture_root" ]; then
                echo "$*" >> "$fixture_root/.git/legs.log"
            else
                case "$*" in
                  'config list --json'|'--version') ;;
                  *) echo "$*" >> "$fixture_root/.git/legs.log" ;;
                esac
            fi
            cp() {{ command cp "$fixture_root/$1" "$2"; }}
            cache=
            for arg do
                case "$arg" in
                  --config.cache-dir=*) cache=${{arg#--config.cache-dir=}} ;;
                esac
            done
            case "$*" in
            {body}
              'config list --json')
                {exclusion_answer} ;;
              '--version')
                echo '11.28.1'; exit 0 ;;
            esac
            echo "unexpected args: $*" >&2; exit 1
        "#},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    Ok(script)
}

/// Runs the native backstop on `project` with no publish time known, so no lock reads as
/// all mature.
async fn probe(
    tool: &NpmTool<Pnpm>,
    project: &Project,
) -> cooldown_core::Result<Option<NativeGateRefusal>> {
    tool.native_gate_refusal(
        NativeGateQuery {
            project,
            published: &HashMap::new(),
            evaluated_at: jiff::Timestamp::now(),
        },
        &mut gate_state(project)?,
    )
    .await
}

/// The state cooldown expects of `project`'s lock and native config when its native gate
/// runs, as a run's journal holds them before any trial.
fn gate_state(project: &Project) -> cooldown_core::Result<ProjectMutationState> {
    let journal =
        ProjectMutationJournal::capture(&project.root, ["pnpm-lock.yaml", "pnpm-workspace.yaml"])?;
    journal.state_for(&journal)
}

fn tool_with(script: &Utf8Path) -> eyre::Result<NpmTool<Pnpm>> {
    let cache = tempfile::tempdir()?;
    let mut tool = NpmTool::<Pnpm>::from_http(cooldown_registry::SharedHttp::new(
        cache.path(),
        cooldown_registry::HttpOptions::default(),
    )?);
    tool.cmd = crate::nodecmd::NodeCmd::with_bin(script.as_str());
    Ok(tool)
}

fn single_direct_dependency(root: &Utf8Path) -> eyre::Result<(String, Plan)> {
    let lock = workspace(
        root,
        &[Importer {
            path: ".",
            name: "app",
            deps: vec![("foo", "^1.0.0", "1.0.0")],
        }],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let plan = Plan {
        changes: vec![change("foo", "1.0.0", "1.1.0", &[("app", ".")])],
        ..Plan::default()
    };
    Ok((lock, plan))
}

/// Where a fixture's two `globals` copies sit: the root's declared copy and an undeclared copy
/// under `parent`, each with its planned move, plus where the scripted resolve settles the
/// undeclared copy.
struct CopyLayout {
    range: &'static str,
    declared_from: &'static str,
    declared_to: &'static str,
    undeclared_from: &'static str,
    undeclared_to: &'static str,
    undeclared_settled: &'static str,
    /// The root's own `peerDependencies` range for `globals`, when it declares one.
    peer: Option<&'static str>,
}

/// The issue's layout: the root declares `globals` `^17.9.0` (17.11.0 → 17.13.0), an
/// undeclared copy sits at 16.4.0 (→ 16.5.0), and the root's peer contract admits the declared
/// copy before and after its move but not the undeclared copy's target.
fn issue_layout(undeclared_settled: &'static str) -> CopyLayout {
    CopyLayout {
        range: "^17.9.0",
        declared_from: "17.11.0",
        declared_to: "17.13.0",
        undeclared_from: "16.4.0",
        undeclared_to: "16.5.0",
        undeclared_settled,
        peer: Some(">=16.4.0 <16.5.0 || ^17.0.0"),
    }
}

/// A project laid out as `layout` with a scripted pnpm that settles the declared copy at its
/// target and the undeclared one where the layout says.
struct UndeclaredCopy {
    #[expect(dead_code, reason = "dropping the guard deletes the project directory")]
    directory: tempfile::TempDir,
    root: Utf8PathBuf,
    tool: NpmTool<Pnpm>,
    /// The root's planned upgrade.
    declared: Change,
    /// The undeclared copy's planned advance.
    undeclared: Change,
}

impl UndeclaredCopy {
    async fn resolve(&self) -> eyre::Result<(Vec<Skipped>, ApplyReport)> {
        let mut plan = self.plan();
        let project = project(&self.root);
        let held = self
            .tool
            .static_holds(&project, &mut plan.changes, &[])
            .await?;
        assert_eq!(plan.changes, std::slice::from_ref(&self.declared));
        assert_eq!(held[0].change, self.undeclared);
        let report = apply(&self.tool, &project, plan).await?;
        Ok((held, report))
    }

    fn plan(&self) -> Plan {
        Plan {
            changes: vec![self.declared.clone(), self.undeclared.clone()],
            ..Plan::default()
        }
    }
}

fn undeclared_copy(layout: &CopyLayout) -> eyre::Result<UndeclaredCopy> {
    let (directory, root) = tempdir_root()?;
    let mut lock = workspace(
        &root,
        &[Importer {
            path: ".",
            name: "app",
            deps: vec![
                ("globals", layout.range, layout.declared_from),
                ("parent", "^1.0.0", "1.0.0"),
            ],
        }],
    )?;
    lock.push_str(&package_entry("globals", layout.undeclared_from));
    // The settled lock moves the declared copy inside `packages:`; the snapshots binding the
    // undeclared copy to `parent` follow in both.
    let snapshots = formatdoc! {"

        snapshots:
          parent@1.0.0:
            dependencies:
              globals: {}
    ", layout.undeclared_from};
    let settled = moved(
        &lock,
        ".",
        "globals",
        (layout.range, layout.declared_from),
        (layout.range, layout.declared_to),
    ) + &snapshots;
    let settled = settled
        .replace(
            &format!("globals@{}", layout.undeclared_from),
            &format!("globals@{}", layout.undeclared_settled),
        )
        .replace(
            &format!("globals: {}", layout.undeclared_from),
            &format!("globals: {}", layout.undeclared_settled),
        );
    lock.push_str(&snapshots);
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    std::fs::write(root.join("settled.yaml"), settled)?;
    let mut manifest = serde_json::json!({
        "name": "app",
        "dependencies": { "globals": layout.range, "parent": "^1.0.0" },
    });
    if let Some(peer) = layout.peer {
        manifest["peerDependencies"] = serde_json::json!({ "globals": peer });
    }
    std::fs::write(root.join("package.json"), manifest.to_string())?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"--frozen-lockfile"*) exit 0 ;;
              *"update "*|*"install"*)
                cp settled.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    Ok(UndeclaredCopy {
        directory,
        tool: tool_with(&script)?,
        root,
        declared: change(
            "globals",
            layout.declared_from,
            layout.declared_to,
            &[("app", ".")],
        ),
        undeclared: Change {
            direct: false,
            ..change("globals", layout.undeclared_from, layout.undeclared_to, &[])
        },
    })
}

/// An undeclared copy on another line of a name the root declares keeps its own hold: it neither
/// holds the declared copy's in-range upgrade, nor is credited with that copy's move, nor is
/// peer-held for a contract its copy never moves against.
#[tokio::test]
async fn an_undeclared_copy_on_another_line_leaves_the_declared_upgrade_alone() -> eyre::Result<()>
{
    let fixture = undeclared_copy(&issue_layout("16.4.0"))?;

    let (held, report) = fixture.resolve().await?;

    assert_eq!(report.applied, std::slice::from_ref(&fixture.declared));
    assert_eq!(held[0].reason, SkipReason::MultiVersionHeld);
    assert!(
        held[0]
            .detail
            .as_deref()
            .is_some_and(|text| text.contains("package.json"))
    );
    assert!(
        report
            .skipped
            .iter()
            .all(|skip| skip.reason != SkipReason::PeerHeld),
        "{report:?}"
    );
    Ok(())
}

/// Holding the undeclared copy keeps it out of the resolve but does not freeze it: when updating
/// the declared copy also moves it to its target, its move landed and is reported applied, once.
#[tokio::test]
async fn an_undeclared_copy_the_declared_update_moves_is_reported_applied() -> eyre::Result<()> {
    let fixture = undeclared_copy(&issue_layout("16.5.0"))?;

    let (_, report) = fixture.resolve().await?;

    assert_eq!(
        report.applied,
        vec![fixture.declared.clone(), fixture.undeclared.clone()],
        "{report:?}"
    );
    assert!(
        report
            .skipped
            .iter()
            .all(|skip| skip.change.package.name != "globals"),
        "{report:?}"
    );
    Ok(())
}

/// When the undeclared copy is the name's newest line, the name-level diff records its move as an
/// anonymous collateral row, exactly once.
#[tokio::test]
async fn a_landed_undeclared_copy_on_the_newest_line_is_reported_once() -> eyre::Result<()> {
    let fixture = undeclared_copy(&CopyLayout {
        range: "^16.4.0",
        declared_from: "16.4.0",
        declared_to: "16.5.0",
        undeclared_from: "17.11.0",
        undeclared_to: "17.13.0",
        undeclared_settled: "17.13.0",
        peer: None,
    })?;

    let (_, report) = fixture.resolve().await?;

    assert_eq!(
        report.applied,
        vec![fixture.declared.clone(), fixture.undeclared.clone()],
        "{report:?}"
    );
    Ok(())
}

/// A root project declaring `dependencies`, locked as `before`, with a scripted pnpm whose
/// every resolve settles on `after`.
fn settling_project(
    dependencies: &serde_json::Value,
    before: &str,
    after: &str,
) -> eyre::Result<(tempfile::TempDir, Utf8PathBuf, NpmTool<Pnpm>)> {
    let (directory, root) = tempdir_root()?;
    std::fs::write(
        root.join("package.json"),
        serde_json::json!({ "name": "app", "dependencies": dependencies }).to_string(),
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), before)?;
    std::fs::write(root.join("settled.yaml"), after)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"--frozen-lockfile"*) exit 0 ;;
              *"update "*|*"install"*)
                cp settled.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    Ok((directory, root, tool))
}

fn transitive(name: &str, from: &str, to: &str) -> Change {
    Change {
        direct: false,
        ..change(name, from, to, &[])
    }
}

/// The issue's `seroval` run: the root's declared copy moves 1.7.4 → 1.7.5 while the undeclared
/// 1.6.11 copy `solid-js` binds only moves to 1.6.12.
/// The 1.6.11 copy's planned 1.7.5 is never credited, and its move to 1.6.12 is a row of its own:
/// the importer proves which `solid-js` its holder became, and that one which `seroval-plugins`
/// peer context the other became.
#[tokio::test]
async fn the_old_copy_move_is_reported_beside_the_declared_upgrade() -> eyre::Result<()> {
    use crate::lock::copy_tests::{SEROVAL_AFTER, SEROVAL_BEFORE};
    let (_directory, root, tool) = settling_project(
        &serde_json::json!({
            "seroval": "^1.5.6",
            "seroval-plugins": "^1.5.6",
            "solid-js": "^1.9.14",
        }),
        SEROVAL_BEFORE,
        SEROVAL_AFTER,
    )?;
    let app = [("app", ".")];
    let declared = vec![
        change("seroval", "1.7.4", "1.7.5", &app),
        change("seroval-plugins", "1.7.4", "1.7.6", &app),
        change("solid-js", "1.9.17", "1.9.18", &app),
    ];
    let undeclared = transitive("seroval", "1.6.11", "1.7.5");
    let plan = Plan {
        changes: [declared.clone(), vec![undeclared.clone()]].concat(),
        ..Plan::default()
    };

    let mut plan = plan;
    let skipped = tool
        .static_holds(&project(&root), &mut plan.changes, &[])
        .await?;
    let report = apply(&tool, &project(&root), plan).await?;

    // The declared moves land, with the move the undeclared copy did make.
    let rows: Vec<(&str, &str, &str, bool)> = report
        .applied
        .iter()
        .map(|row| {
            (
                row.package.name.as_str(),
                row.from.as_str(),
                row.to.as_str(),
                row.direct,
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            ("seroval", "1.7.4", "1.7.5", true),
            ("seroval-plugins", "1.7.4", "1.7.6", true),
            ("solid-js", "1.9.17", "1.9.18", true),
            ("seroval", "1.6.11", "1.6.12", false),
        ],
        "{report:?}"
    );
    // The undeclared copy keeps its own hold, and every edge pairs.
    let [hold] = skipped.as_slice() else {
        panic!("only the undeclared copy is held: {report:?}");
    };
    assert_eq!(hold.change, undeclared);
    assert_eq!(hold.reason, SkipReason::MultiVersionHeld);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    Ok(())
}

/// A planned transitive move lands although its holder changed its key: the declared `bundler`
/// move gives `plugin` a new peer context, whose requirement continues the old one, so the copy's
/// move is still proven and the trial keeps both rows.
#[tokio::test]
async fn a_move_whose_holder_changed_its_peer_context_lands() -> eyre::Result<()> {
    let lock = |bundler: &str, leaf: &str| {
        formatdoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  bundler:
                    specifier: ^8.4.0
                    version: {bundler}
                  plugin:
                    specifier: ^1.0.0
                    version: 1.0.0(bundler@{bundler})

            packages:

              bundler@{bundler}:
                resolution: {{integrity: sha512-b{bundler}}}

              leaf@{leaf}:
                resolution: {{integrity: sha512-l{leaf}}}

              plugin@1.0.0:
                resolution: {{integrity: sha512-p}}
                peerDependencies:
                  bundler: ^8.0.0

            snapshots:

              bundler@{bundler}: {{}}

              leaf@{leaf}: {{}}

              plugin@1.0.0(bundler@{bundler}):
                dependencies:
                  bundler: {bundler}
                  leaf: {leaf}
        "}
    };
    let (_directory, root, tool) = settling_project(
        &serde_json::json!({ "bundler": "^8.4.0", "plugin": "^1.0.0" }),
        &lock("8.4.0", "7.1.0"),
        &lock("8.4.1", "7.1.2"),
    )?;
    let declared = change("bundler", "8.4.0", "8.4.1", &[("app", ".")]);
    let accepted = transitive("leaf", "7.1.0", "7.1.2");
    let plan = Plan {
        changes: vec![declared.clone(), accepted.clone()],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(
        applied_names(&report),
        vec!["bundler", "leaf"],
        "{report:?}"
    );
    assert!(report.skipped.is_empty(), "{report:?}");
    Ok(())
}

/// A declared move whose new release no longer requires the planned transitive takes it out of the
/// lock: the transitive's move has nothing left to reach, so it neither landed nor is held.
#[tokio::test]
async fn a_transitive_its_parent_dropped_is_superseded() -> eyre::Result<()> {
    let lock = |plugin: &str, dependencies: &str, leaf: &str| {
        formatdoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  plugin:
                    specifier: ^1.0.0
                    version: {plugin}

            packages:

              plugin@{plugin}:
                resolution: {{integrity: sha512-p{plugin}}}
            {leaf}
            snapshots:

              plugin@{plugin}: {dependencies}
        "}
    };
    let leaf = "\n  leaf@7.1.0:\n    resolution: {integrity: sha512-l}\n";
    let (_directory, root, tool) = settling_project(
        &serde_json::json!({ "plugin": "^1.0.0" }),
        &lock("1.0.0", "{dependencies: {leaf: 7.1.0}}", leaf),
        &lock("1.1.0", "{}", ""),
    )?;
    let dropped = transitive("leaf", "7.1.0", "7.1.2");
    let plan = Plan {
        changes: vec![
            change("plugin", "1.0.0", "1.1.0", &[("app", ".")]),
            dropped.clone(),
        ],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(applied_names(&report), vec!["plugin"], "{report:?}");
    assert_eq!(report.superseded, vec![dropped], "{report:?}");
    assert!(report.skipped.is_empty(), "{report:?}");
    Ok(())
}

/// The same holds for a transitive the resolve was never handed, held because the root declares
/// another copy of it. Only requested moves can be superseded in the trial.
#[tokio::test]
async fn an_unrequested_copy_that_left_the_lock_is_absent_from_the_trial() -> eyre::Result<()> {
    let fixture = undeclared_copy(&issue_layout("16.5.0"))?;
    let settled = read(&fixture.root, "settled.yaml")?;
    let (header, _) = settled
        .split_once("snapshots:")
        .expect("fixture has snapshots");
    let header = header
        .replace("parent@1.0.0", "parent@1.1.0")
        .replace("version: 1.0.0", "version: 1.1.0");
    std::fs::write(
        fixture.root.join("settled.yaml"),
        format!("{header}snapshots:\n  parent@1.1.0: {{}}\n"),
    )?;

    let (_, report) = fixture.resolve().await?;

    assert!(report.superseded.is_empty(), "{report:?}");
    assert!(
        report
            .skipped
            .iter()
            .all(|skip| skip.change != fixture.undeclared),
        "{report:?}"
    );
    Ok(())
}

/// The issue's `inline-style-parser` run: the advance's copy stays at 0.2.7 for
/// `style-to-object` 1.0.14, and only a new `style-to-object` 2.0.2 binds a new 0.2.9 copy.
/// A copy added elsewhere is no landing of the planned one, so it is held, naming both.
#[tokio::test]
async fn a_target_copy_added_elsewhere_holds_the_transitive_advance() -> eyre::Result<()> {
    let before = indoc! {"
        lockfileVersion: '9.0'

        importers:

          .:
            dependencies:
              md:
                specifier: ^1.0.0
                version: 1.0.0
              style-to-js:
                specifier: ^1.1.21
                version: 1.1.21

        packages:

          inline-style-parser@0.2.7:
            resolution: {integrity: sha512-a}

          md@1.0.0:
            resolution: {integrity: sha512-b}

          style-to-js@1.1.21:
            resolution: {integrity: sha512-c}

          style-to-object@1.0.14:
            resolution: {integrity: sha512-d}

        snapshots:

          inline-style-parser@0.2.7: {}

          md@1.0.0: {}

          style-to-js@1.1.21:
            dependencies:
              style-to-object: 1.0.14

          style-to-object@1.0.14:
            dependencies:
              inline-style-parser: 0.2.7
    "};
    let after = indoc! {"
        lockfileVersion: '9.0'

        importers:

          .:
            dependencies:
              md:
                specifier: ^1.0.0
                version: 1.1.0
              style-to-js:
                specifier: ^1.1.21
                version: 1.1.21

        packages:

          inline-style-parser@0.2.7:
            resolution: {integrity: sha512-a}

          inline-style-parser@0.2.9:
            resolution: {integrity: sha512-e}

          md@1.1.0:
            resolution: {integrity: sha512-f}

          style-to-js@1.1.21:
            resolution: {integrity: sha512-c}

          style-to-object@1.0.14:
            resolution: {integrity: sha512-d}

          style-to-object@2.0.2:
            resolution: {integrity: sha512-g}

        snapshots:

          inline-style-parser@0.2.7: {}

          inline-style-parser@0.2.9: {}

          md@1.1.0:
            dependencies:
              style-to-object: 2.0.2

          style-to-js@1.1.21:
            dependencies:
              style-to-object: 1.0.14

          style-to-object@1.0.14:
            dependencies:
              inline-style-parser: 0.2.7

          style-to-object@2.0.2:
            dependencies:
              inline-style-parser: 0.2.9
    "};
    let (_directory, root, tool) = settling_project(
        &serde_json::json!({ "md": "^1.0.0", "style-to-js": "^1.1.21" }),
        before,
        after,
    )?;
    let planned = transitive("inline-style-parser", "0.2.7", "0.2.9");
    let plan = Plan {
        changes: vec![planned.clone()],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    // Only the importer's own move is a row; the new copy moved nothing.
    assert_eq!(applied_names(&report), vec!["md"], "{report:?}");
    let [hold] = report.skipped.as_slice() else {
        panic!("the advance is held: {report:?}");
    };
    assert_eq!(hold.change, planned);
    assert_eq!(hold.reason, SkipReason::ResolverConflict);
    assert_eq!(hold.offending, None);
    assert_eq!(
        hold.detail.as_deref(),
        Some(
            "style-to-object@1.0.14 still resolves inline-style-parser 0.2.7; \
                 inline-style-parser 0.2.9 is a new copy, bound by style-to-object@2.0.2"
        )
    );
    Ok(())
}

/// A transitive advance the settlement kept for one dependent and not for another is held, and
/// its move to the target for that one dependent is no row: the executor would count a row with
/// the advance's exact source and target as the advance landing, so the hold names the moves
/// instead.
/// The other dependent's move to another version is a collateral row of its own.
#[tokio::test]
async fn a_partly_advanced_copy_is_held_and_names_its_moves() -> eyre::Result<()> {
    use crate::lock::copy_tests::shared_copy;
    let (_directory, root, tool) = settling_project(
        &serde_json::json!({ "p": "^1.0.0", "q": "^1.0.0" }),
        &shared_copy("1.0.0", "1.0.0"),
        &shared_copy("1.2.0", "1.0.1"),
    )?;
    let planned = transitive("leaf", "1.0.0", "1.2.0");
    let plan = Plan {
        changes: vec![planned.clone()],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    let rows: Vec<(&str, &str)> = report
        .applied
        .iter()
        .map(|row| (row.from.as_str(), row.to.as_str()))
        .collect();
    assert_eq!(rows, vec![("1.0.0", "1.0.1")], "{report:?}");
    let [hold] = report.skipped.as_slice() else {
        panic!("the advance is held: {report:?}");
    };
    assert_eq!(hold.change, planned);
    assert_eq!(hold.reason, SkipReason::ResolverConflict);
    assert_eq!(
        hold.detail.as_deref(),
        Some(
            "the leaf 1.0.0 copy moved to 1.2.0 only for p@1.0.0; \
                 q@1.0.0 still resolves leaf 1.0.1"
        )
    );
    Ok(())
}

/// Two copies converging on one target are two changes: the copy the settlement left behind
/// is held, and the sibling copy that moved onto the same target keeps its applied row instead
/// of being folded into that hold.
#[tokio::test]
async fn a_sibling_copy_on_the_target_of_a_held_copy_keeps_its_row() -> eyre::Result<()> {
    use crate::lock::copy_tests::shared_copy;
    let (_directory, root, tool) = settling_project(
        &serde_json::json!({ "p": "^1.0.0", "q": "^1.0.0" }),
        &shared_copy("1.2.0", "1.3.0"),
        &shared_copy("1.2.0", "1.4.0"),
    )?;
    let older = transitive("leaf", "1.2.0", "1.4.0");
    let landed = transitive("leaf", "1.3.0", "1.4.0");
    let plan = Plan {
        changes: vec![older.clone(), landed.clone()],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    // The sibling's move is its own landing, reported once as applied.
    assert_eq!(report.applied, vec![landed], "{report:?}");
    // The held copy keeps a hold of its own that says nothing of the sibling's move.
    let [hold] = report.skipped.as_slice() else {
        panic!("only the older copy is held: {report:?}");
    };
    assert_eq!(hold.change, older);
    assert!(
        hold.detail
            .as_deref()
            .is_some_and(|detail| !detail.contains("1.3.0")),
        "{:?}",
        hold.detail
    );
    Ok(())
}

/// Applies only `replayed` of a plan that also prepared `withheld`, the way recovery replays
/// its accepted subset, against a scripted pnpm whose resolve settles on `after`.
async fn apply_withholding(
    before: &str,
    after: &str,
    withheld: &Change,
) -> eyre::Result<ApplyReport> {
    let (_directory, root, tool) = settling_project(
        &serde_json::json!({ "p": "^1.0.0", "q": "^1.0.0" }),
        before,
        after,
    )?;
    // The fixture's resolve never moves `q`; without member attribution its miss is the
    // ordinary hold rather than a rejected pin, so the round that moved `leaf` stands.
    let replayed = change("q", "1.0.0", "1.0.1", &[]);
    let plan = Plan {
        changes: vec![withheld.clone(), replayed.clone()],
        ..Plan::default()
    };
    let prepared = PreparedMutation::prepare(&tool, &project(&root), &plan).await?;
    let report = tool.apply(&prepared.subset(vec![replayed])?).await?;
    // The round that moved `leaf` was committed and judged, not rolled back.
    assert!(
        report
            .skipped
            .iter()
            .any(|row| row.change.package.name == "q"),
        "{report:?}"
    );
    assert_eq!(read(&root, "pnpm-lock.yaml")?, after);
    Ok(report)
}

/// A change left out of the resolve whose copy the rest of the plan moved for only some of
/// its dependents gets no row with its exact move, which the caller would credit as the
/// change landing.
#[tokio::test]
async fn a_withheld_copy_moved_for_some_dependents_is_not_reported_as_its_landing()
-> eyre::Result<()> {
    use crate::lock::copy_tests::shared_copy;
    let withheld = transitive("leaf", "1.0.0", "1.2.0");

    let report = apply_withholding(
        &shared_copy("1.0.0", "1.0.0"),
        &shared_copy("1.2.0", "1.0.0"),
        &withheld,
    )
    .await?;

    assert!(
        report.applied.iter().all(|row| row.package.name != "leaf"),
        "{report:?}"
    );
    Ok(())
}

/// A change left out of the resolve whose copy the rest of the plan replaced for every
/// dependent keeps the row with its exact move, so the caller credits the change as landed.
#[tokio::test]
async fn a_withheld_copy_replaced_for_every_dependent_keeps_its_row() -> eyre::Result<()> {
    use crate::lock::copy_tests::shared_copy;
    let withheld = transitive("leaf", "1.0.0", "1.2.0");

    let report = apply_withholding(
        &shared_copy("1.0.0", "1.0.0"),
        &shared_copy("1.2.0", "1.2.0"),
        &withheld,
    )
    .await?;

    assert!(report.applied.contains(&withheld), "{report:?}");
    Ok(())
}

/// A resolve that drops a tarball pin whose entry records no version settles on its moves
/// alone, so the planned move lands; only the run's final comparison of the two locks, which
/// cannot name the dropped release, fails and warns instead of listing rows.
#[tokio::test]
async fn a_dropped_release_no_row_can_name_does_not_reject_the_resolve() -> eyre::Result<()> {
    let before = indoc! {"
        lockfileVersion: '9.0'

        importers:

          .:
            dependencies:
              a:
                specifier: ^1.0.0
                version: 1.0.0

        packages:

          a@1.0.0:
            resolution: {integrity: sha512-a1}

          pin@https://codeload.github.com/org/pin/tar.gz/aaaa:
            resolution: {tarball: https://codeload.github.com/org/pin/tar.gz/aaaa}

        snapshots:

          a@1.0.0:
            dependencies:
              pin: https://codeload.github.com/org/pin/tar.gz/aaaa

          pin@https://codeload.github.com/org/pin/tar.gz/aaaa: {}
    "};
    let after = indoc! {"
        lockfileVersion: '9.0'

        importers:

          .:
            dependencies:
              a:
                specifier: ^1.0.0
                version: 1.1.0

        packages:

          a@1.1.0:
            resolution: {integrity: sha512-a2}

        snapshots:

          a@1.1.0: {}
    "};
    let (_directory, root, tool) =
        settling_project(&serde_json::json!({ "a": "^1.0.0" }), before, after)?;
    let planned = change("a", "1.0.0", "1.1.0", &[("app", ".")]);
    let plan = Plan {
        changes: vec![planned.clone()],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    // The resolve commits its planned move.
    assert_eq!(report.applied, [planned], "{report:?}");
    assert_eq!(read(&root, "pnpm-lock.yaml")?, after);

    // The final comparison fails on the dropped pin, which the run reports as a warning.
    let image = |lock: &str| {
        FileImages::from([(
            Utf8PathBuf::from("pnpm-lock.yaml"),
            Some(lock.as_bytes().to_vec()),
        )])
    };
    let compared = tool.compare_lock(&project(&root), &image(before), &image(after));
    assert!(
        matches!(compared, Err(CoreError::LockUnreadable(_))),
        "{compared:?}"
    );
    Ok(())
}

/// A requirement that changed its dependency group with its dependent's release credits no planned
/// move of its copy and reports none as a row or a warning: only the run's comparison of its first
/// and last lock may report it.
#[tokio::test]
async fn an_unpaired_requirement_is_neither_a_move_nor_a_warning() -> eyre::Result<()> {
    let lock = |a: &str, group: &str, leaf: &str| {
        formatdoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  a:
                    specifier: ^1.0.0
                    version: {a}

            packages:

              a@{a}:
                resolution: {{integrity: sha512-a{a}}}

              leaf@{leaf}:
                resolution: {{integrity: sha512-l{leaf}}}

            snapshots:

              a@{a}:
                {group}:
                  leaf: {leaf}

              leaf@{leaf}: {{}}
        "}
    };
    let (_directory, root, tool) = settling_project(
        &serde_json::json!({ "a": "^1.0.0" }),
        &lock("1.0.0", "dependencies", "1.0.0"),
        &lock("1.1.0", "optionalDependencies", "1.0.1"),
    )?;
    let planned = transitive("leaf", "1.0.0", "1.0.1");
    let plan = Plan {
        changes: vec![planned.clone()],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    // The importer's own move is the only row.
    assert_eq!(applied_names(&report), vec!["a"], "{report:?}");
    let [hold] = report.skipped.as_slice() else {
        panic!("the advance is held: {report:?}");
    };
    assert_eq!(hold.change, planned);
    assert!(
        hold.detail.as_deref().is_some_and(|detail| detail
            .contains("the lock does not pair the leaf 1.0.0 requirement of a@1.0.0")),
        "{hold:?}"
    );
    assert!(
        report
            .warnings
            .iter()
            .all(|warning| warning.kind != DiagnosticKind::UnpairedMove),
        "{:?}",
        report.warnings
    );
    Ok(())
}

/// A release-age exclusion query pnpm itself fails is a broken environment, not a resolver
/// verdict, so the apply fails before the update instead of holding the candidate.
#[tokio::test]
async fn a_failed_exclusion_query_fails_the_apply_before_the_update() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let (lock, plan) = single_direct_dependency(&root)?;
    let script =
        fake_pnpm_answering_exclusions(&root, "", "echo 'ERR_PNPM_CONFIG unreadable' >&2; exit 1")?;
    let tool = tool_with(&script)?;

    let error = apply(&tool, &project(&root), plan)
        .await
        .expect_err("an unreadable configuration must not be reported as held candidates");

    assert!(error.is_local_environment_failure(), "{error:?}");
    assert!(
        error.to_string().contains("effective configuration"),
        "{error}"
    );
    assert_eq!(legs(&root), [] as [String; 0]);
    assert_eq!(read(&root, "pnpm-lock.yaml")?, lock);
    Ok(())
}

/// The repair leg reads the exclusion setting too, and a failed read there is the same broken
/// environment: a transitive-only plan takes that leg, and the apply fails before any install.
#[tokio::test]
async fn a_failed_exclusion_query_fails_the_repair_leg_before_the_install() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let mut lock = workspace(
        &root,
        &[Importer {
            path: ".",
            name: "app",
            deps: vec![("parent", "^1.0.0", "1.0.0")],
        }],
    )?;
    lock.push_str(&package_entry("foo", "1.0.0"));
    lock.push_str(indoc! {"

        snapshots:
          parent@1.0.0:
            dependencies:
              foo: 1.0.0
    "});
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let script =
        fake_pnpm_answering_exclusions(&root, "", "echo 'ERR_PNPM_CONFIG unreadable' >&2; exit 1")?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![Change {
            direct: false,
            ..change("foo", "1.0.0", "1.1.0", &[])
        }],
        ..Plan::default()
    };

    let error = apply(&tool, &project(&root), plan)
        .await
        .expect_err("an unreadable configuration must not be reported as held candidates");

    assert!(error.is_local_environment_failure(), "{error:?}");
    assert!(
        error.to_string().contains("effective configuration"),
        "{error}"
    );
    assert_eq!(legs(&root), [] as [String; 0]);
    assert_eq!(read(&root, "pnpm-lock.yaml")?, lock);
    Ok(())
}

/// pnpm reads a scalar exclusion setting as one pattern per character, so the update carries
/// those patterns as its list and adds the pin only where none of them already exempts it.
#[tokio::test]
async fn a_scalar_exclusion_setting_keeps_pnpms_per_character_reading() -> eyre::Result<()> {
    for (scalar, expected) in [
        // No single character names `foo`, so its pin is appended.
        ("lodash", "l o d a s h foo@1.1.0"),
        // The `*` character already exempts every package, `foo` included.
        ("@corp/*", "@ c o r p / *"),
    ] {
        let (_dir, root) = tempdir_root()?;
        let (_, plan) = single_direct_dependency(&root)?;
        let script = fake_pnpm_answering_exclusions(
            &root,
            indoc! {r#"
                  *"update "*)
                    exit 0 ;;
            "#},
            &format!(
                "echo '{}'; exit 0",
                serde_json::json!({"minimumReleaseAgeExclude":scalar})
            ),
        )?;
        let tool = tool_with(&script)?;

        apply(&tool, &project(&root), plan).await?;

        let legs = legs(&root);
        let update = legs
            .iter()
            .find(|leg| leg.contains(" update "))
            .expect("the direct pin takes the joint update");
        let passed: Vec<&str> = update
            .split(' ')
            .filter_map(|arg| arg.strip_prefix("--config.minimumReleaseAgeExclude="))
            .collect();
        assert_eq!(passed.join(" "), expected, "{scalar}: {update}");
    }
    Ok(())
}

#[tokio::test]
async fn young_direct_and_transitive_targets_persist_exact_native_exclusions() -> eyre::Result<()> {
    for direct in [true, false] {
        assert_young_native_exclusions(direct, &[]).await?;
    }
    Ok(())
}

#[tokio::test]
async fn native_persistence_does_not_copy_effective_config_exclusions() -> eyre::Result<()> {
    for direct in [true, false] {
        assert_young_native_exclusions(direct, &["user-global-*", "external@9.0.0"]).await?;
    }
    Ok(())
}

/// The native exclusion rules before the run, and the ones persisted after it lands `foo@1.1.0`.
struct NativeRules<'a> {
    before: &'a [&'a str],
    persisted: &'a [&'a str],
}

const CORP_RULES: NativeRules<'static> = NativeRules {
    before: &["@corp/*", "foo@0.9.0"],
    persisted: &["@corp/*", "foo@1.1.0"],
};

/// A persisted admission keeps the native rules in pnpm's order: it joins the package's first
/// matching rule (here a negated one, ahead of which it gets its own), the stale rule the
/// negation shadows goes, and every other rule keeps its place and spelling, a backslash
/// included.
#[tokio::test]
async fn persisted_admissions_keep_the_native_rule_order() -> eyre::Result<()> {
    for direct in [true, false] {
        assert_young_native_exclusions_with(
            direct,
            &[],
            &NativeRules {
                before: &[r"back\slash", "!other@1.0.0", "foo@0.9.0", "@corp/*"],
                persisted: &[r"back\slash", "foo@1.1.0", "!other@1.0.0", "@corp/*"],
            },
        )
        .await?;
    }
    Ok(())
}

async fn assert_young_native_exclusions(
    direct: bool,
    effective_exclusions: &[&str],
) -> eyre::Result<()> {
    assert_young_native_exclusions_with(direct, effective_exclusions, &CORP_RULES).await
}

async fn assert_young_native_exclusions_with(
    direct: bool,
    effective_exclusions: &[&str],
    rules: &NativeRules<'_>,
) -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = write_young_pin_lock(&root, direct)?;
    let native_before = write_native_rules(&root, rules.before)?;
    let listing = serde_json::json!({"registry":"https://registry.npmjs.org/","minimumReleaseAge":10080,"minimumReleaseAgeExclude":effective_exclusions});
    let script = fake_pnpm_with_exclusions(
        &root,
        &formatdoc! {r#"
                  *"config list"*)
                    echo '{listing}'; exit 0 ;;
                  *"--frozen-lockfile"*)
                    grep -q 'foo@1.1.0' pnpm-workspace.yaml || exit 1
                    exit 0 ;;
                  *"update "*|*"install"*)
                    cp settled.yaml pnpm-lock.yaml; exit 0 ;;
            "#},
        effective_exclusions,
    )?;

    // The planner can admit a two-day-old security fix through its shorter window.
    // The adapter must retain that exact pin beneath pnpm's seven-day native gate.
    // The fixed January clock keeps the pin young even when this test runs months later.
    let cache = tempfile::tempdir()?;
    let now: jiff::Timestamp = "2026-01-18T00:00:00Z".parse()?;
    let tool = young_pin_tool(cache.path(), &script, now)?;
    let mut target = change("foo", "1.0.0", "1.1.0", &[("app", ".")]);
    target.direct = direct;
    if !direct {
        target.members.clear();
    }
    let plan = Plan {
        changes: vec![target],
        evaluated_at: Some(now),
        ..Plan::default()
    };
    let project = project(&root);
    let manifest_before = read(&root, "package.json")?;
    let mutation = PreparedMutation::prepare(&tool, &project, &plan).await?;
    let report = tool.apply(&mutation).await?;
    assert_eq!(applied_names(&report), vec!["foo"], "direct={direct}");
    // The apply records no exemption of its own: only the gate's verdicts decide them.
    assert_eq!(
        read(&root, "pnpm-workspace.yaml")?,
        native_before,
        "direct={direct}"
    );
    for exclusion in effective_exclusions {
        assert!(
            read(&root, ".git/legs.log")?.contains(exclusion),
            "effective config should remain available to repair CLI arguments"
        );
    }
    if direct {
        assert_joint_update_exempts_the_pin(&root, effective_exclusions)?;
    }

    // The gate admitted the two-day-old target, so its exact version is granted.
    let pins = [JudgedPin {
        name: "foo".to_string(),
        version: Version::new("1.1.0"),
        published_at: Some(now.checked_sub(jiff::SignedDuration::from_hours(48))?),
        admitted: true,
    }];
    let mut expected = mutation.journal().capture_state()?;
    let assessment = tool
        .assess_native_admissions(NativeAdmissionQuery {
            project: &project,
            pins: &pins,
            refused_at_start: &HashSet::new(),
            evaluated_at: now,
            snapshot: &expected,
        })
        .await?;
    assert_eq!(
        assessment.grants,
        [LockedVersion {
            name: "foo".to_string(),
            version: Version::new("1.1.0"),
        }],
        "direct={direct}"
    );
    let edit = assessment
        .edit
        .ok_or_else(|| eyre::eyre!("the grant changes the native settings"))?;
    // The application writes the edit unchanged, into the state the journal expects.
    expected.write_owned(&edit.path, &edit.contents)?;
    let native = read(&root, "pnpm-workspace.yaml")?;
    assert!(!native.contains("overrides:"), "{native}");
    assert_eq!(
        NativeAge::read(&root.join("pnpm-workspace.yaml"))?
            .exclusions
            .unwrap_or_default()
            .into_vec(),
        rules.persisted,
        "direct={direct}: {native}"
    );
    assert_eq!(
        tool.verify_lock_current(&project).await?.status,
        cooldown_core::LockStatus::Current,
        "the persisted exception must prevent stale_lock"
    );

    // Candidate rejection uses the same journal after the native write, so the exact
    // allowance disappears together with the rejected lock, as cooldown's own write.
    mutation.journal().restore_if_unchanged(&expected)?;
    assert_eq!(read(&root, "package.json")?, manifest_before);
    assert_eq!(read(&root, "pnpm-workspace.yaml")?, native_before);
    assert_eq!(read(&root, "pnpm-lock.yaml")?, lock);
    Ok(())
}

/// With no window configured anywhere, the floor is the one the manager applies by itself:
/// pnpm 11 holds a two-hour-old admitted version for a day, so it is granted, while pnpm 10
/// applies no window and grants nothing.
#[tokio::test]
async fn the_native_floor_defaults_to_the_managers_builtin_window() -> eyre::Result<()> {
    for (version, granted) in [("11.8.0", true), ("10.14.0", false)] {
        let (_dir, root) = tempdir_root()?;
        single_direct_dependency(&root)?;
        std::fs::write(root.join("pnpm-workspace.yaml"), "packages: []\n")?;
        let script = fake_pnpm_with_exclusions(
            &root,
            &formatdoc! {r#"
                  *"config list"*)
                    echo '{{"registry":"https://registry.npmjs.org/"}}'; exit 0 ;;
                  *"--version"*)
                    echo '{version}'; exit 0 ;;
            "#},
            &[],
        )?;
        let tool = tool_with(&script)?;
        let now: jiff::Timestamp = "2026-01-18T00:00:00Z".parse()?;
        let pins = [JudgedPin {
            name: "foo".to_string(),
            version: Version::new("1.0.0"),
            published_at: Some(now.checked_sub(jiff::SignedDuration::from_hours(2))?),
            admitted: true,
        }];

        let snapshot =
            ProjectMutationJournal::capture(&root, ["pnpm-lock.yaml", "pnpm-workspace.yaml"])?
                .capture_state()?;
        let assessment = tool
            .assess_native_admissions(NativeAdmissionQuery {
                project: &project(&root),
                pins: &pins,
                refused_at_start: &HashSet::new(),
                evaluated_at: now,
                snapshot: &snapshot,
            })
            .await?;

        assert_eq!(!assessment.grants.is_empty(), granted, "pnpm {version}");
        assert_eq!(assessment.edit.is_some(), granted, "pnpm {version}");
    }
    Ok(())
}

/// The answer of a scripted pnpm whose frozen verification passes and records itself under
/// the cache it was given, as pnpm does.
const RECORDS_AND_PASSES: &str =
    r#"test -n "$cache" || exit 1; echo '{}' > "$cache/lockfile-verified.jsonl"; exit $?"#;

/// A verification that passes without recording itself under the cache cooldown gave it ran
/// under another cache, as a pnpmfile can arrange, so its verdict is an error from a pnpm that
/// records its verifications, unless pnpm trusts the lock and verifies nothing; an earlier
/// pnpm records nothing, so its pass stands.
#[tokio::test]
async fn a_pass_recorded_elsewhere_is_not_trusted() -> eyre::Result<()> {
    for (version, trust, trusted) in [
        ("11.8.0", "null", false),
        ("11.8.0", "true", true),
        ("10.34.9", "null", true),
    ] {
        let (_dir, root) = tempdir_root()?;
        single_direct_dependency(&root)?;
        let script = fake_pnpm_with_exclusions(
            &root,
            &formatdoc! {r#"
                  *"config list"*)
                    echo '{{"minimumReleaseAge":1440,"trustLockfile":{trust}}}'; exit 0 ;;
                  *"--version"*)
                    echo '{version}'; exit 0 ;;
                  *"--frozen-lockfile"*)
                    exit 0 ;;
            "#},
            &[],
        )?;
        let tool = tool_with(&script)?;

        let verdict = probe(&tool, &project(&root)).await;

        if trusted {
            assert_eq!(verdict?, None, "pnpm {version}, trust {trust}");
        } else {
            std::assert_matches!(
                verdict,
                Err(CoreError::System(message))
                    if message.contains("did not use the verification cache")
            );
        }
    }
    Ok(())
}

/// A lock whose every version the gate knows to be older than pnpm's window, by a publish
/// time from the registry pnpm resolves it from, gives the age gate nothing to refuse, so no
/// verification runs; one version of unknown publish time, a young one, or one whose origin
/// pnpm's routing leaves unproven makes it run.
#[tokio::test]
async fn a_lock_known_to_be_mature_runs_no_verification() -> eyre::Result<()> {
    let public = r#"{"registry":"https://registry.npmjs.org/"}"#;
    let mirrored = r#"{"registry":"https://npm.mirror.example/"}"#;
    for (routing, mature_skips) in [(public, true), (mirrored, false), ("", false)] {
        let (_dir, root) = tempdir_root()?;
        single_direct_dependency(&root)?;
        let routing_answer = if routing.is_empty() {
            r#"if [ "$NPM_CONFIG_IGNORE_PNPMFILE" = true ]; then echo '{}'; exit 0; fi; echo 'unreachable' >&2; exit 1"#.to_string()
        } else {
            format!("echo '{routing}'; exit 0")
        };
        let script = fake_pnpm_with_exclusions(
            &root,
            &formatdoc! {r#"
                *"config list"*)
                    {routing_answer} ;;
                *"--frozen-lockfile"*)
                    {RECORDS_AND_PASSES} ;;
            "#},
            &[],
        )?;
        let tool = tool_with(&script)?;
        let project = project(&root);
        let now: jiff::Timestamp = "2026-11-20T00:00:00Z".parse()?;
        let locked = registry_version_lines(&Pnpm::parse(&read_lock::<Pnpm>(&project)?)?);
        let published_at =
            |age_hours: i64| now.checked_sub(jiff::SignedDuration::from_hours(age_hours));
        let mut published = HashMap::new();
        for (name, versions) in &locked {
            for version in versions {
                published.insert(
                    LockedVersion {
                        name: name.clone(),
                        version: Version::new(version.as_str()),
                    },
                    published_at(24 * 30)?,
                );
            }
        }
        let verifications = || {
            legs(&root)
                .iter()
                .filter(|leg| leg.contains("--frozen-lockfile"))
                .count()
        };
        let run = |published: HashMap<LockedVersion, jiff::Timestamp>| {
            let tool = &tool;
            let project = &project;
            async move {
                tool.native_gate_refusal(
                    NativeGateQuery {
                        project,
                        published: &published,
                        evaluated_at: now,
                    },
                    &mut gate_state(project)?,
                )
                .await
            }
        };

        assert_eq!(run(published.clone()).await?, None);
        let expected = usize::from(!mature_skips);
        assert_eq!(verifications(), expected, "routing {routing:?}");
        if !mature_skips {
            continue;
        }

        let mut young = published.clone();
        if let Some(time) = young.values_mut().next() {
            *time = published_at(2)?;
        }
        assert_eq!(run(young).await?, None);
        assert_eq!(verifications(), 1);

        assert_eq!(run(HashMap::new()).await?, None);
        assert_eq!(verifications(), 2);
    }
    Ok(())
}

/// A pnpmfile's `updateConfig` hook can set a window that pnpm's configuration queries do not
/// report, so wherever one may be loaded the verification runs even for a lock known to be
/// mature, or with no window configured: a default pnpmfile of either kind beside the lock, or
/// one the effective configuration names.
#[tokio::test]
async fn a_pnpmfile_that_may_be_loaded_always_runs_the_verification() -> eyre::Result<()> {
    let public = r#"{"registry":"https://registry.npmjs.org/"}"#;
    let configured = r#"{"registry":"https://registry.npmjs.org/","pnpmfile":["/repo/hooks.cjs"]}"#;
    let cases = [
        (Some(".pnpmfile.cjs"), public, "1440", true),
        (Some(".pnpmfile.mjs"), public, "1440", true),
        (None, configured, "1440", true),
        (Some(".pnpmfile.cjs"), public, "0", true),
        (None, public, "1440", false),
        (None, public, "0", false),
    ];
    for (file, routing, window, verifies) in cases {
        let mut routing: serde_json::Value = serde_json::from_str(routing)?;
        routing["minimumReleaseAge"] = serde_json::from_str(window)?;
        let (_dir, root) = tempdir_root()?;
        single_direct_dependency(&root)?;
        if let Some(file) = file {
            std::fs::write(root.join(file), "module.exports = {}\n")?;
        }
        let script = fake_pnpm_with_exclusions(
            &root,
            &formatdoc! {r#"
                  *"config list"*)
                    echo '{routing}'; exit 0 ;;
                  *"--frozen-lockfile"*)
                    {RECORDS_AND_PASSES} ;;
            "#},
            &[],
        )?;
        let tool = tool_with(&script)?;
        let project = project(&root);
        let now: jiff::Timestamp = "2026-11-20T00:00:00Z".parse()?;
        let a_month_ago = now.checked_sub(jiff::SignedDuration::from_hours(24 * 30))?;
        let locked = registry_version_lines(&Pnpm::parse(&read_lock::<Pnpm>(&project)?)?);
        let published: HashMap<LockedVersion, jiff::Timestamp> = locked
            .iter()
            .flat_map(|(name, versions)| {
                versions.iter().map(move |version| {
                    (
                        LockedVersion {
                            name: name.clone(),
                            version: Version::new(version.as_str()),
                        },
                        a_month_ago,
                    )
                })
            })
            .collect();

        let verdict = tool
            .native_gate_refusal(
                NativeGateQuery {
                    project: &project,
                    published: &published,
                    evaluated_at: now,
                },
                &mut gate_state(&project)?,
            )
            .await?;

        assert_eq!(verdict, None);
        let verifications = legs(&root)
            .iter()
            .filter(|leg| leg.contains("--frozen-lockfile"))
            .count();
        assert_eq!(
            verifications,
            usize::from(verifies),
            "{file:?}, {routing}, window {window}"
        );
    }
    Ok(())
}

/// A pnpmfile may route a scope without pnpm's configuration queries reporting it, so where
/// one may be loaded an integrity-only entry, whose registry is the configured one, proves no
/// origin, while an entry recording its public tarball URL still does; without one, both do.
#[tokio::test]
async fn a_pnpmfile_leaves_only_recorded_urls_as_origin_proof() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    std::fs::write(
        root.join("pnpm-lock.yaml"),
        indoc! {"
            lockfileVersion: '9.0'

            packages:

              lodash@4.17.21:
                resolution: {integrity: sha512-a}

              is-number@7.0.0:
                resolution: {integrity: sha512-b, tarball: https://registry.npmjs.org/is-number/-/is-number-7.0.0.tgz}
        "},
    )?;
    let script = fake_pnpm_with_exclusions(
        &root,
        indoc! {r#"
              *"config list"*)
                echo '{"registry":"https://registry.npmjs.org/"}'; exit 0 ;;
        "#},
        &[],
    )?;
    let tool = tool_with(&script)?;
    let project = project(&root);
    let entries = Pnpm::parse(&read_lock::<Pnpm>(&project)?)?;
    let proven_names = || async {
        let proven = tool
            .origin_proven_versions(&project, &entries)
            .await
            .ok_or_else(|| eyre::eyre!("pnpm's routing was read"))?;
        let mut names: Vec<String> = proven.into_keys().collect();
        names.sort_unstable();
        eyre::Ok(names)
    };

    assert_eq!(proven_names().await?, ["is-number", "lodash"]);

    std::fs::write(root.join(".pnpmfile.cjs"), "module.exports = {}\n")?;
    assert_eq!(proven_names().await?, ["is-number"]);
    Ok(())
}

/// pnpm decides a package by its first matching rule from 10.19.0 up to 11.9.0, so there a rule
/// behind an earlier match for its package goes; 10.18 folds the list into one name matcher,
/// where `@team/safe-legacy` re-includes the package `!*-legacy` excluded, 11.9.0 on joins the
/// matching exact rules, and a version that cannot be read may be either, so they all keep
/// every rule.
#[tokio::test]
async fn only_a_first_match_pnpm_loses_its_shadowed_rules() -> eyre::Result<()> {
    let rules = ["@team/*", "!*-legacy", "@team/safe-legacy"];
    for (version, kept) in [
        ("echo 11.8.0; exit 0", false),
        ("echo 10.18.0; exit 0", true),
        ("echo 11.16.0; exit 0", true),
        ("echo 'unreadable' >&2; exit 1", true),
    ] {
        let (_dir, root) = tempdir_root()?;
        single_direct_dependency(&root)?;
        write_native_rules(&root, &rules)?;
        let script = fake_pnpm_with_exclusions(
            &root,
            &formatdoc! {r#"
                  *"config list"*)
                    echo '{{"registry":"https://registry.npmjs.org/","minimumReleaseAge":10080}}'; exit 0 ;;
                  *"--version"*)
                    {version} ;;
            "#},
            &[],
        )?;
        let tool = tool_with(&script)?;
        let snapshot =
            ProjectMutationJournal::capture(&root, ["pnpm-lock.yaml", "pnpm-workspace.yaml"])?
                .capture_state()?;

        let assessment = tool
            .assess_native_admissions(NativeAdmissionQuery {
                project: &project(&root),
                pins: &[],
                refused_at_start: &HashSet::new(),
                evaluated_at: jiff::Timestamp::now(),
                snapshot: &snapshot,
            })
            .await?;

        let written = match assessment.edit {
            Some(edit) => NativeAge::parse(
                &String::from_utf8(edit.contents)?,
                &root.join("pnpm-workspace.yaml"),
            )?
            .exclusions
            .unwrap_or_default()
            .into_vec(),
            None => rules.iter().map(ToString::to_string).collect(),
        };
        let expected: &[&str] = if kept {
            &rules
        } else {
            &["@team/*", "!*-legacy"]
        };
        assert_eq!(written, expected, "{version}");
    }
    Ok(())
}

/// One young-version refusal pnpm prints, listing `listed` of `counted` refused entries, each
/// named `<prefix>-<index>@1.0.0`, with the tail pnpm closes a truncated list with.
fn age_refusal(prefix: &str, listed: std::ops::Range<usize>, counted: usize) -> String {
    let shown = listed.len();
    let mut lines = vec![format!(
        "[ERR_PNPM_MINIMUM_RELEASE_AGE_VIOLATION] {counted} lockfile entries failed verification:"
    )];
    lines.extend(listed.map(|index| {
        format!(
            "  {prefix}-{index:02}@1.0.0 was published at 2026-11-19T00:00:00.000Z, within the minimumReleaseAge cutoff (2026-11-06T00:00:00.000Z)"
        )
    }));
    if counted > shown {
        lines.push(format!("  \u{2026}and {} more", counted - shown));
    }
    lines.join("\n") + "\n"
}

/// pnpm lists at most 20 refusals, so the verdict on the starting lock runs again with the
/// versions found so far exempt on the command line, beside the project's own list, until pnpm
/// names the rest; a trial's verdict reads a truncated report as the failure it is.
#[tokio::test]
async fn the_starting_verdict_names_refusals_past_the_listed_twenty() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    single_direct_dependency(&root)?;
    let first = age_refusal("pkg", 0..20, 25);
    let rest = age_refusal("pkg", 20..25, 5);
    let script = fake_pnpm_with_exclusions(
        &root,
        &formatdoc! {r#"
              *"--frozen-lockfile"*"minimumReleaseAgeExclude="*)
                printf '%s' '{rest}' >&2; exit 1 ;;
              *"--frozen-lockfile"*)
                printf '%s' '{first}' >&2; exit 1 ;;
        "#},
        &["@corp/*"],
    )?;
    let tool = tool_with(&script)?;
    let project = project(&root);
    let query = NativeGateQuery {
        project: &project,
        published: &HashMap::new(),
        evaluated_at: jiff::Timestamp::now(),
    };

    let refusal = tool
        .native_gate_baseline(query, &mut gate_state(&project)?)
        .await?
        .ok_or_else(|| eyre::eyre!("the starting lock is refused"))?;

    let named: Vec<String> = refusal
        .versions
        .iter()
        .map(|version| format!("{}@{}", version.name, version.version))
        .collect();
    let expected: Vec<String> = (0..25)
        .map(|index| format!("pkg-{index:02}@1.0.0"))
        .collect();
    assert_eq!(named, expected);
    let verifications: Vec<String> = legs(&root)
        .into_iter()
        .filter(|leg| leg.contains("--frozen-lockfile"))
        .collect();
    assert_eq!(verifications.len(), 2, "{verifications:?}");
    assert!(!verifications[0].contains("minimumReleaseAgeExclude"));
    let exempt: Vec<&str> = verifications[1]
        .split(' ')
        .filter_map(|arg| arg.strip_prefix("--config.minimumReleaseAgeExclude="))
        .collect();
    let mut expected_exempt = vec!["@corp/*".to_string()];
    expected_exempt.extend((0..20).map(|index| format!("pkg-{index:02}@1.0.0")));
    assert_eq!(exempt, expected_exempt);

    std::assert_matches!(
        tool.native_gate_refusal(query, &mut gate_state(&project)?)
            .await,
        Err(CoreError::Tool { .. })
    );
    Ok(())
}

/// A verdict on the starting lock that names nothing new, as when pnpm ignores the exclusions
/// it was given, or that keeps naming new versions past every entry of the lock, is an error
/// rather than a partial list.
#[tokio::test]
async fn a_starting_verdict_that_names_nothing_new_is_an_error() -> eyre::Result<()> {
    let stuck = format!(
        "printf '%s' '{}' >&2; exit 1",
        age_refusal("pkg", 0..20, 25)
    );
    let runaway = indoc! {r#"
        run=$(cat "$fixture_root/runs" 2>/dev/null || echo 0)
        echo $((run + 1)) > "$fixture_root/runs"
        { echo "[ERR_PNPM_MINIMUM_RELEASE_AGE_VIOLATION] 21 lockfile entries failed verification:"; index=0; while [ $index -lt 20 ]; do echo "  run$run-pkg-$index@1.0.0 was published at 2026-11-19T00:00:00.000Z, within the minimumReleaseAge cutoff (2026-11-06T00:00:00.000Z)"; index=$((index + 1)); done; echo "  …and 1 more"; } >&2; exit 1
    "#};
    for (answer, runs, reason) in [
        (stuck.as_str(), 2, "already exempts"),
        (runaway, 2, "past every entry"),
    ] {
        let (_dir, root) = tempdir_root()?;
        single_direct_dependency(&root)?;
        let script = fake_pnpm_with_exclusions(
            &root,
            &formatdoc! {r#"
                *"--frozen-lockfile"*)
                    {answer} ;;
            "#},
            &[],
        )?;
        let tool = tool_with(&script)?;

        let project = project(&root);
        let verdict = tool
            .native_gate_baseline(
                NativeGateQuery {
                    project: &project,
                    published: &HashMap::new(),
                    evaluated_at: jiff::Timestamp::now(),
                },
                &mut gate_state(&project)?,
            )
            .await;

        std::assert_matches!(
            verdict,
            Err(CoreError::System(message)) if message.contains(reason)
        );
        let verifications = legs(&root)
            .iter()
            .filter(|leg| leg.contains("--frozen-lockfile"))
            .count();
        assert_eq!(verifications, runs, "{reason}");
    }
    Ok(())
}

/// Without a window, pnpm's age gate has nothing to refuse, so no verification runs: neither
/// when the window is set to zero nor under a pnpm whose built-in default is none.
#[tokio::test]
async fn no_window_runs_no_verification() -> eyre::Result<()> {
    for (window, version) in [("0", "11.8.0"), ("null", "10.34.9")] {
        let (_dir, root) = tempdir_root()?;
        single_direct_dependency(&root)?;
        let script = fake_pnpm_with_exclusions(
            &root,
            &formatdoc! {r#"
                  *"config list"*)
                    echo '{{"registry":"https://registry.npmjs.org/","minimumReleaseAge":{window}}}'; exit 0 ;;
                  *"--version"*)
                    echo '{version}'; exit 0 ;;
            "#},
            &[],
        )?;
        let tool = tool_with(&script)?;

        assert_eq!(probe(&tool, &project(&root)).await?, None);
        assert!(
            !legs(&root)
                .iter()
                .any(|leg| leg.contains("--frozen-lockfile")),
            "window {window}, pnpm {version}: {:?}",
            legs(&root)
        );
    }
    Ok(())
}

/// Only a passing frozen verification publishes its scratch rewrite to the checkout.
#[tokio::test]
async fn a_verification_publishes_only_a_passing_lock() -> eyre::Result<()> {
    let refusal = format!("printf '%s' '{}' >&2; exit 1", age_refusal("pkg", 0..1, 1));
    let failure = "echo '[ERR_PNPM_META_FETCH_FAIL] registry unreachable' >&2; exit 1";
    for (verdict, publishes, fails) in [
        (RECORDS_AND_PASSES, true, false),
        (refusal.as_str(), false, false),
        (failure, false, true),
    ] {
        let (_dir, root) = tempdir_root()?;
        single_direct_dependency(&root)?;
        let script = fake_pnpm_with_exclusions(
            &root,
            &formatdoc! {r#"
                  *"--frozen-lockfile"*)
                    echo '# verified' >> pnpm-lock.yaml; {verdict} ;;
            "#},
            &[],
        )?;
        let tool = tool_with(&script)?;
        let project = project(&root);
        let original = std::fs::read_to_string(root.join("pnpm-lock.yaml"))?;
        let journal =
            ProjectMutationJournal::capture(&root, ["pnpm-lock.yaml", "pnpm-workspace.yaml"])?;
        let mut expected = journal.state_for(&journal)?;

        let verdict = tool
            .native_gate_refusal(
                NativeGateQuery {
                    project: &project,
                    published: &HashMap::new(),
                    evaluated_at: jiff::Timestamp::now(),
                },
                &mut expected,
            )
            .await;

        let rewritten = if publishes {
            format!("{original}# verified\n")
        } else {
            original.clone()
        };
        assert_eq!(read_lock::<Pnpm>(&project)?, rewritten, "fails {fails}");
        // A fetch failure is pnpm's own error, never a lock conflict.
        if fails {
            std::assert_matches!(verdict, Err(CoreError::Tool { .. }));
        } else {
            verdict?;
        }
        journal.restore_if_unchanged(&expected)?;
        assert_eq!(read_lock::<Pnpm>(&project)?, original);
    }
    Ok(())
}

#[tokio::test]
async fn an_independent_edit_survives_verification_and_rollback() -> eyre::Result<()> {
    use std::time::Duration;

    let refusal = format!("printf '%s' '{}' >&2; exit 1", age_refusal("pkg", 0..1, 1));
    for verdict in [RECORDS_AND_PASSES, refusal.as_str()] {
        let (_dir, root) = tempdir_root()?;
        single_direct_dependency(&root)?;
        let script = fake_pnpm(
            &root,
            &formatdoc! {r#"
            *"--frozen-lockfile"*)
              echo '# pnpm wrote this in scratch' >> pnpm-lock.yaml
              touch "$fixture_root/verifying"
              attempts=0
              while [ ! -e "$fixture_root/edited" ] && [ "$attempts" -lt 500 ]; do
                sleep 0.01
                attempts=$((attempts + 1))
              done
              {verdict} ;;
        "#},
        )?;
        let tool = tool_with(&script)?;
        let project = project(&root);
        let original = read_lock::<Pnpm>(&project)?;
        let independent = format!("{original}# independent edit\n");
        let journal =
            ProjectMutationJournal::capture(&root, ["pnpm-lock.yaml", "pnpm-workspace.yaml"])?;
        let mut expected = journal.state_for(&journal)?;

        let edit = async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !root.join("verifying").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await?;
            std::fs::write(root.join("pnpm-lock.yaml"), &independent)?;
            std::fs::write(root.join("edited"), "")?;
            Ok::<_, eyre::Report>(())
        };
        let (verified, edited) =
            tokio::join!(tool.verify_native_gate(&project, &[], &mut expected), edit,);

        edited?;
        assert!(
            matches!(verified, Err(CoreError::LockConflict(_))),
            "{:?}",
            verified.as_ref().err()
        );
        assert!(journal.restore_if_unchanged(&expected).is_err());
        assert_eq!(read_lock::<Pnpm>(&project)?, independent);
    }
    Ok(())
}

#[tokio::test]
async fn an_older_pnpm_with_a_hook_cannot_start_lock_verification() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    single_direct_dependency(&root)?;
    std::fs::write(root.join(".pnpmfile.cjs"), "module.exports = {};")?;
    let script = fake_pnpm(&root, "  '--version') echo 11.8.0; exit 0 ;;")?;
    let tool = tool_with(&script)?;
    let project = project(&root);
    let before = read_lock::<Pnpm>(&project)?;

    let verdict = tool
        .verify_native_gate(&project, &[], &mut gate_state(&project)?)
        .await;

    assert!(matches!(verdict, Err(CoreError::System(reason)) if reason.contains("11.28.1")));
    assert!(
        legs(&root)
            .iter()
            .all(|leg| !leg.contains("--frozen-lockfile"))
    );
    assert_eq!(read_lock::<Pnpm>(&project)?, before);
    Ok(())
}

#[tokio::test]
async fn a_lock_resolving_an_outside_archive_cannot_cross_the_copy_boundary() -> eyre::Result<()> {
    let outside = indoc! {"
        lockfileVersion: '9.0'
        importers:
          .:
            dependencies:
              archive:
                specifier: '../archive.tgz'
                version: archive@file:../archive.tgz
    "};
    for seed in [false, true] {
        let (_dir, root) = tempdir_root()?;
        single_direct_dependency(&root)?;
        if seed {
            std::fs::write(root.join("pnpm-lock.yaml"), outside)?;
        }
        let script = fake_pnpm(
            &root,
            &formatdoc! {r#"
            *"--frozen-lockfile"*)
              cat > pnpm-lock.yaml <<'LOCK'
            {outside}LOCK
              {RECORDS_AND_PASSES} ;;
            "#},
        )?;
        let tool = tool_with(&script)?;
        let project = project(&root);
        let before = read_lock::<Pnpm>(&project)?;

        let verdict = tool
            .verify_native_gate(&project, &[], &mut gate_state(&project)?)
            .await;

        std::assert_matches!(
            verdict.err(),
            Some(CoreError::System(reason)) if reason.contains("outside the workspace")
        );
        assert_eq!(read_lock::<Pnpm>(&project)?, before);
        assert_eq!(
            legs(&root)
                .iter()
                .any(|leg| leg.contains("--frozen-lockfile")),
            !seed
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_hook_enabled_run_uses_the_probed_path_but_not_its_bootstrap_lock() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    single_direct_dependency(&root)?;
    std::fs::write(root.join(".pnpmfile.cjs"), "module.exports = {};")?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
        '--version')
          echo '# bootstrap write' >> pnpm-lock.yaml
          printf '%s' "$PWD" > "$fixture_root/.git/version-cwd"
          echo 11.28.1; exit 0 ;;
        *"--frozen-lockfile"*)
          test "$PWD" = "$(cat "$fixture_root/.git/version-cwd")" || exit 2
          if grep -q 'bootstrap write' pnpm-lock.yaml; then exit 3; fi
          echo '# verified' >> pnpm-lock.yaml; exit 0 ;;
    "#},
    )?;
    let tool = tool_with(&script)?;
    let project = project(&root);
    let before = read_lock::<Pnpm>(&project)?;

    assert!(
        tool.verify_native_gate(&project, &[], &mut gate_state(&project)?)
            .await?
            .is_none()
    );
    assert_eq!(
        read_lock::<Pnpm>(&project)?,
        format!("{before}# verified\n")
    );
    Ok(())
}

/// Two projects never share a verification cache, so registry metadata fetched with one
/// project's credentials never serves another.
#[tokio::test]
async fn each_project_verifies_under_its_own_cache() -> eyre::Result<()> {
    let (_first_dir, first) = tempdir_root()?;
    let (_second_dir, second) = tempdir_root()?;
    let script = fake_pnpm_with_exclusions(
        &first,
        &formatdoc! {r#"
            *"--frozen-lockfile"*)
                {RECORDS_AND_PASSES} ;;
        "#},
        &[],
    )?;
    let tool = tool_with(&script)?;
    for root in [&first, &second, &first] {
        single_direct_dependency(root)?;
        assert_eq!(probe(&tool, &project(root)).await?, None);
    }
    // The scripted pnpm logs each run in the project it runs in.
    let cache_of = |root: &Utf8Path| -> BTreeSet<String> {
        legs(root)
            .iter()
            .filter(|leg| leg.contains("--frozen-lockfile"))
            .filter_map(|leg| {
                leg.split(' ')
                    .find_map(|arg| arg.strip_prefix("--config.cache-dir="))
                    .map(ToString::to_string)
            })
            .collect()
    };
    let (first_caches, second_caches) = (cache_of(&first), cache_of(&second));
    assert_eq!(first_caches.len(), 1, "{first_caches:?}");
    assert_eq!(second_caches.len(), 1, "{second_caches:?}");
    assert!(first_caches.is_disjoint(&second_caches));
    Ok(())
}

/// Every probe runs under the same cooldown-owned cache, so the registry metadata stays warm,
/// and finds no verification record there: the one an earlier probe left is removed first.
#[tokio::test]
async fn every_probe_removes_the_verification_records_first() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    single_direct_dependency(&root)?;
    // The scripted pnpm fails when it finds a record, then leaves one, as a passing
    // verification does.
    let script = fake_pnpm_with_exclusions(
        &root,
        indoc! {r#"
              *"--frozen-lockfile"*)
                test -n "$cache" || exit 1
                if [ -e "$cache/lockfile-verified.jsonl" ]; then echo "record found" >&2; exit 1; fi
                echo '{}' > "$cache/lockfile-verified.jsonl"; exit $? ;;
        "#},
        &[],
    )?;
    let tool = tool_with(&script)?;

    for _ in 0..2 {
        assert_eq!(probe(&tool, &project(&root)).await?, None);
    }
    let caches: BTreeSet<String> = legs(&root)
        .into_iter()
        .filter(|leg| leg.contains("--frozen-lockfile"))
        .filter_map(|leg| {
            leg.split(' ')
                .find_map(|arg| arg.strip_prefix("--config.cache-dir="))
                .map(ToString::to_string)
        })
        .collect();
    assert_eq!(caches.len(), 1, "{caches:?}");
    Ok(())
}

/// A record that cannot be removed fails the probe rather than being trusted.
#[test]
fn records_that_cannot_be_removed_fail_the_probe() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    clear_verification_records(&root)?;
    std::fs::create_dir(root.join(VERIFICATION_RECORDS))?;
    std::assert_matches!(
        clear_verification_records(&root),
        Err(CoreError::Filesystem(_))
    );
    Ok(())
}

/// The floor a grant is judged against is pnpm's effective window, whatever the workspace
/// file says: an environment window of an hour makes a two-hour-old admitted version mature
/// despite the file's week.
#[tokio::test]
async fn the_effective_window_decides_the_floor() -> eyre::Result<()> {
    for (minutes, granted) in [("60", false), ("10080", true)] {
        let (_dir, root) = tempdir_root()?;
        let mut lock = workspace(
            &root,
            &[Importer {
                path: ".",
                name: "app",
                deps: vec![("foo", "^1.0.0", "1.0.0"), ("bar", "^1.0.0", "1.0.0")],
            }],
        )?;
        lock.push('\n');
        std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            indoc! {"
                packages: []
                minimumReleaseAge: 10080
            "},
        )?;
        let script = fake_pnpm_with_exclusions(
            &root,
            &formatdoc! {r#"
                  *"config list"*)
                    echo '{{"registry":"https://registry.npmjs.org/","minimumReleaseAge":{minutes}}}'; exit 0 ;;
            "#},
            &[],
        )?;
        let tool = tool_with(&script)?;
        let now: jiff::Timestamp = "2026-01-18T00:00:00Z".parse()?;
        let two_hours_ago = Some(now.checked_sub(jiff::SignedDuration::from_hours(2))?);
        let pins = [
            JudgedPin {
                name: "foo".to_string(),
                version: Version::new("1.0.0"),
                published_at: two_hours_ago,
                admitted: true,
            },
            JudgedPin {
                name: "bar".to_string(),
                version: Version::new("1.0.0"),
                published_at: two_hours_ago,
                admitted: false,
            },
        ];
        let snapshot =
            ProjectMutationJournal::capture(&root, ["pnpm-lock.yaml", "pnpm-workspace.yaml"])?
                .capture_state()?;

        let assessment = tool
            .assess_native_admissions(NativeAdmissionQuery {
                project: &project(&root),
                pins: &pins,
                refused_at_start: &HashSet::new(),
                evaluated_at: now,
                snapshot: &snapshot,
            })
            .await?;

        assert_eq!(!assessment.grants.is_empty(), granted, "window {minutes}");
    }
    Ok(())
}

/// The native backstop runs pnpm's own frozen verification under cooldown's own cache, with
/// no shortcut past it for a lock pnpm believes it installed before, and names the versions a
/// minimum-age refusal lists, while a stale lock or any other failure stays an error.
#[tokio::test]
async fn the_native_backstop_reads_only_minimum_age_refusals_as_refusals() -> eyre::Result<()> {
    let refusal = indoc! {"
        [ERR_PNPM_MINIMUM_RELEASE_AGE_VIOLATION] 1 lockfile entries failed verification:
          @sentry/types@5.30.0 was published at 2021-01-13T11:40:12.849Z, within the minimumReleaseAge cutoff (2020-09-01T00:00:38.279Z)
    "};
    let cases = [
        (RECORDS_AND_PASSES, None),
        (
            &*format!("printf '%s' '{refusal}' >&2; exit 1"),
            Some("@sentry/types@5.30.0"),
        ),
    ];
    for (answer, refused) in cases {
        let (_dir, root) = tempdir_root()?;
        single_direct_dependency(&root)?;
        let script = fake_pnpm_with_exclusions(
            &root,
            &formatdoc! {r#"
                *"--frozen-lockfile"*)
                    {answer} ;;
            "#},
            &[],
        )?;
        let tool = tool_with(&script)?;

        let verdict = probe(&tool, &project(&root)).await?;

        let named: Option<Vec<String>> = verdict.as_ref().map(|refusal| {
            refusal
                .versions
                .iter()
                .map(|version| format!("{}@{}", version.name, version.version))
                .collect()
        });
        assert_eq!(named, refused.map(|refused| vec![refused.to_string()]));
        let verification = legs(&root)
            .into_iter()
            .find(|leg| leg.contains("--frozen-lockfile"))
            .expect("the backstop runs the frozen verification");
        let cache = verification
            .split(' ')
            .find_map(|arg| arg.strip_prefix("--config.cache-dir="))
            .expect("the verification runs under cooldown's own cache");
        assert!(!Utf8Path::new(cache).starts_with(&root), "{cache}");
        assert!(
            !verification.contains("minimumReleaseAge"),
            "{verification}"
        );
        // pnpm would otherwise skip verifying a lock it believes it installed before.
        assert!(
            verification.contains("--config.optimistic-repeat-install=false"),
            "{verification}"
        );
        // A frozen install may otherwise still save settings, such as pruned catalogs.
        assert!(verification.contains("--no-save"), "{verification}");
    }

    for (answer, stale) in [
        (
            "echo '[ERR_PNPM_OUTDATED_LOCKFILE] Cannot install' >&2; exit 1",
            true,
        ),
        (
            "echo '[ERR_PNPM_META_FETCH_FAIL] GET failed' >&2; exit 1",
            false,
        ),
    ] {
        let (_dir, root) = tempdir_root()?;
        single_direct_dependency(&root)?;
        let script = fake_pnpm_with_exclusions(
            &root,
            &formatdoc! {r#"
                *"--frozen-lockfile"*)
                    {answer} ;;
            "#},
            &[],
        )?;
        let tool = tool_with(&script)?;

        let error = probe(&tool, &project(&root))
            .await
            .expect_err("only a minimum-age refusal is a refusal");
        assert_eq!(matches!(error, CoreError::StaleLock(_)), stale, "{error:?}");
    }
    Ok(())
}

/// Writes the lock holding `foo@1.0.0`, directly declared or only reached through `parent`,
/// and the lock the fake resolve settles on with `foo@1.1.0`; returns the first.
fn write_young_pin_lock(root: &Utf8Path, direct: bool) -> eyre::Result<String> {
    let mut lock = workspace(
        root,
        &[Importer {
            path: ".",
            name: "app",
            deps: if direct {
                vec![("foo", "^1.0.0", "1.0.0")]
            } else {
                vec![("parent", "^1.0.0", "1.0.0")]
            },
        }],
    )?;
    if !direct {
        lock.push_str(&package_entry("foo", "1.0.0"));
        lock.push_str(indoc! {"

                snapshots:
                  parent@1.0.0:
                    dependencies:
                      foo: 1.0.0
            "});
    }
    let settled = if direct {
        moved(&lock, ".", "foo", ("^1.0.0", "1.0.0"), ("^1.0.0", "1.1.0"))
    } else {
        lock.replace("foo@1.0.0", "foo@1.1.0")
            .replace("foo: 1.0.0", "foo: 1.1.0")
    };
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    std::fs::write(root.join("settled.yaml"), settled)?;
    Ok(lock)
}

/// Writes a native config with a seven-day window and `rules`, returning its text.
fn write_native_rules(root: &Utf8Path, rules: &[&str]) -> eyre::Result<String> {
    let rules = rules
        .iter()
        .map(|rule| Ok(format!("  - {}\n", serde_json::to_string(rule)?)))
        .collect::<eyre::Result<String>>()?;
    let native = formatdoc! {"
            packages: []
            minimumReleaseAge: 10080
            minimumReleaseAgeExclude:
            {rules}"};
    std::fs::write(root.join("pnpm-workspace.yaml"), &native)?;
    Ok(native)
}

/// A pnpm tool driving `script` offline, whose registry cache publishes `foo@1.1.0` two days
/// before `now`.
fn young_pin_tool(
    cache: &std::path::Path,
    script: &Utf8Path,
    now: jiff::Timestamp,
) -> eyre::Result<NpmTool<Pnpm>> {
    let published = now.checked_sub(jiff::SignedDuration::from_hours(48))?;
    cooldown_registry::cache::write_entry(
        cache,
        "https://registry.npmjs.org/foo",
        &cooldown_registry::CacheEntry {
            fetched_at: now.to_string(),
            etag: None,
            status: 200,
            body: serde_json::json!({
                "versions": { "1.0.0": {}, "1.1.0": {} },
                "time": { "1.0.0": "2020-01-01T00:00:00Z", "1.1.0": published.to_string() }
            })
            .to_string(),
            request_body: None,
            last_modified: None,
        },
    )?;
    let mut tool = NpmTool::<Pnpm>::from_http(cooldown_registry::SharedHttp::new(
        cache,
        cooldown_registry::HttpOptions {
            offline: true,
            ..cooldown_registry::HttpOptions::default()
        },
    )?);
    tool.cmd = crate::nodecmd::NodeCmd::with_bin(script.as_str());
    Ok(tool)
}

/// The joint update exempts the young pin itself, beside the effective configured entries its
/// command-line list replaces, so pnpm's strict gate never asks for an approval that
/// `--no-save` cannot record.
fn assert_joint_update_exempts_the_pin(
    root: &Utf8Path,
    effective_exclusions: &[&str],
) -> eyre::Result<()> {
    let legs = read(root, ".git/legs.log")?;
    let update = legs
        .lines()
        .find(|leg| leg.contains(" update "))
        .expect("the direct pin takes the joint update");
    let mut expected: Vec<String> = effective_exclusions
        .iter()
        .map(|exclusion| format!("--config.minimumReleaseAgeExclude={exclusion}"))
        .collect();
    expected.push("--config.minimumReleaseAgeExclude=foo@1.1.0".to_string());
    for flag in &expected {
        assert!(
            update.contains(flag.as_str()),
            "{flag} missing from {update}"
        );
    }
    let pin_flags = update
        .matches("--config.minimumReleaseAgeExclude=foo@1.1.0")
        .count();
    assert_eq!(
        pin_flags,
        if effective_exclusions.is_empty() {
            2
        } else {
            1
        },
        "a lone exclusion is repeated so pnpm reads a list: {update}"
    );
    Ok(())
}

fn project(root: &Utf8Path) -> Project {
    Project {
        root: root.to_owned(),
        kind: Pnpm::ID,
        manifest: root.join("package.json"),
        exclude_newer: None,
        exclude_newer_package: std::collections::BTreeMap::new(),
        generated_members: cooldown_core::GeneratedMembers::undeclared(),
    }
}

fn member(name: &str, path: &str) -> MemberRef {
    MemberRef {
        name: name.to_string(),
        path: path.to_string(),
    }
}

fn change(name: &str, from: &str, to: &str, members: &[(&str, &str)]) -> Change {
    Change {
        package: PackageId::new(Pnpm::ID, name, Some(NPM.to_string())),
        from: Version::new(from),
        to: Version::new(to),
        kind: UpdateKind::Minor,
        downgrade: false,
        direct: true,
        members: members
            .iter()
            .map(|(name, path)| member(name, path))
            .collect(),
    }
}

fn tempdir_root() -> eyre::Result<(tempfile::TempDir, Utf8PathBuf)> {
    let dir = tempfile::tempdir()?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    Ok((dir, root))
}

async fn apply(tool: &NpmTool<Pnpm>, project: &Project, plan: Plan) -> Result<ApplyReport> {
    let mutation = PreparedMutation::prepare(tool, project, &plan).await?;
    tool.apply(&mutation).await
}

fn legs(root: &Utf8Path) -> Vec<String> {
    std::fs::read_to_string(root.join(".git/legs.log"))
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.starts_with("config list "))
        .map(str::to_string)
        .collect()
}

fn applied_names(report: &ApplyReport) -> Vec<&str> {
    report
        .applied
        .iter()
        .map(|change| change.package.name.as_str())
        .collect()
}

fn read(root: &Utf8Path, rel: &str) -> eyre::Result<String> {
    Ok(std::fs::read_to_string(root.join(rel))?)
}

/// The solid-js shape: three importers declare one copy, the joint pin lands in two and a
/// peer-bound third keeps the old version.
/// The candidate is rolled back — the lock ends with the single pre-apply copy, never both —
/// and its row names the importers that did and did not take the target, while an unrelated
/// candidate in the same batch still lands on the re-resolve without it.
#[tokio::test]
async fn a_partial_landing_is_rolled_back_and_names_its_importers() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let tool = tool_with(&solid_js_fixture(&root)?)?;
    let members = [
        ("@x/admin", "apps/admin"),
        ("@x/web", "apps/web"),
        ("@x/viewer", "packages/viewer"),
    ];
    let plan = Plan {
        changes: vec![
            change("solid-js", "1.9.14", "1.9.15", &members),
            change("lodash", "4.17.20", "4.17.21", &members[..1]),
        ],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(applied_names(&report), vec!["lodash"]);
    let [held] = report.skipped.as_slice() else {
        panic!(
            "exactly the partial candidate is held: {:?}",
            report.skipped
        );
    };
    assert_eq!(held.change.package.name, "solid-js");
    assert_eq!(held.reason, SkipReason::ResolverConflict);
    let detail = held
        .detail
        .as_deref()
        .expect("the rollback explains itself");
    assert!(detail.contains("2 of 3 importers"), "{detail}");
    assert!(
        detail.contains("@x/admin, @x/web"),
        "the importers that moved: {detail}"
    );
    assert!(
        detail.contains("@x/viewer at 1.9.14"),
        "the importer left behind: {detail}"
    );
    assert!(detail.contains("rolled back"), "{detail}");
    // viewer installs solid-js through `dependencies`, so the row has no structural cause
    // to name and must not invent the peer-only one.
    assert!(
        !detail.contains("peerDependencies"),
        "an install declaration earns no peer-only advice: {detail}"
    );
    let final_lock = read(&root, "pnpm-lock.yaml")?;
    assert!(
        final_lock.contains("solid-js@1.9.14:") && !final_lock.contains("solid-js@1.9.15"),
        "the workspace keeps its single solid-js copy: {final_lock}"
    );
    assert!(final_lock.contains("lodash@4.17.21:"));
    let legs = legs(&root);
    assert_eq!(
        legs.len(),
        2,
        "one resolve with the pin, one without: {legs:?}"
    );
    assert!(legs[0].contains("solid-js@1.9.15") && legs[0].contains("lodash@4.17.21"));
    assert!(
        !legs[1].contains("solid-js@"),
        "the rejected pin is not retried: {legs:?}"
    );
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    Ok(())
}

/// `explain` reads every member's declaration of a name: the lock's specifier and resolved
/// version where the importer records it, the manifest's range where only the manifest does,
/// and the manifest fields in either case — so a peer-only importer and a manifest-only peer
/// are both visible beside the installing one.
#[tokio::test]
async fn declarations_read_every_member_from_the_lock_and_its_manifest() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "apps/app",
                name: "@x/app",
                deps: vec![
                    ("solid-js", "^1.9.14", "1.9.14"),
                    ("lodash", "^4.17.20", "4.17.20"),
                ],
            },
            Importer {
                path: "packages/lib",
                name: "@x/lib",
                deps: vec![("solid-js", "^1.9.14", "1.9.14")],
            },
            Importer {
                path: "packages/tool",
                name: "@x/tool",
                deps: vec![],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), lock)?;
    // The lock records lib's auto-installed peer under `dependencies:`; only the manifest says
    // it is a peer contract. tool declares the name in its manifest alone.
    std::fs::write(
        root.join("packages/lib/package.json"),
        r#"{ "name": "@x/lib", "peerDependencies": { "solid-js": "^1.9.14" } }"#,
    )?;
    std::fs::write(
        root.join("packages/tool/package.json"),
        r#"{ "name": "@x/tool", "devDependencies": { "solid-js": "^1.9.0" } }"#,
    )?;
    let tool = tool_with(&fake_pnpm(&root, "")?)?;

    let declarations = tool.declarations(&project(&root), "solid-js").await?;

    // Each row as `name path range resolved [fields]`, ascending by path.
    let rows: Vec<String> = declarations
        .iter()
        .map(|declaration| {
            format!(
                "{} {} {} {} [{}]",
                declaration.member.name,
                declaration.member.path,
                declaration.range.as_deref().unwrap_or("-"),
                declaration.resolved.as_deref().unwrap_or("-"),
                declaration.fields.join(", ")
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            "@x/app apps/app ^1.9.14 1.9.14 [dependencies]",
            "@x/lib packages/lib ^1.9.14 1.9.14 [peerDependencies]",
            "@x/tool packages/tool ^1.9.0 - [devDependencies]",
        ]
    );
    assert!(
        tool.declarations(&project(&root), "lodash").await?.len() == 1,
        "a name one importer declares yields one declaration"
    );
    Ok(())
}

/// A member declaring a name at several ranges shows each, with the fields spelling it and the
/// version its lock entry resolves to, although the lock records only one of them.
#[tokio::test]
async fn declarations_show_every_range_a_member_declares() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    hidden_pin_fixture(&root, "20.14.5", "20.14.5")?;
    std::fs::write(
        root.join("apps/app/package.json"),
        indoc! {r#"
            {
              "name": "app",
              "dependencies": { "happy-dom": "^20.11.1" },
              "devDependencies": { "happy-dom": "20.14.5" },
              "optionalDependencies": { "happy-dom": "^20.11.1" }
            }
        "#},
    )?;
    let tool = tool_with(&fake_pnpm(&root, "")?)?;

    let declarations = tool.declarations(&project(&root), "happy-dom").await?;

    // Each row as `path range resolved [fields]`; the caret's two fields share one row.
    let rows: Vec<String> = declarations
        .iter()
        .map(|declaration| {
            format!(
                "{} {} {} [{}]",
                declaration.member.path,
                declaration.range.as_deref().unwrap_or("-"),
                declaration.resolved.as_deref().unwrap_or("-"),
                declaration.fields.join(", ")
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            "apps/app ^20.11.1 20.14.5 [dependencies, optionalDependencies]",
            "apps/app 20.14.5 20.14.5 [devDependencies]",
        ]
    );
    Ok(())
}

/// The structural cause behind partial landings: the importer left behind declares
/// the package only in `peerDependencies`, which pnpm auto-installs and records in the lock
/// but `pnpm update` has no install field to advance.
/// The row names the importer and the remedy — a library adds a `devDependencies` entry, an
/// application (`private: true`) moves the entry to `dependencies`.
#[tokio::test]
async fn a_partial_landing_names_a_peer_only_declaration_and_its_remedy() -> eyre::Result<()> {
    for (private, remedy) in [
        (
            false,
            "declare it in `devDependencies` as well to let it move",
        ),
        (true, "move it to `dependencies` to let it move"),
    ] {
        let (_dir, root) = tempdir_root()?;
        let tool = tool_with(&solid_js_fixture(&root)?)?;
        // The fixture's manifests install solid-js; only viewer's is rewritten to the
        // peer-only shape, so the advice must single it out.
        std::fs::write(
            root.join("packages/viewer/package.json"),
            format!(
                r#"{{ "name": "@x/viewer", "private": {private}, "peerDependencies": {{ "solid-js": "^1.9.14" }} }}"#
            ),
        )?;
        let members = [
            ("@x/admin", "apps/admin"),
            ("@x/web", "apps/web"),
            ("@x/viewer", "packages/viewer"),
        ];
        let plan = Plan {
            changes: vec![change("solid-js", "1.9.14", "1.9.15", &members)],
            ..Plan::default()
        };

        let report = apply(&tool, &project(&root), plan).await?;

        let [held] = report.skipped.as_slice() else {
            panic!("the partial candidate is held: {:?}", report.skipped);
        };
        let detail = held
            .detail
            .as_deref()
            .expect("the rollback explains itself");
        // The rollback itself is unchanged; the sentence after it names the cause and the
        // one change that would let the importer move.
        assert!(
            detail.contains("rolled back rather than split solid-js"),
            "{detail}"
        );
        assert!(
            detail.contains(
                "@x/viewer declares solid-js only in `peerDependencies`, which `pnpm update` cannot advance; "
            ),
            "{detail}"
        );
        assert!(detail.ends_with(remedy), "private = {private}: {detail}");
        assert!(
            !detail.contains("@x/admin declares") && !detail.contains("@x/web declares"),
            "the importers that took the target are not blamed: {detail}"
        );
    }
    Ok(())
}

/// Three importers on `solid-js@^1.9.14` (admin also on `lodash@^4.17.20`), and a scripted pnpm
/// whose joint pin lands solid-js in admin and web only — viewer keeps 1.9.14 — while a
/// resolve without the solid-js pin moves just lodash.
/// Returns the script path.
fn solid_js_fixture(root: &Utf8Path) -> eyre::Result<Utf8PathBuf> {
    let solid = ("^1.9.14", "1.9.14");
    let lock = workspace(
        root,
        &[
            Importer {
                path: "apps/admin",
                name: "@x/admin",
                deps: vec![
                    ("solid-js", solid.0, solid.1),
                    ("lodash", "^4.17.20", "4.17.20"),
                ],
            },
            Importer {
                path: "apps/web",
                name: "@x/web",
                deps: vec![("solid-js", solid.0, solid.1)],
            },
            Importer {
                path: "packages/viewer",
                name: "@x/viewer",
                deps: vec![("solid-js", solid.0, solid.1)],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let lodash_only = moved(
        &lock,
        "apps/admin",
        "lodash",
        ("^4.17.20", "4.17.20"),
        ("^4.17.20", "4.17.21"),
    );
    let partial = moved(
        &lodash_only,
        "apps/admin",
        "solid-js",
        solid,
        ("^1.9.14", "1.9.15"),
    );
    let partial = moved(
        &partial,
        "apps/web",
        "solid-js",
        solid,
        ("^1.9.14", "1.9.15"),
    );
    assert!(partial.contains("solid-js@1.9.15:") && partial.contains("solid-js@1.9.14:"));
    std::fs::write(root.join("partial.yaml"), partial)?;
    std::fs::write(root.join("lodash-only.yaml"), lodash_only)?;
    fake_pnpm(
        root,
        indoc! {r#"
              *"solid-js@1.9.15"*)
                cp partial.yaml pnpm-lock.yaml; exit 0 ;;
              *"lodash@4.17.21"*)
                cp lodash-only.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )
}

/// A name the resolver splits on its own — an in-range float of an unpinned dependency in one
/// importer — is never committed: the batch fails with the split named, so the caller's
/// candidate isolation reports which candidate's landing caused it instead of certifying a lock
/// with a duplicate copy no row accounts for.
#[tokio::test]
async fn a_split_the_resolver_introduces_fails_the_batch() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "apps/a",
                name: "a",
                deps: vec![
                    ("vite", "^6.0.0", "6.4.3"),
                    ("lodash", "^4.17.20", "4.17.20"),
                ],
            },
            Importer {
                path: "apps/b",
                name: "b",
                deps: vec![("vite", "^6.0.0", "6.4.3")],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let floated = moved(
        &lock,
        "apps/a",
        "lodash",
        ("^4.17.20", "4.17.20"),
        ("^4.17.20", "4.17.21"),
    );
    let floated = moved(
        &floated,
        "apps/a",
        "vite",
        ("^6.0.0", "6.4.3"),
        ("^6.0.0", "6.5.0"),
    );
    std::fs::write(root.join("floated.yaml"), floated)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"update "*)
                cp floated.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change("lodash", "4.17.20", "4.17.21", &[("a", "apps/a")])],
        ..Plan::default()
    };

    let error = apply(&tool, &project(&root), plan)
        .await
        .expect_err("a resolver-introduced split must not be committed");

    let CoreError::UnacceptableResolve(detail) = error else {
        panic!("a split is a non-local rejection for candidate isolation, got {error:?}");
    };
    assert!(detail.contains("vite"), "{detail}");
    assert!(
        detail.contains("6.4.3 in apps/b") && detail.contains("6.5.0 in apps/a"),
        "the importers on each side: {detail}"
    );
    Ok(())
}

/// The exclusion exception is exact: an excluded importer left on the old version is what the
/// run asked for, but the managed importers must still agree on one version of a name the
/// resolver moved on its own, so two new versions among them fail the batch.
#[tokio::test]
async fn a_collateral_split_fails_despite_an_excluded_straggler() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "apps/a",
                name: "a",
                deps: vec![
                    ("vite", "^6.0.0", "6.4.3"),
                    ("lodash", "^4.17.20", "4.17.20"),
                ],
            },
            Importer {
                path: "apps/b",
                name: "b",
                deps: vec![("vite", "^6.0.0", "6.4.3")],
            },
            Importer {
                path: "legacy",
                name: "legacy",
                deps: vec![("vite", "^6.0.0", "6.4.3")],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let vite = ("^6.0.0", "6.4.3");
    let floated = moved(
        &lock,
        "apps/a",
        "lodash",
        ("^4.17.20", "4.17.20"),
        ("^4.17.20", "4.17.21"),
    );
    let floated = moved(&floated, "apps/a", "vite", vite, ("^6.0.0", "6.5.0"));
    let floated = moved(&floated, "apps/b", "vite", vite, ("^6.0.0", "6.6.0"));
    std::fs::write(root.join("floated.yaml"), floated)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"update "*)
                cp floated.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change("lodash", "4.17.20", "4.17.21", &[("a", "apps/a")])],
        excluded_members: vec![member("legacy", "legacy")],
        ..Plan::default()
    };

    let error = apply(&tool, &project(&root), plan)
        .await
        .expect_err("two managed versions are a split whatever the excluded importer did");

    let CoreError::UnacceptableResolve(detail) = error else {
        panic!("{error:?}");
    };
    assert!(
        detail.contains("6.5.0 in apps/a") && detail.contains("6.6.0 in apps/b"),
        "{detail}"
    );
    Ok(())
}

/// The `exclude-folders` shape: `app` and `legacy` both declare `mongoose@^9.8.0`, resolved at
/// 9.9.1 and 9.8.0.
/// With `legacy` excluded its copy is neither split evidence nor a pin target: `app` is pinned
/// alone (the update is filtered to it) and `legacy` stays at 9.8.0.
/// With nothing excluded, the one shared range admits the target, so both importers are pinned
/// — the split rule is target-aware, and the second line no longer holds the first.
#[tokio::test]
async fn an_excluded_importer_is_neither_split_evidence_nor_a_pin_target() -> eyre::Result<()> {
    for excluded in [true, false] {
        let (_dir, root) = tempdir_root()?;
        let lock = mongoose_workspace(&root, "9.9.1")?;
        // The scripted resolve moves exactly the filtered importers — pnpm's `--filter`
        // contract — and leaves the other one alone.
        let app_only = moved(
            &lock,
            "app",
            "mongoose",
            ("^9.8.0", "9.9.1"),
            ("^9.8.0", "9.9.3"),
        );
        std::fs::write(root.join("app-only.yaml"), &app_only)?;
        let both = moved(
            &app_only,
            "legacy",
            "mongoose",
            ("^9.8.0", "9.8.0"),
            ("^9.8.0", "9.9.3"),
        );
        std::fs::write(root.join("both.yaml"), both)?;
        let script = fake_pnpm(
            &root,
            indoc! {r#"
                  *"--filter ./app --filter ./legacy"*)
                    cp both.yaml pnpm-lock.yaml; exit 0 ;;
                  *"--filter ./app --fail-if-no-match"*)
                    cp app-only.yaml pnpm-lock.yaml; exit 0 ;;
            "#},
        )?;
        let tool = tool_with(&script)?;
        let app = change("mongoose", "9.9.1", "9.9.3", &[("app", "app")]);
        let plan = if excluded {
            Plan {
                changes: vec![app],
                excluded_members: vec![member("legacy", "legacy")],
                ..Plan::default()
            }
        } else {
            Plan {
                changes: vec![
                    app,
                    change("mongoose", "9.8.0", "9.9.3", &[("legacy", "legacy")]),
                ],
                ..Plan::default()
            }
        };

        let report = apply(&tool, &project(&root), plan).await?;

        assert!(
            report.skipped.is_empty(),
            "excluded={excluded}: {:?}",
            report.skipped
        );
        let final_lock = read(&root, "pnpm-lock.yaml")?;
        let legs = legs(&root);
        assert_eq!(legs.len(), 1, "excluded={excluded}: {legs:?}");
        if excluded {
            assert_eq!(applied_names(&report), vec!["mongoose"]);
            assert!(!legs[0].contains("./legacy"), "not a pin target: {legs:?}");
            assert!(
                final_lock.contains("mongoose@9.8.0:") && final_lock.contains("mongoose@9.9.3:"),
                "legacy is untouched at 9.8.0: {final_lock}"
            );
            assert!(
                report.warnings.is_empty(),
                "the workspace already held two copies, so nothing new is reported: {:?}",
                report.warnings
            );
        } else {
            assert_eq!(applied_names(&report), vec!["mongoose", "mongoose"]);
            assert!(legs[0].contains("./legacy"), "{legs:?}");
            assert!(
                !final_lock.contains("mongoose@9.8.0:"),
                "converged: {final_lock}"
            );
        }
    }
    Ok(())
}

/// `app` and `legacy` both on `mongoose@^9.8.0`, `app` resolved at `app_version` and `legacy`
/// at 9.8.0.
fn mongoose_workspace(root: &Utf8Path, app_version: &'static str) -> eyre::Result<String> {
    let lock = workspace(
        root,
        &[
            Importer {
                path: "app",
                name: "app",
                deps: vec![("mongoose", "^9.8.0", app_version)],
            },
            Importer {
                path: "legacy",
                name: "legacy",
                deps: vec![("mongoose", "^9.8.0", "9.8.0")],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    Ok(lock)
}

/// An excluded importer left at the version every importer shared before the run makes the name
/// resolve at two versions afterwards.
/// That is what the exclusion asked for, so the lock is kept — but the new second copy is
/// reported, never silent.
#[tokio::test]
async fn an_excluded_importer_left_behind_is_reported_not_rolled_back() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = mongoose_workspace(&root, "9.8.0")?;
    let app_only = moved(
        &lock,
        "app",
        "mongoose",
        ("^9.8.0", "9.8.0"),
        ("^9.8.0", "9.9.3"),
    );
    std::fs::write(root.join("app-only.yaml"), app_only)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"update "*)
                cp app-only.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change("mongoose", "9.8.0", "9.9.3", &[("app", "app")])],
        excluded_members: vec![member("legacy", "legacy")],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(applied_names(&report), vec!["mongoose"]);
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    let [warning] = report.warnings.as_slice() else {
        panic!(
            "the new second copy is reported once: {:?}",
            report.warnings
        );
    };
    assert_eq!(warning.kind, DiagnosticKind::DuplicateCopy);
    assert_eq!(warning.package.as_deref(), Some("mongoose"));
    assert!(warning.message.contains("legacy"), "{}", warning.message);
    assert!(warning.message.contains("excluded"), "{}", warning.message);
    assert!(
        warning.message.contains("9.8.0") && warning.message.contains("9.9.3"),
        "{}",
        warning.message
    );
    Ok(())
}

/// `app` at 9.9.1 and the excluded `legacy` at 9.8.0, both on `mongoose@^9.8.0`, with the lock
/// a resolve that moves both importers' copies to 9.9.3 would write.
fn mongoose_moved_in_both(root: &Utf8Path) -> eyre::Result<String> {
    let lock = mongoose_workspace(root, "9.9.1")?;
    let both = moved(
        &lock,
        "app",
        "mongoose",
        ("^9.8.0", "9.9.1"),
        ("^9.8.0", "9.9.3"),
    );
    Ok(moved(
        &both,
        "legacy",
        "mongoose",
        ("^9.8.0", "9.8.0"),
        ("^9.8.0", "9.9.3"),
    ))
}

/// The override repair re-resolves the whole workspace, so it moves the excluded importer's
/// `^9.8.0` copy too.
/// pnpm's native age gate refuses the windowed update, and the repair's resolution-only
/// install under the temporary `mongoose@^9.0.0` override moves both range-compatible copies.
/// The upgrade lands (an excluded subtree must not veto it) and the move is reported with the
/// package attached, with the excluded manifest untouched and no override left behind.
#[tokio::test]
async fn an_excluded_importer_re_resolved_in_range_is_reported_not_rolled_back() -> eyre::Result<()>
{
    let (_dir, root) = tempdir_root()?;
    let both = mongoose_moved_in_both(&root)?;
    std::fs::write(root.join("both.yaml"), &both)?;
    // The update fails as pnpm's age gate fails a too-fresh starting lock.
    // Only the resolution-only install moves the lock, and only while the temporary override
    // is written; the settlement install must see the user's configuration restored.
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"update "*)
                echo '[ERR_PNPM_MINIMUM_RELEASE_AGE_VIOLATION] lock rejected' >&2; exit 1 ;;
              *"--resolution-only"*)
                grep -q 'mongoose@^9.0.0' pnpm-workspace.yaml || exit 1
                cp both.yaml pnpm-lock.yaml; exit 0 ;;
              *"install"*)
                if grep -qs '^overrides:' pnpm-workspace.yaml; then exit 1; fi
                exit 0 ;;
        "#},
    )?;
    let settings = read(&root, "pnpm-workspace.yaml")?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change("mongoose", "9.9.1", "9.9.3", &[("app", "app")])],
        excluded_members: vec![member("legacy", "legacy")],
        ..Plan::default()
    };
    // A cutoff gives the update a native age window, the precondition of the age repair.
    let project = Project {
        exclude_newer: Some("2024-01-01T00:00:00Z".to_string()),
        ..project(&root)
    };

    let legacy_manifest = read(&root, "legacy/package.json")?;
    let report = apply(&tool, &project, plan).await?;

    // The refused update, then the repair's two installs, in that order
    let legs = legs(&root);
    let [update, repair, settle] = legs.as_slice() else {
        panic!("an update, then the repair's two installs: {legs:?}");
    };
    assert!(
        update.contains(" update ") && update.contains("--filter ./app"),
        "{update}"
    );
    assert!(!update.contains("legacy"), "{update}");
    assert!(repair.contains("--resolution-only"), "{repair}");
    assert!(
        settle.starts_with("install ") && !settle.contains("--resolution-only"),
        "{settle}"
    );

    // The upgrade lands, and the excluded importer's own copy surfaces as its own move.
    assert_eq!(
        report
            .applied
            .iter()
            .map(|row| (row.from.as_str(), row.to.as_str(), row.direct))
            .collect::<Vec<_>>(),
        vec![("9.9.1", "9.9.3", true), ("9.8.0", "9.9.3", false)],
        "{:?}",
        report.applied
    );
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    assert_eq!(read(&root, "pnpm-lock.yaml")?, both);
    let [warning] = report.warnings.as_slice() else {
        panic!(
            "the re-resolved excluded copy is reported once: {:?}",
            report.warnings
        );
    };
    // A move of an excluded importer's copy is neither a hold nor a duplicate: it has its own
    // kind, so the `outdated` summary's `held` count never has to reconcile with it.
    assert_eq!(warning.kind, DiagnosticKind::ExcludedMoved);
    assert_eq!(warning.package.as_deref(), Some("mongoose"));
    assert!(
        warning
            .message
            .contains("mongoose in legacy (9.8.0 → 9.9.3)"),
        "{}",
        warning.message
    );
    // `^9.8.0` provably admits 9.9.3, so the warning may say the move stayed in range.
    assert!(
        warning.message.contains("within the range"),
        "{}",
        warning.message
    );

    // The exclusion is honored where cooldown writes: no excluded manifest edit, and no
    // temporary override left in the workspace configuration.
    assert_eq!(read(&root, "legacy/package.json")?, legacy_manifest);
    assert_eq!(
        read(&root, "pnpm-workspace.yaml")?,
        settings,
        "the temporary overrides must not persist"
    );
    Ok(())
}

/// An excluded importer whose unchanged declaration is a range cooldown cannot judge (an npm
/// hyphen range) still has its move committed and reported, but the warning claims no range
/// membership cooldown did not prove.
#[tokio::test]
async fn an_excluded_move_under_an_unjudged_range_is_reported_without_a_range_claim()
-> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let hyphen = "9.8.0 - 9.8.5";
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "app",
                name: "app",
                deps: vec![("mongoose", "^9.8.0", "9.9.1")],
            },
            Importer {
                path: "legacy",
                name: "legacy",
                deps: vec![("mongoose", hyphen, "9.8.0")],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let settled = moved(
        &lock,
        "app",
        "mongoose",
        ("^9.8.0", "9.9.1"),
        ("^9.8.0", "9.9.3"),
    );
    let settled = moved(
        &settled,
        "legacy",
        "mongoose",
        (hyphen, "9.8.0"),
        (hyphen, "9.9.3"),
    );
    std::fs::write(root.join("settled.yaml"), &settled)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"update "*)
                cp settled.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change("mongoose", "9.9.1", "9.9.3", &[("app", "app")])],
        excluded_members: vec![member("legacy", "legacy")],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    // The acceptance policy is unchanged: an unprovable range is no proof of drift, and the
    // excluded importer's own copy surfaces as its own move.
    assert_eq!(
        report
            .applied
            .iter()
            .map(|row| (row.from.as_str(), row.to.as_str(), row.direct))
            .collect::<Vec<_>>(),
        vec![("9.9.1", "9.9.3", true), ("9.8.0", "9.9.3", false)],
        "{:?}",
        report.applied
    );
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    assert_eq!(read(&root, "pnpm-lock.yaml")?, settled);
    let [warning] = report.warnings.as_slice() else {
        panic!("the excluded move is reported once: {:?}", report.warnings);
    };
    assert_eq!(warning.kind, DiagnosticKind::ExcludedMoved);
    assert_eq!(warning.package.as_deref(), Some("mongoose"));
    assert!(
        warning
            .message
            .contains("mongoose in legacy (9.8.0 → 9.9.3)"),
        "{}",
        warning.message
    );
    // Only the wording changes: nothing proved 9.9.3 inside the hyphen range.
    assert!(
        !warning.message.contains("within the range"),
        "{}",
        warning.message
    );
    Ok(())
}

/// The control for the repair case above: a filtered update that succeeds moves only the
/// importers it selects, so the excluded copy stays put, no repair runs, and nothing reports
/// an excluded move.
#[tokio::test]
async fn a_filtered_update_leaves_an_excluded_importers_copy_in_place() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = mongoose_workspace(&root, "9.9.1")?;
    let app_only = moved(
        &lock,
        "app",
        "mongoose",
        ("^9.8.0", "9.9.1"),
        ("^9.8.0", "9.9.3"),
    );
    std::fs::write(root.join("app-only.yaml"), &app_only)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"update "*)
                cp app-only.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change("mongoose", "9.9.1", "9.9.3", &[("app", "app")])],
        excluded_members: vec![member("legacy", "legacy")],
        ..Plan::default()
    };
    let project = Project {
        exclude_newer: Some("2024-01-01T00:00:00Z".to_string()),
        ..project(&root)
    };

    let report = apply(&tool, &project, plan).await?;

    // One filtered update that never names the excluded importer, and no repair
    let legs = legs(&root);
    let [update] = legs.as_slice() else {
        panic!("only the filtered update runs: {legs:?}");
    };
    assert!(update.contains("--filter ./app"), "{update}");
    assert!(!update.contains("legacy"), "{update}");

    // The included importer lands; the excluded one keeps 9.8.0 and nothing is reported.
    assert_eq!(applied_names(&report), vec!["mongoose"]);
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    assert_eq!(read(&root, "pnpm-lock.yaml")?, app_only);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    Ok(())
}

/// Two importers on `^4.17.20` and `^4.17.21`, both at 4.17.21, with a matured 4.17.22: every
/// declared range admits the target, so the name is pinned in both importers and neither
/// manifest changes — what a plain `pnpm update` would do.
#[tokio::test]
async fn ranges_that_all_admit_the_target_are_pinned_without_touching_manifests() -> eyre::Result<()>
{
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "apps/a",
                name: "a",
                deps: vec![("lodash", "^4.17.20", "4.17.21")],
            },
            Importer {
                path: "apps/b",
                name: "b",
                deps: vec![("lodash", "^4.17.21", "4.17.21")],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let landed = moved(
        &lock,
        "apps/a",
        "lodash",
        ("^4.17.20", "4.17.21"),
        ("^4.17.20", "4.17.22"),
    );
    let landed = moved(
        &landed,
        "apps/b",
        "lodash",
        ("^4.17.21", "4.17.21"),
        ("^4.17.21", "4.17.22"),
    );
    std::fs::write(root.join("landed.yaml"), landed)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"lodash@4.17.22"*)
                cp landed.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let manifests_before = (
        read(&root, "apps/a/package.json")?,
        read(&root, "apps/b/package.json")?,
    );
    let plan = Plan {
        changes: vec![change(
            "lodash",
            "4.17.21",
            "4.17.22",
            &[("a", "apps/a"), ("b", "apps/b")],
        )],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(applied_names(&report), vec!["lodash"]);
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    let legs = legs(&root);
    assert_eq!(legs.len(), 1, "{legs:?}");
    assert!(legs[0].contains("--filter ./apps/a") && legs[0].contains("--filter ./apps/b"));
    assert_eq!(
        (
            read(&root, "apps/a/package.json")?,
            read(&root, "apps/b/package.json")?
        ),
        manifests_before,
        "both ranges already admit the target, so neither is rewritten"
    );
    Ok(())
}

/// `~7.3.0` beside `^7.0.0`: a target the tilde range excludes within its own major line is
/// held on its own line, with the row naming that range, why `--major` does not widen it, the
/// target, and `--rewrite` as the way to converge — never calling the ranges "incompatible" —
/// and pnpm is not asked to move it.
/// A target both admit lands.
#[tokio::test]
async fn a_range_that_excludes_the_target_holds_the_name_with_an_actionable_row() -> eyre::Result<()>
{
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "pkgs/tilde",
                name: "tilde",
                deps: vec![("semver", "~7.3.0", "7.3.8")],
            },
            Importer {
                path: "pkgs/caret",
                name: "caret",
                deps: vec![("semver", "^7.0.0", "7.3.8")],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let patched = moved(
        &lock,
        "pkgs/tilde",
        "semver",
        ("~7.3.0", "7.3.8"),
        ("~7.3.0", "7.3.9"),
    );
    let patched = moved(
        &patched,
        "pkgs/caret",
        "semver",
        ("^7.0.0", "7.3.8"),
        ("^7.0.0", "7.3.9"),
    );
    std::fs::write(root.join("patched.yaml"), patched)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"semver@7.3.9"*)
                cp patched.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let members = [("tilde", "pkgs/tilde"), ("caret", "pkgs/caret")];
    let plan = |to: &str| Plan {
        changes: vec![change("semver", "7.3.8", to, &members)],
        ..Plan::default()
    };

    let held = apply(&tool, &project(&root), plan("7.4.0")).await?;
    assert_eq!(held.applied, []);
    let [skip] = held.skipped.as_slice() else {
        panic!("{:?}", held.skipped);
    };
    assert_eq!(skip.reason, SkipReason::MultiVersionHeld);
    let detail = skip.detail.as_deref().expect("detail");
    assert!(
        detail.contains("~7.3.0 excludes 7.4.0 within its own major line"),
        "the culprit range and why --major does not widen it: {detail}"
    );
    assert!(
        !detail.contains("^7.0.0"),
        "the caret admits the target and is not to blame: {detail}"
    );
    assert!(detail.contains("--rewrite"), "the way forward: {detail}");
    assert!(!detail.contains("incompatible"), "{detail}");
    assert!(
        legs(&root).is_empty(),
        "a held split is never handed to pnpm"
    );

    let landed = apply(&tool, &project(&root), plan("7.3.9")).await?;
    assert_eq!(applied_names(&landed), vec!["semver"]);
    assert!(landed.skipped.is_empty(), "{:?}", landed.skipped);
    Ok(())
}

/// Differently spelled carets on one resolved line, one per importer, beside a third range that
/// already admits the target.
fn caret_spellings_fixture(root: &Utf8Path) -> eyre::Result<String> {
    let lock = workspace(
        root,
        &[
            Importer {
                path: "apps/frontend",
                name: "frontend",
                deps: vec![("happy-dom", "^20.11.1", "20.14.5")],
            },
            Importer {
                path: "apps/legacy",
                name: "legacy",
                deps: vec![("happy-dom", "^20.9.0", "20.14.5")],
            },
            Importer {
                path: "apps/open",
                name: "open",
                deps: vec![("happy-dom", ">=20.0.0", "20.14.5")],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    Ok(lock)
}

const CARET_SPELLING_MEMBERS: [(&str, &str); 3] = [
    ("frontend", "apps/frontend"),
    ("legacy", "apps/legacy"),
    ("open", "apps/open"),
];

/// A `--major` target that differently spelled carets exclude only by their implicit ceiling
/// lands as it would under one shared range: one joint pin reaches every importer, each
/// excluding caret widens to the target, and the range that admits it stays byte-identical.
#[tokio::test]
async fn differently_spelled_carets_take_a_cross_major_target_together() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = caret_spellings_fixture(&root)?;
    let open_manifest = read(&root, "apps/open/package.json")?;
    let landed = moved(
        &lock,
        "apps/frontend",
        "happy-dom",
        ("^20.11.1", "20.14.5"),
        ("^21.0.4", "21.0.4"),
    );
    let landed = moved(
        &landed,
        "apps/legacy",
        "happy-dom",
        ("^20.9.0", "20.14.5"),
        ("^21.0.4", "21.0.4"),
    );
    let landed = moved(
        &landed,
        "apps/open",
        "happy-dom",
        (">=20.0.0", "20.14.5"),
        (">=20.0.0", "21.0.4"),
    );
    std::fs::write(root.join("landed.yaml"), landed)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"happy-dom@21.0.4"*)
                cp landed.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change(
            "happy-dom",
            "20.14.5",
            "21.0.4",
            &CARET_SPELLING_MEMBERS,
        )],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(applied_names(&report), vec!["happy-dom"]);
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    // Both carets widen to the target; the open range already admits it and is untouched.
    assert!(read(&root, "apps/frontend/package.json")?.contains(r#""happy-dom": "^21.0.4""#));
    assert!(read(&root, "apps/legacy/package.json")?.contains(r#""happy-dom": "^21.0.4""#));
    assert_eq!(read(&root, "apps/open/package.json")?, open_manifest);
    // One joint pin, filtered to every declaring importer.
    let legs = legs(&root);
    let [update] = legs.as_slice() else {
        panic!("one joint update: {legs:?}");
    };
    assert!(update.contains("happy-dom@21.0.4"), "{update}");
    for (_, path) in CARET_SPELLING_MEMBERS {
        assert!(update.contains(&format!("--filter ./{path}")), "{update}");
    }
    Ok(())
}

/// The lock records one specifier per importer, so an exact pin in a second install field is
/// visible only in the manifest; the widen would rewrite it, so the name stays held and its
/// row names the pin.
#[tokio::test]
async fn an_exact_pin_in_a_second_install_field_keeps_the_hold() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = caret_spellings_fixture(&root)?;
    let frontend = indoc! {r#"
        {
          "name": "frontend",
          "dependencies": { "happy-dom": "^20.11.1" },
          "devDependencies": { "happy-dom": "20.14.5" }
        }
    "#};
    std::fs::write(root.join("apps/frontend/package.json"), frontend)?;
    let legacy_manifest = read(&root, "apps/legacy/package.json")?;
    let script = fake_pnpm(&root, "")?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change(
            "happy-dom",
            "20.14.5",
            "21.0.4",
            &CARET_SPELLING_MEMBERS,
        )],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(report.applied, []);
    let [skip] = report.skipped.as_slice() else {
        panic!("{:?}", report.skipped);
    };
    assert_eq!(skip.reason, SkipReason::PinHeld);
    let detail = skip.detail.as_deref().expect("detail");
    assert!(
        detail.contains("the exact pin 20.14.5 excludes 21.0.4"),
        "{detail}"
    );
    assert!(detail.contains("pass --rewrite"), "{detail}");
    assert_eq!(legs(&root), [] as [String; 0]);
    assert_eq!(read(&root, "apps/frontend/package.json")?, frontend);
    assert_eq!(read(&root, "apps/legacy/package.json")?, legacy_manifest);
    assert_eq!(read(&root, "pnpm-lock.yaml")?, lock);
    Ok(())
}

const HIDDEN_PIN_MEMBERS: [(&str, &str); 1] = [("app", "apps/app")];

/// One importer declaring `happy-dom` at a caret in `dependencies` and at `second` in
/// `devDependencies`, locked at `locked`, beside `lodash` on a caret.
/// Like pnpm's own, the lock records only the `dependencies` specifier, so the lock alone sees
/// one plain range a joint pin may land.
fn hidden_pin_fixture(root: &Utf8Path, second: &str, locked: &'static str) -> eyre::Result<String> {
    let lock = workspace(
        root,
        &[Importer {
            path: "apps/app",
            name: "app",
            deps: vec![
                ("happy-dom", "^20.11.1", locked),
                ("lodash", "^4.17.20", "4.17.20"),
            ],
        }],
    )?;
    std::fs::write(
        root.join("apps/app/package.json"),
        formatdoc! {r#"
            {{
              "name": "app",
              "dependencies": {{ "happy-dom": "^20.11.1", "lodash": "^4.17.20" }},
              "devDependencies": {{ "happy-dom": "{second}" }}
            }}
        "#},
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    Ok(lock)
}

/// An exact pin in a second install field holds a move the lock alone would pin jointly: the
/// Auto widen would rewrite the pin, so the name is held, its row names the pin and the
/// `--rewrite` remedy, and nothing is handed to pnpm.
#[tokio::test]
async fn a_hidden_exact_pin_holds_a_joint_pin() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = hidden_pin_fixture(&root, "20.14.5", "20.14.5")?;
    let manifest = read(&root, "apps/app/package.json")?;
    let tool = tool_with(&fake_pnpm(&root, "")?)?;
    let plan = Plan {
        changes: vec![change(
            "happy-dom",
            "20.14.5",
            "20.14.6",
            &HIDDEN_PIN_MEMBERS,
        )],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(report.applied, []);
    let [skip] = report.skipped.as_slice() else {
        panic!("{:?}", report.skipped);
    };
    assert_eq!(skip.reason, SkipReason::PinHeld);
    let detail = skip.detail.as_deref().expect("detail");
    assert!(
        detail.contains("the exact pin 20.14.5 excludes 20.14.6"),
        "{detail}"
    );
    assert!(detail.contains("pass --rewrite"), "{detail}");
    assert_eq!(legs(&root), [] as [String; 0]);
    assert_eq!(read(&root, "apps/app/package.json")?, manifest);
    assert_eq!(read(&root, "pnpm-lock.yaml")?, lock);
    Ok(())
}

/// A held hidden-pin candidate does not hold its batch: the unrelated sibling lands through the
/// joint update, which carries no selector for the held name, and the held name's manifest
/// declarations stay as written.
#[tokio::test]
async fn a_hidden_pin_hold_lets_an_unrelated_sibling_land() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = hidden_pin_fixture(&root, "20.14.5", "20.14.5")?;
    let manifest = read(&root, "apps/app/package.json")?;
    let landed = moved(
        &lock,
        "apps/app",
        "lodash",
        ("^4.17.20", "4.17.20"),
        ("^4.17.20", "4.17.21"),
    );
    std::fs::write(root.join("landed.yaml"), landed)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"lodash@4.17.21"*)
                cp landed.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![
            change("happy-dom", "20.14.5", "20.14.6", &HIDDEN_PIN_MEMBERS),
            change("lodash", "4.17.20", "4.17.21", &HIDDEN_PIN_MEMBERS),
        ],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(applied_names(&report), vec!["lodash"]);
    let [skip] = report.skipped.as_slice() else {
        panic!("{:?}", report.skipped);
    };
    assert_eq!(skip.change.package.name, "happy-dom");
    assert_eq!(skip.reason, SkipReason::PinHeld);
    // The one joint update targets the sibling alone.
    let legs = legs(&root);
    let [update] = legs.as_slice() else {
        panic!("one joint update: {legs:?}");
    };
    assert!(update.contains("lodash@4.17.21"), "{update}");
    assert!(!update.contains("happy-dom"), "{update}");
    // lodash's caret already admits its target, so no declaration changes at all.
    assert_eq!(read(&root, "apps/app/package.json")?, manifest);
    Ok(())
}

/// A downgrade held by a hidden exact pin names `fix --downgrade-pinned`, never the `upgrade`
/// flag `--rewrite`; the plan's permission to rewrite pins lands the same downgrade, rewriting
/// the pin and keeping the caret that already admits the target.
#[tokio::test]
async fn a_hidden_pin_holds_a_downgrade_until_pins_may_be_rewritten() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = hidden_pin_fixture(&root, "20.14.6", "20.14.6")?;
    let manifest = read(&root, "apps/app/package.json")?;
    let landed = moved(
        &lock,
        "apps/app",
        "happy-dom",
        ("^20.11.1", "20.14.6"),
        ("^20.11.1", "20.14.5"),
    );
    std::fs::write(root.join("landed.yaml"), landed)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"happy-dom@20.14.5"*)
                cp landed.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = |rewrite_pins| Plan {
        changes: vec![Change {
            downgrade: true,
            ..change("happy-dom", "20.14.6", "20.14.5", &HIDDEN_PIN_MEMBERS)
        }],
        rewrite_pins,
        ..Plan::default()
    };

    // Plain `fix`: held, with the pin, the target, and the `fix` remedy named.
    let held = apply(&tool, &project(&root), plan(false)).await?;
    assert_eq!(held.applied, []);
    let [skip] = held.skipped.as_slice() else {
        panic!("{:?}", held.skipped);
    };
    assert_eq!(skip.reason, SkipReason::PinHeld);
    let detail = skip.detail.as_deref().expect("detail");
    assert!(
        detail.contains("the exact pin 20.14.6 excludes 20.14.5"),
        "{detail}"
    );
    assert!(
        detail.contains("rerun fix with --downgrade-pinned"),
        "{detail}"
    );
    assert!(!detail.contains("--rewrite"), "{detail}");
    assert_eq!(legs(&root), [] as [String; 0]);
    assert_eq!(read(&root, "apps/app/package.json")?, manifest);
    assert_eq!(read(&root, "pnpm-lock.yaml")?, lock);

    // `fix --downgrade-pinned`: the pin is rewritten to the target and the downgrade lands.
    let landed = apply(&tool, &project(&root), plan(true)).await?;
    assert_eq!(applied_names(&landed), vec!["happy-dom"]);
    assert!(landed.skipped.is_empty(), "{:?}", landed.skipped);
    let after = read(&root, "apps/app/package.json")?;
    assert!(
        after.contains(r#""devDependencies": { "happy-dom": "20.14.5" }"#),
        "{after}"
    );
    assert!(after.contains(r#""happy-dom": "^20.11.1""#), "{after}");
    Ok(())
}

/// A pin the lock shows beside another importer's range splits the workspace, which the
/// permission to rewrite pins does not reconcile: the downgrade stays held even with it, and
/// the row asks for an edit instead of recommending `--downgrade-pinned`.
#[tokio::test]
async fn a_pin_split_across_importers_holds_a_downgrade_despite_the_permission() -> eyre::Result<()>
{
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "apps/pinned",
                name: "pinned",
                deps: vec![("happy-dom", "20.14.6", "20.14.6")],
            },
            Importer {
                path: "apps/caret",
                name: "caret",
                deps: vec![("happy-dom", "^20.11.1", "20.14.6")],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let pinned = read(&root, "apps/pinned/package.json")?;
    let tool = tool_with(&fake_pnpm(&root, "")?)?;
    let plan = Plan {
        changes: vec![Change {
            downgrade: true,
            ..change(
                "happy-dom",
                "20.14.6",
                "20.14.5",
                &[("pinned", "apps/pinned"), ("caret", "apps/caret")],
            )
        }],
        rewrite_pins: true,
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(report.applied, []);
    let [skip] = report.skipped.as_slice() else {
        panic!("{:?}", report.skipped);
    };
    assert_eq!(skip.reason, SkipReason::PinHeld);
    let detail = skip.detail.as_deref().expect("detail");
    assert!(
        detail.contains("the exact pin 20.14.6 excludes 20.14.5"),
        "{detail}"
    );
    assert!(detail.contains("edit the pin"), "{detail}");
    assert!(
        !detail.contains("rerun fix with --downgrade-pinned"),
        "the permission was granted and did not release it: {detail}"
    );
    assert!(!detail.contains("--rewrite"), "{detail}");
    assert_eq!(legs(&root), [] as [String; 0]);
    assert_eq!(read(&root, "apps/pinned/package.json")?, pinned);
    Ok(())
}

/// An exact declaration already equal to the target excludes nothing, so the joint pin lands
/// and no declaration changes.
#[tokio::test]
async fn a_hidden_pin_at_the_target_lands() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = hidden_pin_fixture(&root, "20.14.6", "20.14.5")?;
    let manifest = read(&root, "apps/app/package.json")?;
    let landed = moved(
        &lock,
        "apps/app",
        "happy-dom",
        ("^20.11.1", "20.14.5"),
        ("^20.11.1", "20.14.6"),
    );
    std::fs::write(root.join("landed.yaml"), landed)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"happy-dom@20.14.6"*)
                cp landed.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change(
            "happy-dom",
            "20.14.5",
            "20.14.6",
            &HIDDEN_PIN_MEMBERS,
        )],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(applied_names(&report), vec!["happy-dom"]);
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    assert_eq!(read(&root, "apps/app/package.json")?, manifest);
    Ok(())
}

/// `--rewrite` is the explicit authority to rewrite every declaration, the hidden pin
/// included, so the move lands.
#[tokio::test]
async fn rewrite_lands_a_move_past_a_hidden_pin() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = hidden_pin_fixture(&root, "20.14.5", "20.14.5")?;
    let landed = moved(
        &lock,
        "apps/app",
        "happy-dom",
        ("^20.11.1", "20.14.5"),
        ("^20.14.6", "20.14.6"),
    );
    std::fs::write(root.join("landed.yaml"), landed)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"happy-dom@20.14.6"*)
                cp landed.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change(
            "happy-dom",
            "20.14.5",
            "20.14.6",
            &HIDDEN_PIN_MEMBERS,
        )],
        rewrite: RewriteMode::Always,
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(applied_names(&report), vec!["happy-dom"]);
    let after = read(&root, "apps/app/package.json")?;
    assert!(
        after.contains(r#""devDependencies": { "happy-dom": "20.14.6" }"#),
        "{after}"
    );
    Ok(())
}

/// node-semver's `v`-prefixed and spaced spellings of an exact pin, each with the prefix an
/// authorized rewrite keeps: a bare spelling becomes the bare target, an `=` one `=target`.
const PREFIXED_PIN_SPELLINGS: [(&str, &str); 3] = [("v", ""), ("=v", "="), ("= v", "=")];

/// A prefixed hidden pin holds a joint upgrade like a bare one, with nothing handed to pnpm,
/// even when the plan may rewrite pins for a downgrade; `--rewrite` lands the move and keeps
/// the pin exact.
#[tokio::test]
async fn a_prefixed_hidden_pin_holds_a_joint_pin_until_rewrite() -> eyre::Result<()> {
    for (prefix, rewritten) in PREFIXED_PIN_SPELLINGS {
        let (_dir, root) = tempdir_root()?;
        let pin = format!("{prefix}20.14.5");
        let lock = hidden_pin_fixture(&root, &pin, "20.14.5")?;
        let manifest = read(&root, "apps/app/package.json")?;
        let landed = moved(
            &lock,
            "apps/app",
            "happy-dom",
            ("^20.11.1", "20.14.5"),
            ("^20.14.6", "20.14.6"),
        );
        std::fs::write(root.join("landed.yaml"), landed)?;
        let script = fake_pnpm(
            &root,
            indoc! {r#"
                  *"happy-dom@20.14.6"*)
                    cp landed.yaml pnpm-lock.yaml; exit 0 ;;
            "#},
        )?;
        let tool = tool_with(&script)?;
        let plan = |rewrite, rewrite_pins| Plan {
            changes: vec![change(
                "happy-dom",
                "20.14.5",
                "20.14.6",
                &HIDDEN_PIN_MEMBERS,
            )],
            rewrite,
            rewrite_pins,
            ..Plan::default()
        };

        for rewrite_pins in [false, true] {
            let report = apply(
                &tool,
                &project(&root),
                plan(RewriteMode::Auto, rewrite_pins),
            )
            .await?;
            assert_eq!(report.applied, [], "{pin}");
            let [skip] = report.skipped.as_slice() else {
                panic!("{pin}: {:?}", report.skipped);
            };
            assert_eq!(skip.reason, SkipReason::PinHeld, "{pin}");
            let detail = skip.detail.as_deref().expect("detail");
            assert!(
                detail.contains(&format!("the exact pin {pin} excludes 20.14.6")),
                "{detail}"
            );
            assert!(detail.contains("pass --rewrite"), "{detail}");
            assert_eq!(legs(&root), [] as [String; 0], "{pin}");
            assert_eq!(read(&root, "apps/app/package.json")?, manifest, "{pin}");
            assert_eq!(read(&root, "pnpm-lock.yaml")?, lock, "{pin}");
        }

        let report = apply(&tool, &project(&root), plan(RewriteMode::Always, false)).await?;
        assert_eq!(applied_names(&report), vec!["happy-dom"], "{pin}");
        let after = read(&root, "apps/app/package.json")?;
        assert!(
            after.contains(&format!(
                r#""devDependencies": {{ "happy-dom": "{rewritten}20.14.6" }}"#
            )),
            "{after}"
        );
    }
    Ok(())
}

/// A prefixed hidden pin holds a downgrade until the plan may rewrite pins, which then lands
/// it on an exact pin of the target and keeps the caret that already admits it.
#[tokio::test]
async fn a_prefixed_hidden_pin_holds_a_downgrade_until_pins_may_be_rewritten() -> eyre::Result<()> {
    for (prefix, rewritten) in PREFIXED_PIN_SPELLINGS {
        let (_dir, root) = tempdir_root()?;
        let pin = format!("{prefix}20.14.6");
        let lock = hidden_pin_fixture(&root, &pin, "20.14.6")?;
        let manifest = read(&root, "apps/app/package.json")?;
        let landed = moved(
            &lock,
            "apps/app",
            "happy-dom",
            ("^20.11.1", "20.14.6"),
            ("^20.11.1", "20.14.5"),
        );
        std::fs::write(root.join("landed.yaml"), landed)?;
        let script = fake_pnpm(
            &root,
            indoc! {r#"
                  *"happy-dom@20.14.5"*)
                    cp landed.yaml pnpm-lock.yaml; exit 0 ;;
            "#},
        )?;
        let tool = tool_with(&script)?;
        let plan = |rewrite_pins| Plan {
            changes: vec![Change {
                downgrade: true,
                ..change("happy-dom", "20.14.6", "20.14.5", &HIDDEN_PIN_MEMBERS)
            }],
            rewrite_pins,
            ..Plan::default()
        };

        let held = apply(&tool, &project(&root), plan(false)).await?;
        assert_eq!(held.applied, [], "{pin}");
        let [skip] = held.skipped.as_slice() else {
            panic!("{pin}: {:?}", held.skipped);
        };
        assert_eq!(skip.reason, SkipReason::PinHeld, "{pin}");
        let detail = skip.detail.as_deref().expect("detail");
        assert!(
            detail.contains(&format!("the exact pin {pin} excludes 20.14.5")),
            "{detail}"
        );
        assert!(
            detail.contains("rerun fix with --downgrade-pinned"),
            "{detail}"
        );
        assert_eq!(legs(&root), [] as [String; 0], "{pin}");
        assert_eq!(read(&root, "apps/app/package.json")?, manifest, "{pin}");
        assert_eq!(read(&root, "pnpm-lock.yaml")?, lock, "{pin}");

        let landed = apply(&tool, &project(&root), plan(true)).await?;
        assert_eq!(applied_names(&landed), vec!["happy-dom"], "{pin}");
        assert!(landed.skipped.is_empty(), "{:?}", landed.skipped);
        let after = read(&root, "apps/app/package.json")?;
        assert!(
            after.contains(&format!(
                r#""devDependencies": {{ "happy-dom": "{rewritten}20.14.5" }}"#
            )),
            "{after}"
        );
        assert!(after.contains(r#""happy-dom": "^20.11.1""#), "{after}");
    }
    Ok(())
}

/// A prefixed pin the lock records beside another importer's caret splits the workspace like a
/// bare one: the split holds the upgrade as a pin, naming the pin as written, and runs nothing.
#[tokio::test]
async fn a_prefixed_pin_split_across_importers_is_held_as_a_pin() -> eyre::Result<()> {
    for pin in ["v20.14.5", "=v20.14.5", "= v20.14.5"] {
        let (_dir, root) = tempdir_root()?;
        let lock = workspace(
            &root,
            &[
                Importer {
                    path: "apps/pinned",
                    name: "pinned",
                    deps: vec![("happy-dom", pin, "20.14.5")],
                },
                Importer {
                    path: "apps/caret",
                    name: "caret",
                    deps: vec![("happy-dom", "^20.11.1", "20.14.5")],
                },
            ],
        )?;
        std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
        let pinned = read(&root, "apps/pinned/package.json")?;
        let tool = tool_with(&fake_pnpm(&root, "")?)?;
        let plan = Plan {
            changes: vec![change(
                "happy-dom",
                "20.14.5",
                "20.14.6",
                &[("pinned", "apps/pinned"), ("caret", "apps/caret")],
            )],
            ..Plan::default()
        };

        let report = apply(&tool, &project(&root), plan).await?;

        assert_eq!(report.applied, [], "{pin}");
        let [skip] = report.skipped.as_slice() else {
            panic!("{pin}: {:?}", report.skipped);
        };
        assert_eq!(skip.reason, SkipReason::PinHeld, "{pin}");
        let detail = skip.detail.as_deref().expect("detail");
        assert!(
            detail.contains(&format!("the exact pin {pin} excludes 20.14.6")),
            "{detail}"
        );
        assert_eq!(legs(&root), [] as [String; 0], "{pin}");
        assert_eq!(read(&root, "apps/pinned/package.json")?, pinned, "{pin}");
        assert_eq!(read(&root, "pnpm-lock.yaml")?, lock, "{pin}");
    }
    Ok(())
}

/// A prefixed pin the lock records for every declaring importer pins the dependency as a whole,
/// so the planner holds it at its current version like a bare pin.
#[tokio::test]
async fn a_prefixed_lock_pin_is_reported_pinned() -> eyre::Result<()> {
    for pin in ["20.14.5", "v20.14.5", "=v20.14.5", "= v20.14.5"] {
        let (_dir, root) = tempdir_root()?;
        let lock = workspace(
            &root,
            &[Importer {
                path: ".",
                name: "app",
                deps: vec![
                    ("happy-dom", pin, "20.14.5"),
                    ("lodash", "^4.17.20", "4.17.20"),
                ],
            }],
        )?;
        std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
        let tool = tool_with(&fake_pnpm(&root, "")?)?;

        let deps = tool.dependencies(&project(&root), DepScope::Direct).await?;

        let pinned: BTreeSet<&str> = deps
            .iter()
            .filter(|dep| dep.pinned)
            .map(|dep| dep.package.name.as_str())
            .collect();
        assert_eq!(pinned, BTreeSet::from(["happy-dom"]), "{pin}");
    }
    Ok(())
}

/// The hidden-pin importer of [`hidden_pin_fixture`] with a third, unrelated `nanoid`, and the
/// locks a scripted pnpm answers with: `lodash`'s resolve also floats `happy-dom` within the
/// recorded caret, past the `devDependencies` pin no planned change names, while `nanoid`'s
/// resolve moves nothing else.
fn sibling_moves_pin_fixture(root: &Utf8Path) -> eyre::Result<(String, Utf8PathBuf)> {
    let lock = workspace(
        root,
        &[Importer {
            path: "apps/app",
            name: "app",
            deps: vec![
                ("happy-dom", "^20.11.1", "20.14.5"),
                ("lodash", "^4.17.20", "4.17.20"),
                ("nanoid", "^3.3.0", "3.3.7"),
            ],
        }],
    )?;
    std::fs::write(
        root.join("apps/app/package.json"),
        indoc! {r#"
            {
              "name": "app",
              "dependencies": { "happy-dom": "^20.11.1", "lodash": "^4.17.20", "nanoid": "^3.3.0" },
              "devDependencies": { "happy-dom": "20.14.5" }
            }
        "#},
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let nanoid_only = moved(
        &lock,
        "apps/app",
        "nanoid",
        ("^3.3.0", "3.3.7"),
        ("^3.3.0", "3.3.8"),
    );
    let culprit = moved(
        &nanoid_only,
        "apps/app",
        "lodash",
        ("^4.17.20", "4.17.20"),
        ("^4.17.20", "4.17.21"),
    );
    let culprit = moved(
        &culprit,
        "apps/app",
        "happy-dom",
        ("^20.11.1", "20.14.5"),
        ("^20.11.1", "20.14.6"),
    );
    std::fs::write(root.join("nanoid-only.yaml"), nanoid_only)?;
    std::fs::write(root.join("culprit.yaml"), culprit)?;
    let script = fake_pnpm(
        root,
        indoc! {r#"
              *"lodash@4.17.21"*)
                cp culprit.yaml pnpm-lock.yaml; exit 0 ;;
              *"nanoid@3.3.8"*)
                cp nanoid-only.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    Ok((lock, script))
}

/// A sibling's resolve that floats a package past a manifest-only exact pin is refused, though
/// no planned change names the pinned package and the lock's caret admits the move.
/// The refusal names the owner, field, pin, and resulting version, and the recovery's safe
/// subset, retried from the restored journal, lands with the pin kept.
#[tokio::test]
async fn a_sibling_moving_a_manifest_only_pin_is_refused_and_the_safe_subset_lands()
-> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let (lock, script) = sibling_moves_pin_fixture(&root)?;
    let manifest = read(&root, "apps/app/package.json")?;
    let settings = read(&root, "pnpm-workspace.yaml")?;
    let tool = tool_with(&script)?;
    let project = project(&root);
    let nanoid = change("nanoid", "3.3.7", "3.3.8", &HIDDEN_PIN_MEMBERS);
    let plan = Plan {
        changes: vec![
            change("lodash", "4.17.20", "4.17.21", &HIDDEN_PIN_MEMBERS),
            nanoid.clone(),
        ],
        ..Plan::default()
    };
    let mutation = PreparedMutation::prepare(&tool, &project, &plan).await?;

    let error = tool
        .apply(&mutation)
        .await
        .expect_err("the joint resolve moved a protected pin");

    let CoreError::UnacceptableResolve(detail) = error else {
        panic!("a resolver verdict the recovery isolates: {error:?}");
    };
    assert_eq!(
        detail,
        "the resolve moved an exact pin it was not asked to rewrite: happy-dom resolves to \
             20.14.6 for apps/app/package.json, whose devDependencies pins 20.14.5"
    );

    // The recovery restores the operation's journal and retries the subset without the culprit.
    mutation.journal().restore()?;
    assert_eq!(read(&root, "pnpm-lock.yaml")?, lock);
    let report = tool.apply(&mutation.subset(vec![nanoid])?).await?;

    assert_eq!(applied_names(&report), vec!["nanoid"]);
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    let settled = read(&root, "pnpm-lock.yaml")?;
    assert!(settled.contains("happy-dom@20.14.5:"), "{settled}");
    assert!(!settled.contains("happy-dom@20.14.6"), "{settled}");
    assert!(settled.contains("nanoid@3.3.8:"), "{settled}");
    assert_eq!(read(&root, "apps/app/package.json")?, manifest);
    assert_eq!(read(&root, "pnpm-workspace.yaml")?, settings);
    Ok(())
}

/// How an untouched member's `package.json` is linked to its real file.
#[derive(Clone, Copy)]
enum ManifestLink {
    Symbolic,
    Hard,
}

/// A workspace whose managed `apps/app` lands `lodash` while the untouched `libs/linked`, whose
/// manifest is a link, pins `happy-dom` in `devDependencies` beside the caret pnpm records.
/// With `moves_pin`, lodash's resolve also floats the linked member's `happy-dom`.
async fn linked_member_apply(
    root: &Utf8Path,
    link: ManifestLink,
    moves_pin: bool,
) -> eyre::Result<Result<ApplyReport>> {
    let lock = workspace(
        root,
        &[
            Importer {
                path: "apps/app",
                name: "app",
                deps: vec![("lodash", "^4.17.20", "4.17.20")],
            },
            Importer {
                path: "libs/linked",
                name: "linked",
                deps: vec![("happy-dom", "^20.11.1", "20.14.5")],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let manifest = root.join("libs/linked/package.json");
    let real = root.join("shared-linked-manifest.json");
    std::fs::write(
        &real,
        indoc! {r#"
            {
              "name": "linked",
              "dependencies": { "happy-dom": "^20.11.1" },
              "devDependencies": { "happy-dom": "20.14.5" }
            }
        "#},
    )?;
    std::fs::remove_file(&manifest)?;
    match link {
        ManifestLink::Symbolic => std::os::unix::fs::symlink(&real, &manifest)?,
        ManifestLink::Hard => std::fs::hard_link(&real, &manifest)?,
    }
    let mut landed = moved(
        &lock,
        "apps/app",
        "lodash",
        ("^4.17.20", "4.17.20"),
        ("^4.17.20", "4.17.21"),
    );
    if moves_pin {
        landed = moved(
            &landed,
            "libs/linked",
            "happy-dom",
            ("^20.11.1", "20.14.5"),
            ("^20.11.1", "20.14.6"),
        );
    }
    std::fs::write(root.join("landed.yaml"), landed)?;
    let script = fake_pnpm(
        root,
        indoc! {r#"
              *"lodash@4.17.21"*)
                cp landed.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change("lodash", "4.17.20", "4.17.21", &HIDDEN_PIN_MEMBERS)],
        ..Plan::default()
    };
    Ok(apply(&tool, &project(root), plan).await)
}

/// An untouched member whose manifest is a symbolic or hard link, which the journal's write
/// restrictions refuse, does not block the mutation: its pins are read, not journaled, so an
/// unrelated candidate lands, while a sibling's resolve moving the linked member's pin is
/// still refused.
#[tokio::test]
async fn a_linked_untouched_manifest_neither_blocks_nor_loses_its_pins() -> eyre::Result<()> {
    for link in [ManifestLink::Symbolic, ManifestLink::Hard] {
        let (_dir, root) = tempdir_root()?;
        let report = linked_member_apply(&root, link, false).await??;
        assert_eq!(applied_names(&report), vec!["lodash"]);
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);

        let (_moved_dir, moved_root) = tempdir_root()?;
        let refused = linked_member_apply(&moved_root, link, true).await?;
        let Err(CoreError::UnacceptableResolve(detail)) = refused else {
            panic!("the linked member's pin moved: {refused:?}");
        };
        assert!(
            detail.contains(
                "happy-dom resolves to 20.14.6 for libs/linked/package.json, whose \
                     devDependencies pins 20.14.5"
            ),
            "{detail}"
        );
    }
    Ok(())
}

/// An excluded importer's manifest-only pin is protected too: pnpm moving the excluded copy
/// within its recorded caret is otherwise an accepted re-resolve, but past the pin it is
/// refused.
#[tokio::test]
async fn an_excluded_importers_manifest_only_pin_is_protected() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[
            Importer {
                path: ".",
                name: "root",
                deps: vec![("happy-dom", "^20.11.1", "20.14.5")],
            },
            Importer {
                path: "apps/app",
                name: "app",
                deps: vec![("happy-dom", "^20.11.1", "20.14.5")],
            },
        ],
    )?;
    std::fs::write(
        root.join("package.json"),
        indoc! {r#"
            {
              "name": "root",
              "dependencies": { "happy-dom": "^20.11.1" },
              "devDependencies": { "happy-dom": "20.14.5" }
            }
        "#},
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let both = moved(
        &lock,
        "apps/app",
        "happy-dom",
        ("^20.11.1", "20.14.5"),
        ("^20.11.1", "20.14.6"),
    );
    let both = moved(
        &both,
        ".",
        "happy-dom",
        ("^20.11.1", "20.14.5"),
        ("^20.11.1", "20.14.6"),
    );
    std::fs::write(root.join("both.yaml"), both)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"update "*)
                cp both.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change(
            "happy-dom",
            "20.14.5",
            "20.14.6",
            &HIDDEN_PIN_MEMBERS,
        )],
        excluded_members: vec![member("root", ".")],
        ..Plan::default()
    };

    let error = apply(&tool, &project(&root), plan)
        .await
        .expect_err("the excluded importer's pin moved");

    let CoreError::UnacceptableResolve(detail) = error else {
        panic!("{error:?}");
    };
    assert!(
        detail.contains(
            "happy-dom resolves to 20.14.6 for package.json, whose devDependencies pins 20.14.5"
        ),
        "{detail}"
    );
    Ok(())
}

/// The exemption a pin rewrite earns lasts only while its change stays in the resolve: once the
/// change is rolled back in an internal retry, the remainder's resolve may not keep its
/// package past the restored pin.
#[tokio::test]
async fn a_change_removed_in_a_retry_loses_its_pin_exemption() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let solid = ("^1.9.14", "1.9.14");
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "apps/a",
                name: "a",
                deps: vec![
                    ("solid-js", solid.0, solid.1),
                    ("lodash", "^4.17.20", "4.17.20"),
                ],
            },
            Importer {
                path: "apps/b",
                name: "b",
                deps: vec![("solid-js", solid.0, solid.1)],
            },
        ],
    )?;
    std::fs::write(
        root.join("apps/a/package.json"),
        indoc! {r#"
            {
              "name": "a",
              "dependencies": { "solid-js": "^1.9.14", "lodash": "^4.17.20" },
              "devDependencies": { "solid-js": "1.9.14" }
            }
        "#},
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let lodash = moved(
        &lock,
        "apps/a",
        "lodash",
        ("^4.17.20", "4.17.20"),
        ("^4.17.21", "4.17.21"),
    );
    // The first round lands solid-js in a alone, a partial landing the loop rolls back.
    let partial = moved(&lodash, "apps/a", "solid-js", solid, ("^1.9.15", "1.9.15"));
    // The retry without solid-js still floats it in both importers, within their carets.
    let floated = moved(&lodash, "apps/a", "solid-js", solid, ("^1.9.14", "1.9.15"));
    let floated = moved(&floated, "apps/b", "solid-js", solid, ("^1.9.14", "1.9.15"));
    std::fs::write(root.join("partial.yaml"), partial)?;
    std::fs::write(root.join("floated.yaml"), floated)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"solid-js@1.9.15"*)
                cp partial.yaml pnpm-lock.yaml; exit 0 ;;
              *"lodash@4.17.21"*)
                cp floated.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![
            change(
                "solid-js",
                "1.9.14",
                "1.9.15",
                &[("a", "apps/a"), ("b", "apps/b")],
            ),
            change("lodash", "4.17.20", "4.17.21", &[("a", "apps/a")]),
        ],
        rewrite: RewriteMode::Always,
        ..Plan::default()
    };

    let error = apply(&tool, &project(&root), plan)
        .await
        .expect_err("the retry kept solid-js past a's restored pin");

    let CoreError::UnacceptableResolve(detail) = error else {
        panic!("{error:?}");
    };
    assert!(
        detail.contains(
            "solid-js resolves to 1.9.15 for apps/a/package.json, whose devDependencies pins 1.9.14"
        ),
        "{detail}"
    );
    let legs = legs(&root);
    assert_eq!(
        legs.len(),
        2,
        "one round with solid-js, one without: {legs:?}"
    );
    Ok(())
}

/// The `happy-dom` downgrade a `fix --downgrade-pinned` authorizes, landed through the
/// override repair after pnpm's targeted update floats the lock out of range, beside an
/// unrelated `lodash` pin whose copy the repair moves when `moves_lodash` is set.
async fn downgrade_through_repair(
    root: &Utf8Path,
    moves_lodash: bool,
) -> eyre::Result<Result<ApplyReport>> {
    let lock = workspace(
        root,
        &[Importer {
            path: "apps/app",
            name: "app",
            deps: vec![
                ("happy-dom", "^20.11.1", "20.14.6"),
                ("lodash", "^4.17.20", "4.17.20"),
            ],
        }],
    )?;
    std::fs::write(
        root.join("apps/app/package.json"),
        indoc! {r#"
            {
              "name": "app",
              "dependencies": { "happy-dom": "^20.11.1", "lodash": "^4.17.20" },
              "devDependencies": { "happy-dom": "20.14.6", "lodash": "4.17.20" }
            }
        "#},
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let floated = moved(
        &lock,
        "apps/app",
        "happy-dom",
        ("^20.11.1", "20.14.6"),
        ("^20.11.1", "21.0.0"),
    );
    let mut repaired = moved(
        &lock,
        "apps/app",
        "happy-dom",
        ("^20.11.1", "20.14.6"),
        ("^20.11.1", "20.14.5"),
    );
    if moves_lodash {
        repaired = moved(
            &repaired,
            "apps/app",
            "lodash",
            ("^4.17.20", "4.17.20"),
            ("^4.17.20", "4.17.21"),
        );
    }
    std::fs::write(root.join("floated.yaml"), floated)?;
    std::fs::write(root.join("repaired.yaml"), repaired)?;
    let script = fake_pnpm(
        root,
        indoc! {r#"
              *"update "*)
                cp floated.yaml pnpm-lock.yaml; exit 0 ;;
              *"install"*)
                cp repaired.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![Change {
            downgrade: true,
            ..change("happy-dom", "20.14.6", "20.14.5", &HIDDEN_PIN_MEMBERS)
        }],
        rewrite_pins: true,
        ..Plan::default()
    };
    Ok(apply(&tool, &project(root), plan).await)
}

/// The pin rewrite `fix --downgrade-pinned` authorizes is recorded where the repair replays the
/// widen, so the downgrade lands through the override repair, while the unrelated pin beside it
/// stays protected there.
#[tokio::test]
async fn an_authorized_downgrade_lands_through_the_repair_beside_a_protected_pin()
-> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let landed = downgrade_through_repair(&root, false).await??;
    assert_eq!(applied_names(&landed), vec!["happy-dom"]);
    assert!(landed.skipped.is_empty(), "{:?}", landed.skipped);
    let after = read(&root, "apps/app/package.json")?;
    assert!(
        after.contains(r#""devDependencies": { "happy-dom": "20.14.5", "lodash": "4.17.20" }"#),
        "{after}"
    );

    let (_moved_dir, moved_root) = tempdir_root()?;
    let refused = downgrade_through_repair(&moved_root, true).await?;
    let Err(CoreError::UnacceptableResolve(detail)) = refused else {
        panic!("the repair moved the unrelated pin: {refused:?}");
    };
    assert_eq!(
        detail,
        "the resolve moved an exact pin it was not asked to rewrite: lodash resolves to \
             4.17.21 for apps/app/package.json, whose devDependencies pins 4.17.20"
    );
    Ok(())
}

/// The inconsistency a repair leaves behind in [`persistent_inconsistency`].
#[derive(Clone, Copy)]
enum Persistent {
    /// `dep` stays out of its caret range, and no pin moves.
    OutOfRange,
    /// `dep` stays out of its caret range, and the repair also moves the protected `lodash`
    /// pin.
    OutOfRangeMovingPin,
    /// `dep` lands at its target, but the importer's exact `pinned: 1.0.0` stays floated to
    /// `1.2.0`.
    /// The manifest declares the pin in `dependencies`, where it is protected, or in
    /// `peerDependencies`, where the pin guard does not judge it.
    FloatedExactPin { protected: bool },
}

/// A repair that leaves the lock inconsistent fails as a stale lock, unless the repair also
/// moved a protected pin: that refusal is a resolver verdict the recovery can isolate, which a
/// stale lock is not.
async fn persistent_inconsistency(
    root: &Utf8Path,
    persistent: Persistent,
) -> eyre::Result<CoreError> {
    let lock = workspace(
        root,
        &[Importer {
            path: ".",
            name: "app",
            deps: vec![
                ("dep", "^1.0.0", "1.0.0"),
                ("lodash", "^4.17.20", "4.17.20"),
                ("pinned", "1.0.0", "1.0.0"),
            ],
        }],
    )?;
    // The pin sits beside `dep` where the manifest protects it, and in `peerDependencies`,
    // which the pin guard does not judge, where nothing does.
    let (dependencies, peers) = match persistent {
        Persistent::FloatedExactPin { protected: false } => (
            r#""dep": "^1.0.0", "lodash": "^4.17.20""#,
            r#", "peerDependencies": { "pinned": "1.0.0" }"#,
        ),
        Persistent::OutOfRange
        | Persistent::OutOfRangeMovingPin
        | Persistent::FloatedExactPin { protected: true } => (
            r#""dep": "^1.0.0", "lodash": "^4.17.20", "pinned": "1.0.0""#,
            "",
        ),
    };
    std::fs::write(
        root.join("package.json"),
        formatdoc! {r#"
            {{
              "name": "app",
              "dependencies": {{ {dependencies} }},
              "devDependencies": {{ "lodash": "4.17.20" }}{peers}
            }}
        "#},
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let out_of_range = moved(&lock, ".", "dep", ("^1.0.0", "1.0.0"), ("^1.0.0", "2.0.0"));
    let (floated, repaired) = match persistent {
        Persistent::OutOfRange => (out_of_range.clone(), out_of_range),
        Persistent::OutOfRangeMovingPin => {
            let repaired = moved(
                &out_of_range,
                ".",
                "lodash",
                ("^4.17.20", "4.17.20"),
                ("^4.17.20", "4.17.21"),
            );
            (out_of_range, repaired)
        }
        Persistent::FloatedExactPin { .. } => {
            let landed = moved(&lock, ".", "dep", ("^1.0.0", "1.0.0"), ("^1.0.0", "1.1.0"));
            let floated = moved(
                &landed,
                ".",
                "pinned",
                ("1.0.0", "1.0.0"),
                ("1.0.0", "1.2.0"),
            );
            (floated.clone(), floated)
        }
    };
    std::fs::write(root.join("floated.yaml"), floated)?;
    std::fs::write(root.join("repaired.yaml"), repaired)?;
    let script = fake_pnpm(
        root,
        indoc! {r#"
              *"update "*)
                cp floated.yaml pnpm-lock.yaml; exit 0 ;;
              *"install"*)
                cp repaired.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change("dep", "1.0.0", "1.1.0", &[("app", ".")])],
        ..Plan::default()
    };
    match apply(&tool, &project(root), plan).await {
        Ok(report) => eyre::bail!("an inconsistent repair must fail: {report:?}"),
        Err(error) => Ok(error),
    }
}

/// The pin guard runs before the persistent-inconsistency fallback, so a repair that moved a
/// protected pin is refused as such, while one that moved none still fails as a stale lock.
#[tokio::test]
async fn a_moved_pin_is_refused_before_the_stale_lock_fallback() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let error = persistent_inconsistency(&root, Persistent::OutOfRangeMovingPin).await?;
    let CoreError::UnacceptableResolve(detail) = error else {
        panic!("the pin refusal wins: {error:?}");
    };
    assert!(
        detail.contains(
            "lodash resolves to 4.17.21 for package.json, whose devDependencies pins 4.17.20"
        ),
        "{detail}"
    );

    let (_stale_dir, stale_root) = tempdir_root()?;
    let error = persistent_inconsistency(&stale_root, Persistent::OutOfRange).await?;
    assert!(matches!(error, CoreError::StaleLock(_)), "{error:?}");
    Ok(())
}

/// An exact importer pin that the targeted `update` floats within its major and the repair
/// leaves floated takes the same path.
/// Where the manifest protects the pin, the pin refusal still wins over the stale lock.
/// Where nothing protects it, the persistent mismatch fails as a stale lock instead of being
/// committed.
#[tokio::test]
async fn a_persistently_floated_exact_pin_is_refused_or_stale() -> eyre::Result<()> {
    // Both runs reach the verdict through the repair: the targeted update floats the pin, and
    // the override engine's resolution-only install retries the same pins.
    let repaired = |root: &Utf8Path| {
        let legs = legs(root);
        assert!(
            legs.first().is_some_and(|leg| leg.contains(" update "))
                && legs.iter().any(|leg| leg.contains("--resolution-only")),
            "the floated pin sends the round through the repair: {legs:?}"
        );
    };

    let (_dir, root) = tempdir_root()?;
    let error =
        persistent_inconsistency(&root, Persistent::FloatedExactPin { protected: true }).await?;
    let CoreError::UnacceptableResolve(detail) = error else {
        panic!("the pin refusal wins: {error:?}");
    };
    assert!(
        detail.contains("pinned resolves to 1.2.0 for package.json, whose dependencies pins 1.0.0"),
        "{detail}"
    );
    repaired(&root);

    let (_stale_dir, stale_root) = tempdir_root()?;
    let error = persistent_inconsistency(
        &stale_root,
        Persistent::FloatedExactPin { protected: false },
    )
    .await?;
    let CoreError::StaleLock(detail) = error else {
        panic!("an unprotected floated pin is a stale lock: {error:?}");
    };
    assert!(
        detail.contains("dependency pinned: version 1.2.0 does not satisfy range 1.0.0"),
        "{detail}"
    );
    repaired(&stale_root);
    Ok(())
}

/// The peer check reads the manifest of a linked package that no workspace glob covers, so the
/// baseline holds it too, and an edit of it during a run is seen.
#[test]
fn the_baseline_holds_every_manifest_the_peer_check_reads() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = indoc! {"
        lockfileVersion: '9.0'

        importers:

          .:
            dependencies:
              plugin:
                specifier: link:vendor/plugin
                version: link:vendor/plugin
    "};
    std::fs::write(root.join("pnpm-lock.yaml"), lock)?;
    std::fs::write(root.join("package.json"), r#"{ "name": "app" }"#)?;
    std::fs::create_dir_all(root.join("vendor/plugin"))?;
    std::fs::write(
        root.join("vendor/plugin/package.json"),
        r#"{ "name": "plugin", "peerDependencies": { "react": "^18" } }"#,
    )?;
    let project = project(&root);
    let baseline = baseline::<Pnpm>(&project, &Plan::default())?;
    let paths: Vec<_> = baseline
        .files()
        .iter()
        .map(|file| manifest::display_rel(file.path()))
        .collect();
    assert!(
        paths.contains(&"vendor/plugin/package.json".to_owned()),
        "{paths:?}"
    );
    Ok(())
}

/// A lock the run created has no baseline for the importer guards, yet its pins are still
/// judged: a pinned dependency resolved off its pin is refused.
#[test]
fn the_pin_guard_runs_without_a_baseline_lock() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let settled = workspace(
        &root,
        &[Importer {
            path: ".",
            name: "app",
            deps: vec![("lodash", "^4.17.20", "4.17.21")],
        }],
    )?;
    std::fs::write(
        root.join("package.json"),
        r#"{ "name": "app", "devDependencies": { "lodash": "4.17.20" } }"#,
    )?;
    let baseline = MutationBaseline::read(&root, [Utf8PathBuf::from("package.json")])?;
    let protected = ProtectedPins::from_baseline::<Pnpm>(&baseline)?;
    let after_members = Pnpm::member_sources(&settled);
    let guard = |content: &str| {
        guard_settled_lock::<Pnpm>(
            &mut ApplyReport::default(),
            (None, content),
            (None, &after_members),
            &HashSet::new(),
            &SingleCopyPolicy::default(),
            PinGuard {
                protected: &protected,
                authorized: &AuthorizedPins::default(),
                edits: EditStates::NONE,
            },
        )
    };

    let refused = guard(&settled);
    assert!(
        matches!(&refused, Err(CoreError::UnacceptableResolve(detail)) if detail.contains("lodash resolves to 4.17.21")),
        "{refused:?}"
    );
    let on_pin = settled.replace("4.17.21", "4.17.20");
    assert!(guard(&on_pin).is_ok());
    Ok(())
}

/// Only the declaring members the run manages can hold a move on a hidden pin: an excluded
/// importer's pin is not the run's to judge, while the same pin in a managed member holds.
#[test]
fn an_excluded_importers_hidden_pin_does_not_hold() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[
            Importer {
                path: ".",
                name: "root",
                deps: vec![("happy-dom", "^20.11.1", "20.14.5")],
            },
            Importer {
                path: "apps/app",
                name: "app",
                deps: vec![("happy-dom", "^20.11.1", "20.14.5")],
            },
        ],
    )?;
    std::fs::write(
        root.join("package.json"),
        indoc! {r#"
            {
              "name": "root",
              "dependencies": { "happy-dom": "^20.11.1" },
              "devDependencies": { "happy-dom": "20.14.5" }
            }
        "#},
    )?;
    let managed = Plan {
        changes: vec![change(
            "happy-dom",
            "20.14.5",
            "20.14.6",
            &HIDDEN_PIN_MEMBERS,
        )],
        excluded_members: vec![member("root", ".")],
        ..Plan::default()
    };
    let both = Plan {
        changes: vec![change(
            "happy-dom",
            "20.14.5",
            "20.14.6",
            &[("root", "."), ("app", "apps/app")],
        )],
        ..Plan::default()
    };

    assert!(
        held_splits::<Pnpm>(Some(&root), Some(&lock), &managed)
            .names
            .is_empty()
    );
    let held = held_splits::<Pnpm>(Some(&root), Some(&lock), &both);
    assert_eq!(
        held.reasons.get("happy-dom"),
        Some(&SplitHold::ManifestPin {
            range: "20.14.5".to_string(),
        })
    );
    Ok(())
}

/// Released from the split hold, the joint pin is still verified per importer: when pnpm lands
/// it in only some of them, the candidate is rolled back together with the widened carets.
#[tokio::test]
async fn a_partial_cross_major_landing_restores_the_widened_carets() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = caret_spellings_fixture(&root)?;
    let manifests = CARET_SPELLING_MEMBERS
        .iter()
        .map(|(_, path)| read(&root, &format!("{path}/package.json")))
        .collect::<eyre::Result<Vec<_>>>()?;
    let partial = moved(
        &lock,
        "apps/frontend",
        "happy-dom",
        ("^20.11.1", "20.14.5"),
        ("^21.0.4", "21.0.4"),
    );
    std::fs::write(root.join("partial.yaml"), partial)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"happy-dom@21.0.4"*)
                cp partial.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change(
            "happy-dom",
            "20.14.5",
            "21.0.4",
            &CARET_SPELLING_MEMBERS,
        )],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(report.applied, []);
    let [skip] = report.skipped.as_slice() else {
        panic!("{:?}", report.skipped);
    };
    assert_eq!(skip.reason, SkipReason::ResolverConflict);
    assert!(
        skip.detail
            .as_deref()
            .is_some_and(|detail| detail.contains("rolled back"))
    );
    for ((_, path), before) in CARET_SPELLING_MEMBERS.iter().zip(&manifests) {
        assert_eq!(
            &read(&root, &format!("{path}/package.json"))?,
            before,
            "{path}"
        );
    }
    assert_eq!(read(&root, "pnpm-lock.yaml")?, lock);
    Ok(())
}

/// A declaring member whose manifest is gone cannot confirm the widen, so the name stays held
/// and its row names the manifest.
#[tokio::test]
async fn a_missing_declaring_manifest_keeps_the_hold() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    caret_spellings_fixture(&root)?;
    std::fs::remove_file(root.join("apps/legacy/package.json"))?;
    let script = fake_pnpm(&root, "")?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change(
            "happy-dom",
            "20.14.5",
            "21.0.4",
            &CARET_SPELLING_MEMBERS,
        )],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(report.applied, []);
    let [skip] = report.skipped.as_slice() else {
        panic!("{:?}", report.skipped);
    };
    assert_eq!(skip.reason, SkipReason::MultiVersionHeld);
    let detail = skip.detail.as_deref().expect("detail");
    assert!(
        detail.contains("apps/legacy/package.json could not be read"),
        "{detail}"
    );
    assert!(detail.contains("restore or repair it"), "{detail}");
    assert!(
        !detail.contains("--rewrite"),
        "no widen rewrites a missing manifest: {detail}"
    );
    assert_eq!(legs(&root), [] as [String; 0]);
    Ok(())
}

/// A transitive copy of a name has no declaring manifest, so it cannot confirm or veto the
/// ceiling widen of the declared copy; in particular the root manifest it would fall back to
/// may belong to an excluded importer whose exact pin is not the run's to judge.
#[test]
fn a_transitive_copy_does_not_veto_the_widen_of_the_declared_copy() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[
            Importer {
                path: ".",
                name: "root",
                deps: vec![("happy-dom", "20.14.5", "20.14.5")],
            },
            Importer {
                path: "apps/frontend",
                name: "frontend",
                deps: vec![("happy-dom", "^20.11.1", "20.14.5")],
            },
            Importer {
                path: "apps/legacy",
                name: "legacy",
                deps: vec![("happy-dom", "^20.9.0", "20.14.5")],
            },
        ],
    )?;
    let members = &CARET_SPELLING_MEMBERS[..2];
    let transitive = Change {
        from: Version::new("19.4.0"),
        direct: false,
        members: Vec::new(),
        ..change("happy-dom", "19.4.0", "21.0.4", &[])
    };
    let plan = Plan {
        changes: vec![
            change("happy-dom", "20.14.5", "21.0.4", members),
            transitive,
        ],
        excluded_members: vec![member("root", ".")],
        ..Plan::default()
    };

    assert!(
        held_splits::<Pnpm>(Some(&root), Some(&lock), &plan)
            .names
            .is_empty()
    );
    Ok(())
}

/// Without a project root to confirm the manifests, a ceiling widen stays held.
#[test]
fn a_ceiling_widen_without_manifests_stays_held() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = caret_spellings_fixture(&root)?;
    let plan = Plan {
        changes: vec![change(
            "happy-dom",
            "20.14.5",
            "21.0.4",
            &CARET_SPELLING_MEMBERS,
        )],
        ..Plan::default()
    };

    assert!(
        held_splits::<Pnpm>(None, Some(&lock), &plan)
            .names
            .contains("happy-dom")
    );
    assert!(
        held_splits::<Pnpm>(Some(&root), Some(&lock), &plan)
            .names
            .is_empty()
    );
    Ok(())
}

/// `--rewrite` converges a genuine split: `tailwind-merge@^2.6.0` in one importer beside
/// `^3.6.0` in another is pinned to 3.6.0 and the narrower range widened, while the importer
/// already on 3.6.0 is left alone.
/// Without `--rewrite` the same plan is held.
#[tokio::test]
async fn rewrite_converges_a_split_by_widening_the_declaring_range() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "packages/utils",
                name: "@x/utils",
                deps: vec![("tailwind-merge", "^2.6.0", "2.6.1")],
            },
            Importer {
                path: "apps/web",
                name: "@x/web",
                deps: vec![("tailwind-merge", "^3.6.0", "3.6.0")],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    // pnpm copies the (widened) manifest range into the importer entry and drops the old copy.
    let converged = moved(
        &lock,
        "packages/utils",
        "tailwind-merge",
        ("^2.6.0", "2.6.1"),
        ("^3.6.0", "3.6.0"),
    );
    std::fs::write(root.join("converged.yaml"), converged)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"--filter ./packages/utils --fail-if-no-match update tailwind-merge@3.6.0"*)
                cp converged.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let web_manifest = read(&root, "apps/web/package.json")?;
    let plan = |rewrite| Plan {
        changes: vec![change(
            "tailwind-merge",
            "2.6.1",
            "3.6.0",
            &[("@x/utils", "packages/utils")],
        )],
        rewrite,
        ..Plan::default()
    };

    let held = apply(&tool, &project(&root), plan(RewriteMode::Auto)).await?;
    assert_eq!(held.applied, []);
    let [skip] = held.skipped.as_slice() else {
        panic!("{:?}", held.skipped);
    };
    assert_eq!(skip.reason, SkipReason::MultiVersionHeld);
    assert!(
        skip.detail
            .as_deref()
            .is_some_and(|detail| detail.contains("--rewrite")),
        "{:?}",
        skip.detail
    );
    assert!(
        legs(&root).is_empty(),
        "without --rewrite the split stays held"
    );
    assert!(read(&root, "packages/utils/package.json")?.contains("^2.6.0"));

    let converged = apply(&tool, &project(&root), plan(RewriteMode::Always)).await?;
    assert_eq!(applied_names(&converged), vec!["tailwind-merge"]);
    assert!(converged.skipped.is_empty(), "{:?}", converged.skipped);
    assert!(
        read(&root, "packages/utils/package.json")?.contains("^3.6.0"),
        "the narrower declaring range is widened to admit the target"
    );
    assert_eq!(
        read(&root, "apps/web/package.json")?,
        web_manifest,
        "the importer already on the target is not rewritten"
    );
    assert!(
        !read(&root, "pnpm-lock.yaml")?.contains("tailwind-merge@2.6.1"),
        "the workspace converges on one copy"
    );
    Ok(())
}

/// A split `--rewrite` asks pnpm to converge but pnpm cannot jointly resolve (a peer contract
/// binds one importer's copy) fails loudly: the resolver's own verdict comes back as the error,
/// the widened manifests are restored, and the lock is left exactly as it was — never a
/// half-converged lock that does not install.
#[tokio::test]
async fn rewrite_that_cannot_jointly_resolve_fails_loudly_and_restores_manifests()
-> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "packages/utils",
                name: "@x/utils",
                deps: vec![("tailwind-merge", "^2.6.0", "2.6.1")],
            },
            Importer {
                path: "apps/web",
                name: "@x/web",
                deps: vec![("tailwind-merge", "^3.6.0", "3.6.0")],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"update tailwind-merge@3.6.0"*)
                echo "ERR_PNPM_PEER_DEP_ISSUES  Unmet peer dependencies" >&2; exit 1 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let utils_manifest = read(&root, "packages/utils/package.json")?;
    let web_manifest = read(&root, "apps/web/package.json")?;
    let plan = Plan {
        changes: vec![change(
            "tailwind-merge",
            "2.6.1",
            "3.6.0",
            &[("@x/utils", "packages/utils")],
        )],
        rewrite: RewriteMode::Always,
        ..Plan::default()
    };

    let error = apply(&tool, &project(&root), plan)
        .await
        .expect_err("a split pnpm cannot converge must not be committed");

    // The resolver's own verdict is what surfaces, so candidate isolation reports it as the
    // held row's detail.
    let CoreError::Tool { stderr, .. } = error else {
        panic!("{error:?}");
    };
    assert!(stderr.contains("ERR_PNPM_PEER_DEP_ISSUES"), "{stderr}");
    assert_eq!(legs(&root).len(), 1, "{:?}", legs(&root));
    // The widen that preceded the resolve is undone with it, and the lock is untouched.
    assert_eq!(read(&root, "packages/utils/package.json")?, utils_manifest);
    assert_eq!(read(&root, "apps/web/package.json")?, web_manifest);
    assert_eq!(read(&root, "pnpm-lock.yaml")?, lock);
    Ok(())
}

/// A name planned at two targets — `^22` and `^25` lines each advancing within themselves —
/// cannot be pinned by one joint update even under `--rewrite`; both rows stay held and say
/// what would converge them.
#[tokio::test]
async fn rewrite_cannot_converge_a_name_planned_at_two_targets() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "pkgs/low",
                name: "low",
                deps: vec![("@types/node", "^22.0.0", "22.19.20")],
            },
            Importer {
                path: "pkgs/high",
                name: "high",
                deps: vec![("@types/node", "^25.0.0", "25.9.2")],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let script = fake_pnpm(&root, "")?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![
            change(
                "@types/node",
                "22.19.20",
                "22.19.21",
                &[("low", "pkgs/low")],
            ),
            change("@types/node", "25.9.2", "25.9.3", &[("high", "pkgs/high")]),
        ],
        rewrite: RewriteMode::Always,
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(report.applied, []);
    assert_eq!(report.skipped.len(), 2, "{:?}", report.skipped);
    for skip in &report.skipped {
        assert_eq!(skip.reason, SkipReason::MultiVersionHeld);
        let detail = skip.detail.as_deref().expect("detail");
        assert!(detail.contains("several targets"), "{detail}");
        assert!(detail.contains("22.19.21, 25.9.3"), "{detail}");
        assert!(detail.contains("--major"), "{detail}");
        // The ranges are not to blame and `--rewrite` was already passed, so the row must say
        // neither.
        assert!(!detail.contains("pass --rewrite"), "{detail}");
        assert!(!detail.contains("not every declared range"), "{detail}");
    }
    assert_eq!(legs(&root), [] as [String; 0]);
    Ok(())
}

/// Only declared changes decide a split: a transitive change of an undeclared copy on another
/// line neither adds a second target nor is judged against the importer's range.
#[test]
fn a_transitive_copy_does_not_split_a_declared_name() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[Importer {
            path: ".",
            name: "app",
            deps: vec![("globals", "^17.9.0", "17.11.0")],
        }],
    )?;
    let plan = Plan {
        changes: vec![
            change("globals", "17.11.0", "17.13.0", &[("app", ".")]),
            Change {
                direct: false,
                ..change("globals", "16.4.0", "16.5.0", &[])
            },
        ],
        ..Plan::default()
    };
    let held = held_splits::<Pnpm>(Some(&root), Some(&lock), &plan);
    assert!(!held.names.contains("globals"), "{:?}", held.names);
    Ok(())
}

/// A single permissive range admitting both of a name's planned targets holds the name all the
/// same, under either rewrite mode: one joint update cannot pin one name to two versions, and
/// judged by the ranges alone the two pins would reach pnpm together.
/// One target for every line (`--major`) releases it, since every range admits that target.
#[test]
fn a_name_planned_at_two_targets_is_held_whatever_its_ranges_admit() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "pkgs/low",
                name: "low",
                deps: vec![("@types/node", ">=22", "22.19.20")],
            },
            Importer {
                path: "pkgs/high",
                name: "high",
                deps: vec![("@types/node", ">=22", "25.9.2")],
            },
        ],
    )?;
    let low = [("low", "pkgs/low")];
    let high = [("high", "pkgs/high")];
    for rewrite in [RewriteMode::Auto, RewriteMode::Always] {
        let two_targets = Plan {
            changes: vec![
                change("@types/node", "22.19.20", "22.19.21", &low),
                change("@types/node", "25.9.2", "25.9.3", &high),
            ],
            rewrite,
            ..Plan::default()
        };
        assert!(
            held_splits::<Pnpm>(None, Some(&lock), &two_targets)
                .names
                .contains("@types/node"),
            "{rewrite:?}"
        );
    }
    let one_target = Plan {
        changes: vec![
            change("@types/node", "22.19.20", "25.9.3", &low),
            change("@types/node", "25.9.2", "25.9.3", &high),
        ],
        ..Plan::default()
    };
    assert!(
        held_splits::<Pnpm>(None, Some(&lock), &one_target)
            .names
            .is_empty()
    );
    // The multi-target hold needs no lock: without one the two pins would otherwise reach
    // pnpm together.
    let two_targets = Plan {
        changes: vec![
            change("@types/node", "22.19.20", "22.19.21", &low),
            change("@types/node", "25.9.2", "25.9.3", &high),
        ],
        ..Plan::default()
    };
    assert!(
        held_splits::<Pnpm>(None, None, &two_targets)
            .names
            .contains("@types/node")
    );
    assert!(
        held_splits::<Pnpm>(None, None, &one_target)
            .names
            .is_empty()
    );
    Ok(())
}

/// A second copy the resolve adds below the importers' view — a transitive requirement pulling
/// an older line while every importer keeps the newest — changes neither the importer entries
/// nor the newest-copy diff, so it is named by its own warning rather than passing silently.
#[tokio::test]
async fn a_transitive_second_copy_the_resolve_adds_is_reported() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[Importer {
            path: "app",
            name: "app",
            deps: vec![("bar", "^1.0.0", "1.0.0"), ("stateful", "^1.9.0", "1.9.14")],
        }],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    // `bar@1.1.0` requires an older `stateful` line, so the graph gains `stateful@1.8.0` while
    // the importer stays on 1.9.14; the snapshot edge is what names bar as the requirer.
    let mut settled = moved(
        &lock,
        "app",
        "bar",
        ("^1.0.0", "1.0.0"),
        ("^1.0.0", "1.1.0"),
    );
    settled.push_str(&package_entry("stateful", "1.8.0"));
    settled.push_str(indoc! {"

        snapshots:

          bar@1.1.0:
            dependencies:
              stateful: 1.8.0
    "});
    std::fs::write(root.join("settled.yaml"), settled)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"update "*)
                cp settled.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change("bar", "1.0.0", "1.1.0", &[("app", "app")])],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(applied_names(&report), vec!["bar"]);
    let [warning] = report.warnings.as_slice() else {
        panic!("the new copy is reported once: {:?}", report.warnings);
    };
    assert_eq!(warning.package.as_deref(), Some("stateful"));
    // The copy was added, not held back, so the warning must not read as a `held` one — the
    // `outdated` summary's `held` count is about held rows and would otherwise never
    // reconcile with the warning block.
    assert_eq!(warning.kind, DiagnosticKind::DuplicateCopy);
    assert!(
        warning.message.contains("(1.9.14)") && warning.message.contains("1.8.0, 1.9.14"),
        "{}",
        warning.message
    );
    // The requirer is named from the settled lock's edges, so nobody greps `snapshots:`.
    assert!(
        warning
            .message
            .ends_with("1.8.0 required by bar@1.1.0; 1.9.14 in app"),
        "{}",
        warning.message
    );
    Ok(())
}

/// The `single-copy` gate: the same second copy is refused instead of committed — the batch
/// fails with the copy and its requirer named, so candidate isolation holds `bar` and restores
/// the lock — under the configured list and under `--fail-on-new-duplicate` alike, each
/// refusal naming the option responsible.
#[tokio::test]
async fn a_gated_name_gaining_a_second_copy_is_refused() -> eyre::Result<()> {
    for (policy, gate) in [
        (
            SingleCopyPolicy {
                names: ["stateful".to_string()].into_iter().collect(),
                every_name: false,
            },
            "`[tool.pnpm] single-copy`",
        ),
        (
            SingleCopyPolicy {
                names: BTreeSet::default(),
                every_name: true,
            },
            "`--fail-on-new-duplicate`",
        ),
    ] {
        let (_dir, root) = tempdir_root()?;
        let lock = workspace(
            &root,
            &[Importer {
                path: "app",
                name: "app",
                deps: vec![("bar", "^1.0.0", "1.0.0"), ("stateful", "^1.9.0", "1.9.14")],
            }],
        )?;
        std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
        let mut settled = moved(
            &lock,
            "app",
            "bar",
            ("^1.0.0", "1.0.0"),
            ("^1.0.0", "1.1.0"),
        );
        settled.push_str(&package_entry("stateful", "1.8.0"));
        settled.push_str(indoc! {"

            snapshots:

              bar@1.1.0:
                dependencies:
                  stateful: 1.8.0
        "});
        std::fs::write(root.join("settled.yaml"), settled)?;
        let script = fake_pnpm(
            &root,
            indoc! {r#"
                  *"update "*)
                    cp settled.yaml pnpm-lock.yaml; exit 0 ;;
            "#},
        )?;
        let tool = tool_with(&script)?;
        let plan = Plan {
            changes: vec![change("bar", "1.0.0", "1.1.0", &[("app", "app")])],
            single_copy: policy,
            ..Plan::default()
        };

        let error = apply(&tool, &project(&root), plan)
            .await
            .expect_err("a gated second copy must not be committed");

        let CoreError::UnacceptableResolve(detail) = error else {
            panic!("a gated copy is a non-local rejection for candidate isolation: {error:?}");
        };
        assert!(
            detail.starts_with(&format!(
                "the resolve added a second copy of stateful, which {gate} keeps single-copy: "
            )),
            "{detail}"
        );
        assert!(
            detail.ends_with("1.8.0 required by bar@1.1.0; 1.9.14 in app"),
            "the requirer is named on the refusal too: {detail}"
        );
    }
    Ok(())
}

/// The graph-level gate covers a name that was absent before the run and arrives at two
/// copies at once — both undeclared, each attributed to its requirer — as a refusal under the
/// listing and as a warning without it.
#[tokio::test]
async fn a_name_absent_before_the_run_and_at_two_copies_after_is_a_duplicate() -> eyre::Result<()> {
    for gated in [true, false] {
        let (_dir, root) = tempdir_root()?;
        let lock = workspace(
            &root,
            &[Importer {
                path: "app",
                name: "app",
                deps: vec![("bar", "^1.0.0", "1.0.0")],
            }],
        )?;
        std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
        // `bar@1.1.0` requires `stateful@1.8.0` directly and `qux`, which requires
        // `stateful@2.0.0`: two copies of a name the graph did not hold before.
        let mut settled = moved(
            &lock,
            "app",
            "bar",
            ("^1.0.0", "1.0.0"),
            ("^1.0.0", "1.1.0"),
        );
        settled.push_str(&package_entry("stateful", "1.8.0"));
        settled.push_str(&package_entry("stateful", "2.0.0"));
        settled.push_str(&package_entry("qux", "1.0.0"));
        settled.push_str(indoc! {"

            snapshots:

              bar@1.1.0:
                dependencies:
                  qux: 1.0.0
                  stateful: 1.8.0

              qux@1.0.0:
                dependencies:
                  stateful: 2.0.0
        "});
        std::fs::write(root.join("settled.yaml"), settled)?;
        let script = fake_pnpm(
            &root,
            indoc! {r#"
                  *"update "*)
                    cp settled.yaml pnpm-lock.yaml; exit 0 ;;
            "#},
        )?;
        let tool = tool_with(&script)?;
        let plan = Plan {
            changes: vec![change("bar", "1.0.0", "1.1.0", &[("app", "app")])],
            single_copy: SingleCopyPolicy {
                names: gated.then(|| "stateful".to_string()).into_iter().collect(),
                every_name: false,
            },
            ..Plan::default()
        };

        let outcome = apply(&tool, &project(&root), plan).await;

        let described = if gated {
            let Err(CoreError::UnacceptableResolve(detail)) = outcome else {
                panic!("two new copies of a gated name are refused: {outcome:?}");
            };
            assert!(
                detail.starts_with(
                    "the resolve added a second copy of stateful, which `[tool.pnpm] single-copy` keeps single-copy: "
                ),
                "{detail}"
            );
            detail
        } else {
            let report = outcome?;
            assert!(applied_names(&report).contains(&"bar"));
            let [warning] = report.warnings.as_slice() else {
                panic!("the new copies are reported once: {:?}", report.warnings);
            };
            assert_eq!(warning.kind, DiagnosticKind::DuplicateCopy);
            warning.message.clone()
        };
        assert!(
            described.contains(
                "stateful was absent from the graph before the run and is at several versions after it (1.8.0, 2.0.0)"
            ),
            "gated={gated}: {described}"
        );
        assert!(
            described.ends_with("1.8.0 required by bar@1.1.0; 2.0.0 required by qux@1.0.0"),
            "every copy is attributed: {described}"
        );
    }
    Ok(())
}

/// A listed name that was already at several copies before the run is nobody's landing to
/// refuse — refusing would hold every upgrade forever — so it is reported instead, and the
/// batch lands.
#[tokio::test]
async fn a_listed_name_already_at_several_copies_is_reported_not_refused() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let mut lock = workspace(
        &root,
        &[Importer {
            path: "app",
            name: "app",
            deps: vec![("bar", "^1.0.0", "1.0.0"), ("stateful", "^1.9.0", "1.9.14")],
        }],
    )?;
    // A transitive `stateful@1.8.0` beside the importer's 1.9.14, before anything runs.
    lock.push_str(&package_entry("stateful", "1.8.0"));
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let settled = moved(
        &lock,
        "app",
        "bar",
        ("^1.0.0", "1.0.0"),
        ("^1.0.0", "1.1.0"),
    );
    std::fs::write(root.join("settled.yaml"), settled)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"update "*)
                cp settled.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change("bar", "1.0.0", "1.1.0", &[("app", "app")])],
        single_copy: SingleCopyPolicy {
            names: ["stateful".to_string()].into_iter().collect(),
            every_name: false,
        },
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(applied_names(&report), vec!["bar"]);
    let [warning] = report.warnings.as_slice() else {
        panic!(
            "the unenforceable listing is reported once: {:?}",
            report.warnings
        );
    };
    assert_eq!(warning.kind, DiagnosticKind::DuplicateCopy);
    assert_eq!(warning.package.as_deref(), Some("stateful"));
    assert!(
        warning
            .message
            .contains("already resolved at several versions before the run (1.8.0, 1.9.14)"),
        "{}",
        warning.message
    );
    Ok(())
}

/// The importer guard judges a split from one importer version to several; a name no importer
/// held before the run that arrives held at two versions is still a name at several copies
/// where the graph had at most one, so the graph guard refuses it under the gate and reports
/// it without — naming the importers, since no requirement edge binds an importer's own copy.
#[tokio::test]
async fn a_name_arriving_at_two_importer_held_copies_is_a_duplicate() -> eyre::Result<()> {
    for gated in [true, false] {
        let (_dir, root) = tempdir_root()?;
        let lock = workspace(
            &root,
            &[
                Importer {
                    path: "app",
                    name: "app",
                    deps: vec![("bar", "^1.0.0", "1.0.0")],
                },
                Importer {
                    path: "lib",
                    name: "lib",
                    deps: vec![("bar", "^1.0.0", "1.0.0")],
                },
            ],
        )?;
        std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
        // The settled lock holds `stateful` in both importers at different versions, with no
        // copy anywhere before the run; `workspace` rewrites the manifests to match.
        let settled = workspace(
            &root,
            &[
                Importer {
                    path: "app",
                    name: "app",
                    deps: vec![("bar", "^1.0.0", "1.1.0"), ("stateful", "^1.0.0", "1.0.0")],
                },
                Importer {
                    path: "lib",
                    name: "lib",
                    deps: vec![("bar", "^1.0.0", "1.1.0"), ("stateful", "^2.0.0", "2.0.0")],
                },
            ],
        )?;
        std::fs::write(root.join("settled.yaml"), settled)?;
        let script = fake_pnpm(
            &root,
            indoc! {r#"
                  *"update "*)
                    cp settled.yaml pnpm-lock.yaml; exit 0 ;;
            "#},
        )?;
        let tool = tool_with(&script)?;
        let plan = Plan {
            changes: vec![change(
                "bar",
                "1.0.0",
                "1.1.0",
                &[("app", "app"), ("lib", "lib")],
            )],
            single_copy: SingleCopyPolicy {
                names: BTreeSet::new(),
                every_name: gated,
            },
            ..Plan::default()
        };

        let outcome = apply(&tool, &project(&root), plan).await;

        let described = if gated {
            let Err(CoreError::UnacceptableResolve(detail)) = outcome else {
                panic!("two importer-held copies of a new name are refused: {outcome:?}");
            };
            assert!(
                detail.starts_with(
                    "the resolve added a second copy of stateful, which `--fail-on-new-duplicate` keeps single-copy: "
                ),
                "{detail}"
            );
            detail
        } else {
            let report = outcome?;
            assert!(applied_names(&report).contains(&"bar"));
            let warning = report
                .warnings
                .iter()
                .find(|warning| warning.kind == DiagnosticKind::DuplicateCopy)
                .unwrap_or_else(|| panic!("the new copies are reported: {:?}", report.warnings));
            warning.message.clone()
        };
        // The copies are named with their holders rather than a requirer no edge binds.
        assert!(
            described.ends_with(
                "stateful was absent from the graph before the run and is at several versions after it (1.0.0, 2.0.0): 1.0.0 in app; 2.0.0 in lib"
            ),
            "gated={gated}: {described}"
        );
    }
    Ok(())
}

/// A name already at several copies before the run gets its standing split reported, not
/// refused; a copy the run adds beside that split is its doing all the same, so it is refused
/// under either gate and reported without one, with the complete version sets and the requirer
/// of every copy, the retained ones included.
#[tokio::test]
async fn a_copy_added_beside_a_standing_split_is_a_duplicate() -> eyre::Result<()> {
    for gate in [
        Some("`[tool.pnpm] single-copy`"),
        Some("`--fail-on-new-duplicate`"),
        None,
    ] {
        let (_dir, root) = tempdir_root()?;
        let mut lock = workspace(
            &root,
            &[Importer {
                path: "app",
                name: "app",
                deps: vec![("bar", "^1.0.0", "1.0.0"), ("stateful", "^2.0.0", "2.0.0")],
            }],
        )?;
        // A transitive `stateful@1.0.0` beside the importer's 2.0.0, before anything runs.
        lock.push_str(&package_entry("stateful", "1.0.0"));
        std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
        // `bar@1.1.0` requires `stateful@3.0.0`: a third copy the run adds.
        let mut settled = moved(
            &lock,
            "app",
            "bar",
            ("^1.0.0", "1.0.0"),
            ("^1.0.0", "1.1.0"),
        );
        settled.push_str(&package_entry("stateful", "3.0.0"));
        settled.push_str(&package_entry("legacy", "1.0.0"));
        // `legacy@1.0.0` keeps the transitive 1.0.0, which the report names beside the new copy.
        settled.push_str(indoc! {"

            snapshots:

              bar@1.1.0:
                dependencies:
                  stateful: 3.0.0

              legacy@1.0.0:
                dependencies:
                  stateful: 1.0.0
        "});
        std::fs::write(root.join("settled.yaml"), settled)?;
        let script = fake_pnpm(
            &root,
            indoc! {r#"
                  *"update "*)
                    cp settled.yaml pnpm-lock.yaml; exit 0 ;;
            "#},
        )?;
        let tool = tool_with(&script)?;
        let plan = Plan {
            changes: vec![change("bar", "1.0.0", "1.1.0", &[("app", "app")])],
            single_copy: SingleCopyPolicy {
                names: (gate == Some("`[tool.pnpm] single-copy`"))
                    .then(|| "stateful".to_string())
                    .into_iter()
                    .collect(),
                every_name: gate == Some("`--fail-on-new-duplicate`"),
            },
            ..Plan::default()
        };

        let outcome = apply(&tool, &project(&root), plan).await;

        let described = if let Some(gate) = gate {
            let Err(CoreError::UnacceptableResolve(detail)) = outcome else {
                panic!("a copy added beside a standing split is refused under {gate}: {outcome:?}");
            };
            assert!(
                detail.starts_with(&format!(
                    "the resolve added another copy of stateful, which {gate} keeps single-copy: "
                )),
                "{detail}"
            );
            detail
        } else {
            let report = outcome?;
            assert!(applied_names(&report).contains(&"bar"));
            let [warning] = report.warnings.as_slice() else {
                panic!(
                    "the added copy is reported once, not beside a standing-split note: {:?}",
                    report.warnings
                );
            };
            assert_eq!(warning.kind, DiagnosticKind::DuplicateCopy);
            warning.message.clone()
        };
        assert!(
            described.ends_with(
                "stateful was already at several versions before the run (1.0.0, 2.0.0) and at more after it (1.0.0, 2.0.0, 3.0.0): 1.0.0 required by legacy@1.0.0; 2.0.0 in app; 3.0.0 required by bar@1.1.0"
            ),
            "gate={gate:?}: {described}"
        );
    }
    Ok(())
}

/// A standing split gains a copy whichever side holds the new one: an importer moving onto a
/// third version while a dependent keeps the one it left is the graph at three copies where
/// it had two — refused under a gate and reported without one, with the holder named.
#[tokio::test]
async fn an_importer_moving_onto_a_third_copy_beside_a_standing_split_is_a_duplicate()
-> eyre::Result<()> {
    for gated in [true, false] {
        let (_dir, root) = tempdir_root()?;
        let mut lock = workspace(
            &root,
            &[Importer {
                path: "app",
                name: "app",
                deps: vec![("stateful", "^2.0.0", "2.0.0")],
            }],
        )?;
        // A transitive `stateful@1.0.0` beside the importer's 2.0.0, before anything runs.
        lock.push_str(&package_entry("stateful", "1.0.0"));
        std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
        // The importer moves to 2.5.0 within its range; a dependent still requires 2.0.0, so
        // that entry stays in the graph beside the new one.
        let mut settled = moved(
            &lock,
            "app",
            "stateful",
            ("^2.0.0", "2.0.0"),
            ("^2.0.0", "2.5.0"),
        );
        settled.push_str(&package_entry("stateful", "2.0.0"));
        std::fs::write(root.join("settled.yaml"), settled)?;
        let script = fake_pnpm(
            &root,
            indoc! {r#"
                  *"update "*)
                    cp settled.yaml pnpm-lock.yaml; exit 0 ;;
            "#},
        )?;
        let tool = tool_with(&script)?;
        let plan = Plan {
            changes: vec![change("stateful", "2.0.0", "2.5.0", &[("app", "app")])],
            single_copy: SingleCopyPolicy {
                names: BTreeSet::new(),
                every_name: gated,
            },
            ..Plan::default()
        };

        let outcome = apply(&tool, &project(&root), plan).await;

        let described = if gated {
            let Err(CoreError::UnacceptableResolve(detail)) = outcome else {
                panic!("a third copy the importer moved onto is refused: {outcome:?}");
            };
            assert!(
                detail.starts_with(
                    "the resolve added another copy of stateful, which `--fail-on-new-duplicate` keeps single-copy: "
                ),
                "{detail}"
            );
            detail
        } else {
            let report = outcome?;
            assert_eq!(applied_names(&report), vec!["stateful"]);
            let [warning] = report.warnings.as_slice() else {
                panic!("the third copy is reported once: {:?}", report.warnings);
            };
            assert_eq!(warning.kind, DiagnosticKind::DuplicateCopy);
            warning.message.clone()
        };
        assert!(
            described.contains(
                "stateful was already at several versions before the run (1.0.0, 2.0.0) and at more after it (1.0.0, 2.0.0, 2.5.0): "
            ) && described.ends_with("; 2.5.0 in app"),
            "gated={gated}: {described}"
        );
    }
    Ok(())
}

/// A copy that merely moves beside a standing split leaves the count alone: a dependent's
/// requirement replacing the stray 1.0.0 with 4.0.0 is still two copies, so a listed name gets
/// only its standing-split note, the flag says nothing, and the batch lands either way.
#[tokio::test]
async fn a_moved_copy_beside_a_standing_split_is_not_a_duplicate() -> eyre::Result<()> {
    for listed in [true, false] {
        let (_dir, root) = tempdir_root()?;
        let base = workspace(
            &root,
            &[Importer {
                path: "app",
                name: "app",
                deps: vec![("bar", "^1.0.0", "1.0.0"), ("stateful", "^2.0.0", "2.0.0")],
            }],
        )?;
        let mut lock = base.clone();
        lock.push_str(&package_entry("stateful", "1.0.0"));
        std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
        // `bar@1.1.0` requires `stateful@4.0.0` where `bar@1.0.0` required 1.0.0: the stray
        // copy moves and nothing is added.
        let mut settled = moved(
            &base,
            "app",
            "bar",
            ("^1.0.0", "1.0.0"),
            ("^1.0.0", "1.1.0"),
        );
        settled.push_str(&package_entry("stateful", "4.0.0"));
        settled.push_str(indoc! {"

            snapshots:

              bar@1.1.0:
                dependencies:
                  stateful: 4.0.0
        "});
        std::fs::write(root.join("settled.yaml"), settled)?;
        let script = fake_pnpm(
            &root,
            indoc! {r#"
                  *"update "*)
                    cp settled.yaml pnpm-lock.yaml; exit 0 ;;
            "#},
        )?;
        let tool = tool_with(&script)?;
        let plan = Plan {
            changes: vec![change("bar", "1.0.0", "1.1.0", &[("app", "app")])],
            single_copy: SingleCopyPolicy {
                names: listed.then(|| "stateful".to_string()).into_iter().collect(),
                every_name: !listed,
            },
            ..Plan::default()
        };

        let report = apply(&tool, &project(&root), plan).await?;

        // `stateful` shows as a collateral move, which is what it is.
        assert!(applied_names(&report).contains(&"bar"));
        if listed {
            let [note] = report.warnings.as_slice() else {
                panic!("only the standing split is noted: {:?}", report.warnings);
            };
            assert!(
                note.message
                    .contains("already resolved at several versions before the run (1.0.0, 2.0.0)"),
                "{}",
                note.message
            );
        } else {
            assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        }
    }
    Ok(())
}

/// An excluded importer left on a version the graph already had elsewhere adds no copy: two
/// versions before and after, so a listed name is not refused — the deliberate split is
/// reported as the exclusion asked, the standing split is noted, and the batch lands.
#[tokio::test]
async fn an_excluded_importer_left_on_an_existing_copy_is_not_refused() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let mut lock = mongoose_workspace(&root, "9.8.0")?;
    // A transitive `mongoose@9.9.3` already in the graph before the run.
    lock.push_str(&package_entry("mongoose", "9.9.3"));
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let app_only = moved(
        &lock,
        "app",
        "mongoose",
        ("^9.8.0", "9.8.0"),
        ("^9.8.0", "9.9.3"),
    );
    std::fs::write(root.join("app-only.yaml"), app_only)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"--filter ./app --fail-if-no-match"*)
                cp app-only.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change("mongoose", "9.8.0", "9.9.3", &[("app", "app")])],
        excluded_members: vec![member("legacy", "legacy")],
        single_copy: SingleCopyPolicy {
            names: ["mongoose".to_string()].into_iter().collect(),
            every_name: false,
        },
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(applied_names(&report), vec!["mongoose"]);
    let [split, standing] = report.warnings.as_slice() else {
        panic!(
            "the deliberate split and the standing split are each noted: {:?}",
            report.warnings
        );
    };
    assert!(
        split
            .message
            .contains("excluded from this run and were left in place"),
        "{}",
        split.message
    );
    assert!(
        standing
            .message
            .contains("already resolved at several versions before the run (9.8.0, 9.9.3)"),
        "{}",
        standing.message
    );
    Ok(())
}

/// A transitive third copy beside a deliberate excluded-importer split is still reported with
/// its requirer: the split warning explains the importers' two copies, not a copy no importer
/// declares.
#[tokio::test]
async fn a_third_copy_beside_a_deliberate_excluded_split_is_still_reported() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = mongoose_workspace(&root, "9.8.0")?;
    let mut app_only = moved(
        &lock,
        "app",
        "mongoose",
        ("^9.8.0", "9.8.0"),
        ("^9.8.0", "9.9.3"),
    );
    app_only.push_str(&package_entry("mongoose", "9.7.0"));
    app_only.push_str(&package_entry("legacy-tool", "1.0.0"));
    app_only.push_str(indoc! {"

        snapshots:

          legacy-tool@1.0.0:
            dependencies:
              mongoose: 9.7.0
    "});
    std::fs::write(root.join("app-only.yaml"), app_only)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"--filter ./app --fail-if-no-match"*)
                cp app-only.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change("mongoose", "9.8.0", "9.9.3", &[("app", "app")])],
        excluded_members: vec![member("legacy", "legacy")],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert_eq!(applied_names(&report), vec!["mongoose"]);
    let [split, third] = report.warnings.as_slice() else {
        panic!(
            "the split and the third copy are each reported: {:?}",
            report.warnings
        );
    };
    assert!(
        split
            .message
            .contains("excluded from this run and were left in place"),
        "{}",
        split.message
    );
    assert_eq!(third.kind, DiagnosticKind::DuplicateCopy);
    assert!(
        third.message.ends_with(
            "9.7.0 required by legacy-tool@1.0.0; 9.8.0 in legacy (excluded); 9.9.3 in app"
        ),
        "the third copy is attributed, not hidden behind the split: {}",
        third.message
    );
    Ok(())
}

/// A gated name is refused even when the second copy is the one an exclusion asked for: the
/// excluded importer left on the old version is still a second copy in the lock the workspace
/// installs. The way out is spelled for the gate that fired, and only promised when lifting
/// the exclusion would converge the copies — not while another package still requires the
/// left-behind version, which the refusal names instead.
#[tokio::test]
async fn a_gated_name_left_in_an_excluded_importer_is_refused() -> eyre::Result<()> {
    for case in Case::iter() {
        let (_dir, root) = tempdir_root()?;
        let lock = mongoose_workspace(&root, "9.8.0")?;
        let mut app_only = moved(
            &lock,
            "app",
            "mongoose",
            ("^9.8.0", "9.8.0"),
            ("^9.8.0", "9.9.3"),
        );
        if matches!(case, Case::ListedButRequired) {
            // `legacy-tool@1.0.0` requires the version the excluded importer was left on.
            app_only.push_str(&package_entry("legacy-tool", "1.0.0"));
            app_only.push_str(indoc! {"

                snapshots:

                  legacy-tool@1.0.0:
                    dependencies:
                      mongoose: 9.8.0
            "});
        }
        std::fs::write(root.join("app-only.yaml"), app_only)?;
        let script = fake_pnpm(
            &root,
            indoc! {r#"
                  *"--filter ./app --fail-if-no-match"*)
                    cp app-only.yaml pnpm-lock.yaml; exit 0 ;;
            "#},
        )?;
        let tool = tool_with(&script)?;
        let (listed, flag) = case.gates();
        let plan = Plan {
            changes: vec![change("mongoose", "9.8.0", "9.9.3", &[("app", "app")])],
            excluded_members: vec![member("legacy", "legacy")],
            single_copy: SingleCopyPolicy {
                names: listed.then(|| "mongoose".to_string()).into_iter().collect(),
                every_name: flag,
            },
            ..Plan::default()
        };

        let error = apply(&tool, &project(&root), plan)
            .await
            .expect_err("a gated name split by an exclusion must not be committed");

        let CoreError::UnacceptableResolve(detail) = error else {
            panic!("a gated split is a non-local rejection for candidate isolation: {error:?}");
        };
        assert!(
            detail.contains("9.8.0 in legacy") && detail.contains("9.9.3 in app"),
            "the importers on each side: {detail}"
        );
        // The excluded importer never moves, so the refusal would recur forever without a
        // way out, spelled for every gate that fired; a copy another package requires gets
        // the ordinary refusal naming that requirer, since lifting the exclusion would not
        // converge it.
        let (prefix, suffix) = case.expectation();
        assert!(detail.starts_with(prefix), "{detail}");
        assert!(detail.ends_with(suffix), "{detail}");
    }
    Ok(())
}

/// The gate configurations and lock shapes of
/// [`a_gated_name_left_in_an_excluded_importer_is_refused`].
#[derive(strum::EnumIter)]
enum Case {
    Listed,
    Flag,
    Both,
    ListedButRequired,
}

impl Case {
    /// `(listed, flag)`.
    fn gates(&self) -> (bool, bool) {
        match self {
            Case::Listed | Case::ListedButRequired => (true, false),
            Case::Flag => (false, true),
            Case::Both => (true, true),
        }
    }

    /// The refusal's `(prefix, suffix)`.
    fn expectation(&self) -> (&'static str, &'static str) {
        match self {
            Case::Listed => (
                "the resolve left an excluded importer on a second copy of mongoose, which `[tool.pnpm] single-copy` keeps single-copy: ",
                "; drop mongoose from the listing, or bring legacy into the run (lift its exclusion) so the copies converge",
            ),
            Case::Flag => (
                "the resolve left an excluded importer on a second copy of mongoose, which `--fail-on-new-duplicate` keeps single-copy: ",
                "; run without `--fail-on-new-duplicate`, or bring legacy into the run (lift its exclusion) so the copies converge",
            ),
            Case::Both => (
                "the resolve left an excluded importer on a second copy of mongoose, which `[tool.pnpm] single-copy` keeps single-copy: ",
                "; drop mongoose from the listing and run without `--fail-on-new-duplicate`, or bring legacy into the run (lift its exclusion) so the copies converge",
            ),
            Case::ListedButRequired => (
                "the resolve added a second copy of mongoose, which `[tool.pnpm] single-copy` keeps single-copy: ",
                "9.8.0 in legacy (excluded), required by legacy-tool@1.0.0; 9.9.3 in app",
            ),
        }
    }
}

/// The way out through the exclusion is promised only when lifting it would leave one copy:
/// not beside a standing split whose other copy a dependent still requires, which gets the
/// ordinary refusal with that requirer named.
#[tokio::test]
async fn a_left_behind_copy_beside_a_standing_split_promises_nothing() -> eyre::Result<()> {
    // A standing split: `legacy-a` at 1.0.0, `legacy-b` and `app` at 2.0.0; `app` moves to
    // 2.5.0 while `bar@1.0.0` keeps requiring 2.0.0.
    {
        let (_dir, root) = tempdir_root()?;
        let lock = workspace(
            &root,
            &[
                Importer {
                    path: "app",
                    name: "app",
                    deps: vec![("stateful", "^2.0.0", "2.0.0"), ("bar", "^1.0.0", "1.0.0")],
                },
                Importer {
                    path: "legacy-a",
                    name: "legacy-a",
                    deps: vec![("stateful", "^1.0.0", "1.0.0")],
                },
                Importer {
                    path: "legacy-b",
                    name: "legacy-b",
                    deps: vec![("stateful", "^2.0.0", "2.0.0")],
                },
            ],
        )?;
        std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
        let mut settled = moved(
            &lock,
            "app",
            "stateful",
            ("^2.0.0", "2.0.0"),
            ("^2.0.0", "2.5.0"),
        );
        settled.push_str(&package_entry("stateful", "2.0.0"));
        settled.push_str(indoc! {"

            snapshots:

              bar@1.0.0:
                dependencies:
                  stateful: 2.0.0
        "});
        std::fs::write(root.join("settled.yaml"), settled)?;
        let script = fake_pnpm(
            &root,
            indoc! {r#"
                  *"update "*)
                    cp settled.yaml pnpm-lock.yaml; exit 0 ;;
            "#},
        )?;
        let tool = tool_with(&script)?;
        let plan = Plan {
            changes: vec![change("stateful", "2.0.0", "2.5.0", &[("app", "app")])],
            excluded_members: vec![
                member("legacy-a", "legacy-a"),
                member("legacy-b", "legacy-b"),
            ],
            single_copy: SingleCopyPolicy {
                names: ["stateful".to_string()].into_iter().collect(),
                every_name: false,
            },
            ..Plan::default()
        };

        let outcome = apply(&tool, &project(&root), plan).await;

        let Err(CoreError::UnacceptableResolve(detail)) = outcome else {
            panic!("a third copy beside a standing split is refused: {outcome:?}");
        };
        assert!(
            detail.starts_with(
                "the resolve added another copy of stateful, which `[tool.pnpm] single-copy` keeps single-copy: "
            ),
            "{detail}"
        );
        // The required copy and the left-behind one are both named; nothing is promised.
        assert!(
            detail.ends_with(
                "1.0.0 in legacy-a (excluded); 2.0.0 in legacy-b (excluded), required by bar@1.0.0; 2.5.0 in app"
            ) && !detail.contains("lift its exclusion"),
            "{detail}"
        );
    }
    Ok(())
}

/// Two included importers landing on two different new versions beside a left-behind excluded
/// copy would still be at two copies with the exclusion lifted, so nothing is promised: the
/// ordinary refusal names both new copies and the left-behind one.
#[tokio::test]
async fn two_included_importers_on_different_new_copies_promise_nothing() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "app",
                name: "app",
                deps: vec![("stateful", "^2.0.0", "2.0.0")],
            },
            Importer {
                path: "web",
                name: "web",
                deps: vec![("stateful", "^2.0.0", "2.0.0")],
            },
            Importer {
                path: "legacy",
                name: "legacy",
                deps: vec![("stateful", "^1.0.0", "1.0.0")],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    // `app` lands on the planned 2.5.0; pnpm re-resolves `web` to 2.7.0 within its range.
    let moved_app = moved(
        &lock,
        "app",
        "stateful",
        ("^2.0.0", "2.0.0"),
        ("^2.0.0", "2.5.0"),
    );
    let settled = moved(
        &moved_app,
        "web",
        "stateful",
        ("^2.0.0", "2.0.0"),
        ("^2.0.0", "2.7.0"),
    );
    std::fs::write(root.join("settled.yaml"), settled)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"update "*)
                cp settled.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change("stateful", "2.0.0", "2.5.0", &[("app", "app")])],
        excluded_members: vec![member("legacy", "legacy")],
        single_copy: SingleCopyPolicy {
            names: ["stateful".to_string()].into_iter().collect(),
            every_name: false,
        },
        ..Plan::default()
    };

    let outcome = apply(&tool, &project(&root), plan).await;

    let Err(CoreError::UnacceptableResolve(detail)) = outcome else {
        panic!("a third copy beside a standing split is refused: {outcome:?}");
    };
    assert!(
        detail.starts_with(
            "the resolve added another copy of stateful, which `[tool.pnpm] single-copy` keeps single-copy: "
        ),
        "{detail}"
    );
    assert!(
        detail.ends_with("1.0.0 in legacy (excluded); 2.5.0 in app; 2.7.0 in web")
            && !detail.contains("lift its exclusion"),
        "{detail}"
    );
    Ok(())
}

/// An excluded importer that re-resolved onto the new copy within its range is not "left
/// behind": only the excluded `legacy` declares `stateful`, upgrading `bar` in `app` lets
/// pnpm move `legacy`'s copy from 1.0.0 to 1.1.0 (an accepted excluded move) while
/// `bar@1.1.0` keeps requiring 1.0.0, so the refusal attributes both copies and promises
/// nothing about the exclusion.
#[tokio::test]
async fn an_excluded_importer_on_the_new_copy_is_not_left_behind() -> eyre::Result<()> {
    {
        let (_dir, root) = tempdir_root()?;
        let lock = workspace(
            &root,
            &[
                Importer {
                    path: "app",
                    name: "app",
                    deps: vec![("bar", "^1.0.0", "1.0.0")],
                },
                Importer {
                    path: "legacy",
                    name: "legacy",
                    deps: vec![("stateful", "^1.0.0", "1.0.0")],
                },
            ],
        )?;
        std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
        let moved_bar = moved(
            &lock,
            "app",
            "bar",
            ("^1.0.0", "1.0.0"),
            ("^1.0.0", "1.1.0"),
        );
        let mut settled = moved(
            &moved_bar,
            "legacy",
            "stateful",
            ("^1.0.0", "1.0.0"),
            ("^1.0.0", "1.1.0"),
        );
        settled.push_str(&package_entry("stateful", "1.0.0"));
        settled.push_str(indoc! {"

            snapshots:

              bar@1.1.0:
                dependencies:
                  stateful: 1.0.0
        "});
        std::fs::write(root.join("settled.yaml"), settled)?;
        let script = fake_pnpm(
            &root,
            indoc! {r#"
                  *"update "*)
                    cp settled.yaml pnpm-lock.yaml; exit 0 ;;
            "#},
        )?;
        let tool = tool_with(&script)?;
        let plan = Plan {
            changes: vec![change("bar", "1.0.0", "1.1.0", &[("app", "app")])],
            excluded_members: vec![member("legacy", "legacy")],
            single_copy: SingleCopyPolicy {
                names: ["stateful".to_string()].into_iter().collect(),
                every_name: false,
            },
            ..Plan::default()
        };

        let outcome = apply(&tool, &project(&root), plan).await;

        let Err(CoreError::UnacceptableResolve(detail)) = outcome else {
            panic!("a gated name at two copies is refused: {outcome:?}");
        };
        assert!(
            detail.starts_with(
                "the resolve added a second copy of stateful, which `[tool.pnpm] single-copy` keeps single-copy: "
            ),
            "{detail}"
        );
        assert!(
            detail.ends_with("1.0.0 required by bar@1.1.0; 1.1.0 in legacy (excluded)")
                && !detail.contains("lift its exclusion"),
            "{detail}"
        );
    }
    Ok(())
}

/// A line declared through a `catalog:` specifier is held with the catalog row even when a
/// sibling line declares the name with a plain range: the sibling still lands within its range,
/// and the catalog line is never pinned or reported as a resolver conflict.
#[tokio::test]
async fn a_catalog_line_is_held_while_the_plain_range_line_lands() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "apps/a",
                name: "a",
                deps: vec![("react", "catalog:", "18.2.0")],
            },
            Importer {
                path: "apps/b",
                name: "b",
                deps: vec![("react", "^18.0.0", "18.3.1")],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    let landed = moved(
        &lock,
        "apps/b",
        "react",
        ("^18.0.0", "18.3.1"),
        ("^18.0.0", "18.3.2"),
    );
    std::fs::write(root.join("landed.yaml"), landed)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"--filter ./apps/b --fail-if-no-match update react@18.3.2"*)
                cp landed.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![
            change("react", "18.2.0", "18.3.2", &[("a", "apps/a")]),
            change("react", "18.3.1", "18.3.2", &[("b", "apps/b")]),
        ],
        ..Plan::default()
    };

    let mut plan = plan;
    let held = tool
        .static_holds(&project(&root), &mut plan.changes, &[])
        .await?;
    let report = apply(&tool, &project(&root), plan).await?;

    let [applied] = report.applied.as_slice() else {
        panic!("{:?}", report.applied);
    };
    assert_eq!(applied.from.as_str(), "18.3.1");
    let [held] = held.as_slice() else {
        panic!("{held:?}");
    };
    assert_eq!(held.change.from.as_str(), "18.2.0");
    assert_eq!(held.reason, SkipReason::NotEligible);
    assert!(
        held.detail
            .as_deref()
            .is_some_and(|detail| detail.contains("catalog-managed")),
        "{:?}",
        held.detail
    );
    assert_eq!(legs(&root).len(), 1, "the catalog line never reaches pnpm");
    Ok(())
}

/// An `npm:` alias in an excluded importer is compared under its own declared name, so its
/// re-resolution is seen like any other entry: its specifier is no range cooldown can judge,
/// which proves nothing, so the move is reported as re-resolved rather than refused as drift.
#[tokio::test]
async fn an_alias_in_an_excluded_importer_is_reported_when_it_moves() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let alias = ("npm:lodash@^4.17.0", "lodash@4.17.21");
    // pnpm keys the alias's package by the real name; the fixture helper keys it by the
    // declared name, so the package keys are corrected on both locks.
    let real_keys = |lock: String| {
        lock.replace("my-lodash@lodash@4.17.21:", "lodash@4.17.21:")
            .replace("my-lodash@lodash@4.17.22:", "lodash@4.17.22:")
    };
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "app",
                name: "app",
                deps: vec![("bar", "^1.0.0", "1.0.0")],
            },
            Importer {
                path: "legacy",
                name: "legacy",
                deps: vec![("my-lodash", alias.0, alias.1)],
            },
        ],
    )?;
    let settled = moved(
        &lock,
        "app",
        "bar",
        ("^1.0.0", "1.0.0"),
        ("^1.0.0", "1.1.0"),
    );
    let settled = moved(
        &settled,
        "legacy",
        "my-lodash",
        alias,
        ("npm:lodash@^4.17.0", "lodash@4.17.22"),
    );
    std::fs::write(root.join("pnpm-lock.yaml"), real_keys(lock))?;
    std::fs::write(root.join("settled.yaml"), real_keys(settled))?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"update "*)
                cp settled.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change("bar", "1.0.0", "1.1.0", &[("app", "app")])],
        excluded_members: vec![member("legacy", "legacy")],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    // The real package's move also surfaces as a collateral row under its own name, so the
    // report shows both the package that moved and the excluded declaration that carried it.
    assert_eq!(applied_names(&report), vec!["bar", "lodash"]);
    assert!(
        report
            .applied
            .iter()
            .any(|change| change.package.name == "lodash" && !change.direct),
        "{:?}",
        report.applied
    );
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    let [warning] = report.warnings.as_slice() else {
        panic!("the alias move is reported once: {:?}", report.warnings);
    };
    assert_eq!(warning.package.as_deref(), Some("my-lodash"));
    assert!(
        warning
            .message
            .contains("my-lodash in legacy (lodash@4.17.21 → lodash@4.17.22)"),
        "{}",
        warning.message
    );
    Ok(())
}

/// The manifest facts of a row follow its managed members once the excluded ones are dropped:
/// an excluded importer's plain range no longer cancels a managed exact pin, and its explicit
/// upper bound no longer holds a managed range that admits the target.
#[tokio::test]
async fn excluded_importers_neither_pin_nor_bound_managed_rows() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    workspace(
        &root,
        &[
            Importer {
                path: "app",
                name: "app",
                deps: vec![("mongoose", "9.8.0", "9.8.0"), ("vite", "^6.0.0", "6.4.3")],
            },
            Importer {
                path: "legacy",
                name: "legacy",
                deps: vec![("mongoose", "^9.8.0", "9.8.0"), ("vite", "<6.5.0", "6.4.3")],
            },
        ],
    )
    .and_then(|lock| Ok(std::fs::write(root.join("pnpm-lock.yaml"), lock)?))?;
    let script = fake_pnpm(&root, "")?;
    let tool = tool_with(&script)?;
    let project = project(&root);
    let mut deps = tool.dependencies(&project, DepScope::Graph).await?;
    let row = |deps: &[Dependency], name: &str| {
        deps.iter()
            .find(|dep| dep.package.name == name)
            .map(|dep| (dep.pinned, dep.declared_bound.clone()))
            .expect("declared row")
    };
    // Read raw, the excluded importer's declarations still count.
    assert_eq!(row(&deps, "mongoose"), (false, None));
    assert_eq!(row(&deps, "vite"), (false, Some("<6.5.0".to_string())));

    for dep in &mut deps {
        dep.members.retain(|member| member.path != "legacy");
    }
    tool.rescope_members(&project, &mut deps, &[member("legacy", "legacy")])
        .await?;

    assert_eq!(row(&deps, "mongoose"), (true, None));
    assert_eq!(row(&deps, "vite"), (false, None));
    Ok(())
}

/// A settlement that re-declares an excluded importer's dependency — its `specifier:` changes,
/// which pnpm never does on its own — is refused: that is a stale excluded importer refreshed or
/// an override that reached it, not a unification within the declared range.
/// The importer that merely stayed in place is not named.
#[tokio::test]
async fn a_settlement_that_re_declares_an_excluded_importer_is_refused() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let foo = ("^1.0.0", "1.0.0");
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "app",
                name: "app",
                deps: vec![("bar", "^1.0.0", "1.0.0"), ("foo", foo.0, foo.1)],
            },
            Importer {
                path: "legacy-a",
                name: "legacy-a",
                deps: vec![("foo", foo.0, foo.1)],
            },
            Importer {
                path: "legacy-b",
                name: "legacy-b",
                deps: vec![("foo", foo.0, foo.1)],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    // The planned `bar` pin lands, and the settlement re-declares `foo` in the excluded
    // `legacy-a` (a new specifier, as a refreshed stale importer would show) while `legacy-b`
    // stays.
    let settled = moved(
        &lock,
        "app",
        "bar",
        ("^1.0.0", "1.0.0"),
        ("^1.0.0", "1.1.0"),
    );
    let settled = moved(&settled, "legacy-a", "foo", foo, ("^2.0.0", "2.0.0"));
    std::fs::write(root.join("settled.yaml"), settled)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"update "*)
                cp settled.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change("bar", "1.0.0", "1.1.0", &[("app", "app")])],
        excluded_members: vec![
            member("legacy-a", "legacy-a"),
            member("legacy-b", "legacy-b"),
        ],
        ..Plan::default()
    };

    let error = apply(&tool, &project(&root), plan)
        .await
        .expect_err("a re-declared excluded importer must not be committed");

    let CoreError::UnacceptableResolve(detail) = error else {
        panic!("{error:?}");
    };
    assert!(
        detail.contains("foo in legacy-a (declared ^1.0.0 → ^2.0.0, 1.0.0 → 2.0.0)"),
        "the drift is named by importer: {detail}"
    );
    assert!(!detail.contains("legacy-b"), "{detail}");
    Ok(())
}

/// Two lines of one name converging on one target under `--rewrite`: rolling back the line
/// whose pin landed in only some of its importers must not hide the applied row of the sibling
/// line that landed everywhere, and pnpm gets the shared pin once.
#[tokio::test]
async fn a_rolled_back_line_does_not_hide_its_sibling_on_the_same_target() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "apps/a",
                name: "a",
                deps: vec![("foo", "^1.0.0", "1.0.0")],
            },
            Importer {
                path: "apps/b",
                name: "b",
                deps: vec![("foo", "^2.0.0", "2.0.0")],
            },
            Importer {
                path: "apps/c",
                name: "c",
                deps: vec![("foo", "^2.0.0", "2.0.0")],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    // The joint pin lands `a` and `b` but leaves `c`; the retry without the `b`/`c` line lands
    // `a` alone.
    let a_only = moved(
        &lock,
        "apps/a",
        "foo",
        ("^1.0.0", "1.0.0"),
        ("^3.0.0", "3.0.0"),
    );
    let a_and_b = moved(
        &a_only,
        "apps/b",
        "foo",
        ("^2.0.0", "2.0.0"),
        ("^3.0.0", "3.0.0"),
    );
    std::fs::write(root.join("a-and-b.yaml"), a_and_b)?;
    std::fs::write(root.join("a-only.yaml"), a_only)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"--filter ./apps/a --filter ./apps/b --filter ./apps/c --fail-if-no-match update foo@3.0.0 --lockfile-only"*)
                cp a-and-b.yaml pnpm-lock.yaml; exit 0 ;;
              *"--filter ./apps/a --fail-if-no-match update foo@3.0.0 --lockfile-only"*)
                cp a-only.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![
            change("foo", "1.0.0", "3.0.0", &[("a", "apps/a")]),
            change("foo", "2.0.0", "3.0.0", &[("b", "apps/b"), ("c", "apps/c")]),
        ],
        rewrite: RewriteMode::Always,
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    // The `a` line landed and keeps its row; the `b`/`c` line was rolled back with its own row.
    let [applied] = report.applied.as_slice() else {
        panic!("{:?}", report.applied);
    };
    assert_eq!(applied.from.as_str(), "1.0.0");
    let [skip] = report.skipped.as_slice() else {
        panic!("{:?}", report.skipped);
    };
    assert_eq!(skip.change.from.as_str(), "2.0.0");
    assert_eq!(skip.reason, SkipReason::ResolverConflict);
    assert!(
        skip.detail
            .as_deref()
            .is_some_and(|detail| detail.contains("left c at 2.0.0")),
        "{:?}",
        skip.detail
    );
    assert_eq!(legs(&root).len(), 2, "{:?}", legs(&root));
    // The rolled-back line's manifests are restored; the landed line's widen stays.
    assert!(read(&root, "apps/a/package.json")?.contains("^3.0.0"));
    assert!(read(&root, "apps/b/package.json")?.contains("^2.0.0"));
    assert!(read(&root, "apps/c/package.json")?.contains("^2.0.0"));
    assert!(read(&root, "pnpm-lock.yaml")?.contains("foo@2.0.0:"));
    Ok(())
}

/// The exclusion exception is exact: an excluded importer left on the old version is what the
/// run asked for, but an in-scope importer the resolve floated past the pin missed it, so the
/// candidate is rolled back rather than split across two new versions.
#[tokio::test]
async fn an_in_scope_importer_past_the_pin_rolls_back_despite_an_excluded_straggler()
-> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let foo = ("^1.0.0", "1.0.0");
    let lock = workspace(
        &root,
        &[
            Importer {
                path: "app",
                name: "app",
                deps: vec![("foo", foo.0, foo.1)],
            },
            Importer {
                path: "web",
                name: "web",
                deps: vec![("foo", foo.0, foo.1)],
            },
            Importer {
                path: "legacy",
                name: "legacy",
                deps: vec![("foo", foo.0, foo.1)],
            },
        ],
    )?;
    std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
    // `app` lands on the target, `web` floats past it, and the excluded `legacy` stays.
    let split = moved(&lock, "app", "foo", foo, ("^1.0.0", "1.2.0"));
    let split = moved(&split, "web", "foo", foo, ("^1.0.0", "1.5.0"));
    std::fs::write(root.join("split.yaml"), split)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
              *"update "*)
                cp split.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
    )?;
    let tool = tool_with(&script)?;
    let plan = Plan {
        changes: vec![change(
            "foo",
            "1.0.0",
            "1.2.0",
            &[("app", "app"), ("web", "web")],
        )],
        excluded_members: vec![member("legacy", "legacy")],
        ..Plan::default()
    };

    let report = apply(&tool, &project(&root), plan).await?;

    assert!(report.applied.is_empty(), "{report:?}");
    let [held] = report.skipped.as_slice() else {
        panic!("{report:?}");
    };
    assert_eq!(held.reason, SkipReason::ResolverConflict);
    let detail = held.detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains("1 of 2 importers (app)") && detail.contains("web at 1.5.0"),
        "{detail}"
    );
    assert_eq!(
        read(&root, "pnpm-lock.yaml")?,
        lock,
        "the split never lands"
    );
    Ok(())
}

/// pnpm advisory identity: the lock grants only a registry-shaped entry (a tarball, git, or
/// injected-directory resolution is withheld) and only while no readable configuration layer
/// reroutes it; the feed-time query then has to state the public registry — a stated one keeps
/// the identities minus any rerouted scope, an unstated registry or a failing query withholds
/// them all.
#[tokio::test]
async fn pnpm_identity_needs_a_registry_entry_and_a_stated_public_registry() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    std::fs::write(
        root.join("package.json"),
        r#"{ "name": "root", "dependencies": { "lodash": "^4.17.0" } }"#,
    )?;
    std::fs::write(
        root.join("pnpm-lock.yaml"),
        indoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  lodash:
                    specifier: ^4.17.0
                    version: 4.17.21

            packages:

              lodash@4.17.21:
                resolution: {integrity: sha512-a}

              private-api@1.0.0:
                resolution: {integrity: sha512-b, tarball: https://npm.corp.example/private-api/-/private-api-1.0.0.tgz}

              pinned-git@1.2.0:
                resolution: {commit: abc123, repo: https://github.com/user/pinned-git.git, type: git}

              local-shim@file:packages/shim:
                resolution: {directory: packages/shim, type: directory}
        "},
    )?;
    let project = project(&root);
    let graph = tool_with(&root.join("never-run"))?
        .dependencies(&project, DepScope::Graph)
        .await?;
    let identity_of = |name: &str| {
        graph
            .iter()
            .find(|dep| dep.package.name == name)
            .map(|dep| dep.advisory_identity.clone())
    };
    assert_eq!(
        identity_of("private-api"),
        Some(None),
        "a tarball URL is withheld"
    );
    assert_eq!(
        identity_of("pinned-git"),
        Some(None),
        "a git resolution is withheld"
    );
    assert_eq!(
        identity_of("local-shim"),
        None,
        "an injected workspace copy is not a registry dependency at all"
    );
    // The grant direction depends on the host's own npm configuration layers, which can only
    // veto; the hermetic grant chain is pinned in `npmrc`.
    let host_reroutes =
        crate::npmrc::RegistryOverrides::read(&root, Pnpm::NATIVE_MIN_AGE_FILE).reroutes("lodash");
    assert_eq!(
        identity_of("lodash"),
        Some((!host_reroutes).then(|| "lodash".to_string())),
        "a registry-shaped entry is granted unless a configuration layer reroutes it"
    );

    let public = indoc! {r#"
          *"config list --json"*)
            echo '{"registry":"https://registry.npmjs.org/","user-agent":"pnpm/10"}'; exit 0 ;;
    "#};
    assert_eq!(
        confirmed_identities(&root, &project, public).await?,
        vec![Some("lodash".to_string()), Some("@corp/api".to_string())],
        "a stated public registry completes the proof for every scope"
    );
    let scoped = indoc! {r#"
          *"config list --json"*)
            echo '{"registry":"https://registry.npmjs.org/","@corp:registry":"https://npm.corp.example/"}'; exit 0 ;;
    "#};
    assert_eq!(
        confirmed_identities(&root, &project, scoped).await?,
        vec![Some("lodash".to_string()), None],
        "a scope override withholds only its scope"
    );
    let unstated = indoc! {r#"
          *"config list --json"*)
            echo '{"user-agent":"pnpm/10"}'; exit 0 ;;
    "#};
    assert_eq!(
        confirmed_identities(&root, &project, unstated).await?,
        vec![None, None],
        "no stated registry, no proof — never the default by assumption"
    );
    let failing = indoc! {r#"
          *"config list --json"*)
            exit 1 ;;
    "#};
    assert_eq!(
        confirmed_identities(&root, &project, failing).await?,
        vec![None, None],
        "a failing query withholds everything"
    );
    Ok(())
}

/// A dependency as `dependencies()` would grant it — identity present, everything else minimal
/// — the confirmation hook's input.
fn granted(name: &str) -> Dependency {
    Dependency {
        package: PackageId::new(Pnpm::ID, name.to_string(), Some(NPM.to_string())),
        advisory_identity: Some(name.to_string()),
        current: Version::new("1.0.0".to_string()),
        current_quality: ReleaseQuality::Stable,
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

/// The identities of a granted `lodash` and `@corp/api` after confirmation against a scripted
/// `pnpm config list --json` whose `case` arm is `body`.
async fn confirmed_identities(
    root: &Utf8Path,
    project: &Project,
    body: &str,
) -> eyre::Result<Vec<Option<String>>> {
    let script = fake_pnpm(root, body)?;
    let tool = tool_with(&script)?;
    let mut deps = vec![granted("lodash"), granted("@corp/api")];
    tool.confirm_advisory_identities(project, &mut deps).await;
    Ok(deps.into_iter().map(|dep| dep.advisory_identity).collect())
}

#[tokio::test]
async fn project_holds_leave_no_request_and_name_the_entry() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    // A reduced pnpm 10.34.9 lock, with the packages renamed. The lock records
    // the manifest override despite the conflicting workspace setting.
    let lock = indoc! {"
        lockfileVersion: '9.0'
        catalogs:
          sea:
            tide: {specifier: ~8.4.38, version: 8.4.49}
        overrides:
          pebble: 1.0.0
        patchedDependencies:
          shell@6.3.0: {path: fix.patch, hash: abc}
        importers:
          .:
            dependencies:
              shell: {specifier: ^6, version: 6.3.0(patch_hash=abc)}
              bank: {specifier: ^1, version: 1.0.0}
              tide: {specifier: 'catalog:sea', version: 8.4.49}
        packages:
          shell@6.3.0: {}
          pebble@1.0.0: {}
          bank@1.0.0: {}
          tide@8.4.49: {}
        snapshots:
          bank@1.0.0:
            dependencies:
              pebble: 1.0.0
          pebble@1.0.0: {}
    "};
    std::fs::write(root.join("pnpm-lock.yaml"), lock)?;
    std::fs::write(
        root.join("pnpm-workspace.yaml"),
        indoc! {"
        overrides:
          pebble: 1.1.1
        catalogs:
          sea:
            tide: ~8.4.38
        patchedDependencies:
          shell@6.3.0: fix.patch
    "},
    )?;
    std::fs::write(
        root.join("package.json"),
        indoc! {r#"
        {"name":"pond","dependencies":{"bank":"^1","shell":"^6","tide":"catalog:sea"},
         "pnpm":{"overrides":{"pebble":"1.0.0"}}}
    "#},
    )?;
    let tool = tool_with(&fake_pnpm(
        &root,
        indoc! {r#"
        'config list --json')
            echo '{"overrides":{"pebble":"1.1.1"},"patched-dependencies":false,"trustLockfile":"unknown"}'; exit 0 ;;
    "#},
    )?)?;
    let mut changes = vec![
        transitive("pebble", "1.0.0", "1.1.0"),
        change("shell", "6.3.0", "7.0.0", &[("pond", ".")]),
        change("tide", "8.4.49", "8.5.35", &[("pond", ".")]),
    ];
    let held = tool
        .static_holds(&project(&root), &mut changes, &[])
        .await?;
    assert_eq!(changes, [] as [Change; 0]);
    assert_eq!(held.len(), 3);
    for (hold, (file, entry)) in held.iter().zip([
        ("package.json", "pnpm.overrides[pebble]"),
        ("pnpm-workspace.yaml", "patchedDependencies[shell@6.3.0]"),
        ("pnpm-workspace.yaml", "catalogs.sea.tide"),
    ]) {
        assert_eq!(hold.reason, SkipReason::NotEligible);
        let detail = hold.detail.as_deref().unwrap_or_default();
        assert!(detail.contains(file) && detail.contains(entry), "{detail}");
    }
    assert_eq!(legs(&root), [] as [String; 0]);
    std::fs::write(
        root.join("package.json"),
        r#"{"pnpm":{"allowNonAppliedPatches":true}}"#,
    )?;
    let mut changes = vec![held[1].change.clone()];
    assert!(
        tool.static_holds(&project(&root), &mut changes, &[])
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn only_a_refusing_catalog_blocks_a_mixed_copy() -> eyre::Result<()> {
    for (range, excluded, blocked) in [
        ("^1", None, false),
        ("~1.0", None, true),
        ("~1.0", Some("garden"), false),
        ("^1", Some("yard"), true),
    ] {
        let (_dir, root) = tempdir_root()?;
        let lock = workspace(
            &root,
            &[
                Importer {
                    path: "garden",
                    name: "garden",
                    deps: vec![("bud", "catalog:", "1.0.0")],
                },
                Importer {
                    path: "yard",
                    name: "yard",
                    deps: vec![("bud", "^1", "1.0.0")],
                },
            ],
        )?;
        let header = formatdoc! {"
            catalogs:
              default:
                bud: {{specifier: '{range}', version: 1.0.0}}
        "};
        let lock = format!("{header}{lock}");
        std::fs::write(root.join("pnpm-lock.yaml"), &lock)?;
        let key = if excluded.is_some() {
            "catalogs.default.bud"
        } else {
            "catalog.bud"
        };
        let workspace = if excluded.is_some() {
            format!("catalogs: {{default: {{bud: '{range}'}}}}")
        } else {
            format!("catalog: {{bud: '{range}'}}")
        };
        std::fs::write(root.join("pnpm-workspace.yaml"), workspace)?;
        let mut candidate = change(
            "bud",
            "1.0.0",
            "1.1.0",
            &[("garden", "garden"), ("yard", "yard")],
        );
        candidate
            .members
            .retain(|member| Some(member.path.as_str()) != excluded);
        let mut plan = Plan {
            changes: vec![candidate],
            excluded_members: excluded
                .into_iter()
                .map(|name| MemberRef {
                    name: name.into(),
                    path: name.into(),
                })
                .collect(),
            ..Plan::default()
        };
        let tool = tool_with(&fake_pnpm(
            &root,
            indoc! {r#"
            *"update bud@1.1.0"*) cp landed.yaml pnpm-lock.yaml; exit 0 ;;
        "#},
        )?)?;
        let held = tool
            .static_holds(&project(&root), &mut plan.changes, &plan.excluded_members)
            .await?;
        if blocked {
            assert_eq!(held.len(), 1);
            let reason = if excluded.is_some() {
                SkipReason::NotEligible
            } else {
                SkipReason::DeclaredBoundHeld
            };
            assert_eq!(held[0].reason, reason);
            assert!(
                held[0]
                    .detail
                    .as_deref()
                    .is_some_and(|text| text.contains(key)),
                "{held:?}"
            );
            assert_eq!(plan.changes, [] as [Change; 0]);
        } else {
            assert_eq!(held.len(), 0, "{held:?}");
            if excluded.is_none() {
                let landed = lock.replace("1.0.0", "1.1.0");
                std::fs::write(root.join("landed.yaml"), landed)?;
                let report = apply(&tool, &project(&root), plan).await?;
                assert_eq!(applied_names(&report), ["bud"], "{report:?}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn every_consumer_must_be_pinned_and_a_patch_must_lose_its_last_user() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let lock = indoc! {"
        lockfileVersion: '9.0'
        importers:
          .:
            dependencies:
              stone: {specifier: ^1, version: 1.0.0}
              brook: {specifier: ^2, version: 2.0.0}
        packages:
          stone@1.0.0: {}
          brook@2.0.0: {}
          lake@1.0.0: {}
        snapshots:
          brook@2.0.0:
            dependencies:
              stone: 1.0.0
              lake: 1.0.0
    "};
    let patch = "patchedDependencies: {stone@1.0.0: abc, lake@1.0.0: def}";
    let tool = tool_with(&fake_pnpm(
        &root,
        r#"'config list --json') echo '{"allow-unused-patches":true}'; exit 0 ;;"#,
    )?)?;
    for (overrides, held) in [
        ("lake: 1.0.0, brook>lake: ^1.0.0, brook>stone: 1.0.0", false),
        ("brook@^1>lake: 1.0.0", false),
        ("brook@^2>lake: 1.0.0", true),
    ] {
        let config = formatdoc! {"
            overrides: {{{overrides}}}
            {patch}
        "};
        std::fs::write(root.join("pnpm-workspace.yaml"), &config)?;
        std::fs::write(root.join("pnpm-lock.yaml"), format!("{config}{lock}"))?;
        let mut changes = vec![
            change("stone", "1.0.0", "1.1.0", &[("app", ".")]),
            transitive("lake", "1.0.0", "1.1.0"),
        ];
        let skipped = tool
            .static_holds(&project(&root), &mut changes, &[])
            .await?;
        assert_eq!(skipped.len(), usize::from(held), "{skipped:?}");
        if held {
            assert!(
                skipped[0]
                    .detail
                    .as_deref()
                    .is_some_and(|text| text.contains("brook@^2>lake"))
            );
        }
    }
    let tool = tool_with(&fake_pnpm(&root, "")?)?;
    let mut changes = vec![change("stone", "1.0.0", "1.1.0", &[("app", ".")])];
    let skipped = tool
        .static_holds(&project(&root), &mut changes, &[])
        .await?;
    assert_eq!(skipped.len(), 0, "{skipped:?}");
    Ok(())
}

/// Writes a lock with `overrides` in which the importer declares `stone` and `brook`, and `brook`
/// requires `lake` through `edge`.
fn write_overridden_lock(root: &Utf8Path, overrides: &str, edge: &str) -> eyre::Result<()> {
    let lock = formatdoc! {"
        lockfileVersion: '9.0'
        overrides: {{{overrides}}}
        importers:
          .:
            dependencies:
              stone: {{specifier: ^1, version: 1.0.0}}
              brook: {{specifier: ^2, version: 2.0.0}}
        packages:
          stone@1.0.0: {{}}
          brook@2.0.0: {{}}
          lake@1.0.0: {{}}
        snapshots:
          stone@1.0.0: {{}}
          brook@2.0.0:
            dependencies:
              {edge}
          lake@1.0.0: {{}}
    "};
    Ok(std::fs::write(root.join("pnpm-lock.yaml"), lock)?)
}

/// The override for a package alone holds the target that its range excludes and names itself,
/// with a reason that lets the run try the release on the current line, which stays in the plan.
#[tokio::test]
async fn an_override_range_holds_the_target_it_excludes_and_names_its_entry() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    std::fs::write(
        root.join("pnpm-workspace.yaml"),
        "overrides: {stone: ^1.0.0}",
    )?;
    write_overridden_lock(&root, "stone: ^1.0.0", "lake: 1.0.0")?;
    let tool = tool_with(&fake_pnpm(&root, "")?)?;
    // A run asks about a target and its alternative on the current line together.
    let current_line = change("stone", "1.0.0", "1.1.0", &[("app", ".")]);
    let mut changes = vec![
        change("stone", "1.0.0", "2.0.0", &[("app", ".")]),
        current_line.clone(),
    ];
    let skipped = tool
        .static_holds(&project(&root), &mut changes, &[])
        .await?;
    assert_eq!(changes, [current_line]);
    let [hold] = skipped.as_slice() else {
        eyre::bail!("{skipped:?}");
    };
    assert_eq!(hold.change.to, Version::new("2.0.0"));
    assert_eq!(hold.reason, SkipReason::DeclaredBoundHeld);
    assert_eq!(
        hold.detail.as_deref(),
        Some("pnpm-workspace.yaml overrides[stone] excludes stone@2.0.0")
    );
    Ok(())
}

/// An override that pins a package to its locked version keeps its reason and its text, also
/// beside an override in another file that the lock has not recorded.
#[tokio::test]
async fn an_exact_override_stays_not_eligible_beside_an_entry_the_lock_lacks() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    std::fs::write(
        root.join("pnpm-workspace.yaml"),
        "overrides: {stone: 1.0.0}",
    )?;
    std::fs::write(
        root.join("package.json"),
        r#"{"name": "app", "pnpm": {"overrides": {"reed": "1.0.0"}}}"#,
    )?;
    write_overridden_lock(&root, "stone: 1.0.0", "lake: 1.0.0")?;
    let tool = tool_with(&fake_pnpm(&root, "")?)?;
    let mut changes = vec![change("stone", "1.0.0", "2.0.0", &[("app", ".")])];
    let skipped = tool
        .static_holds(&project(&root), &mut changes, &[])
        .await?;
    assert_eq!(changes, [] as [Change; 0]);
    let [hold] = skipped.as_slice() else {
        eyre::bail!("{skipped:?}");
    };
    assert_eq!(hold.reason, SkipReason::NotEligible);
    assert_eq!(
        hold.detail.as_deref(),
        Some(
            "pnpm-workspace.yaml overrides[stone] pins stone to 1.0.0. Edit the override to move it"
        )
    );
    Ok(())
}

/// An override with a range holds nothing unless it alone decides the next resolve, so pnpm is
/// still asked for every target that it could land.
#[tokio::test]
async fn an_override_range_that_may_not_decide_the_next_resolve_holds_nothing() -> eyre::Result<()>
{
    let (_dir, root) = tempdir_root()?;
    let tool = tool_with(&fake_pnpm(&root, "")?)?;
    let plain = "lake: ^1.0.0";
    let scoped = "brook@2.0.0>lake: ^1.0.0";
    let by_name = "lake: 1.0.0";
    let bare = "{}";
    for (locked, workspace, package, edge, holds) in [
        // The lock and the only list of overrides name `lake` in the one entry.
        (plain, plain, bare, by_name, true),
        // An entry that pnpm has not locked yet takes precedence for `brook`.
        (
            plain,
            "lake: ^1.0.0, brook>lake: ^2.0.0",
            bare,
            by_name,
            false,
        ),
        // A move of `brook` in the same run takes its dependency out of a scoped entry.
        (scoped, scoped, bare, by_name, false),
        // pnpm 10 reads a list of `package.json` in place of the one in `pnpm-workspace.yaml`.
        (
            plain,
            plain,
            r#"{"pnpm": {"overrides": {"reed": "1.0.0"}}}"#,
            by_name,
            false,
        ),
        // pnpm 9 and 10 read `resolutions` as overrides too, and this one asks for another range.
        (
            plain,
            plain,
            r#"{"resolutions": {"lake": "^2.0.0"}}"#,
            by_name,
            false,
        ),
        // pnpm did not take the locked version from the entry.
        ("lake: ^3.0.0", "lake: ^3.0.0", bare, by_name, false),
        // cooldown cannot read a hyphen range, and this one admits the target.
        (
            "lake: ^1.0.0 || 1.5.0 - 2.5.0",
            "lake: ^1.0.0 || 1.5.0 - 2.5.0",
            bare,
            by_name,
            false,
        ),
        // pnpm reads only `<3.0.0` here, since it drops a comparator that has a comma.
        (
            "lake: '>=1.0.0,<=1.5.0 <3.0.0'",
            "lake: '>=1.0.0,<=1.5.0 <3.0.0'",
            bare,
            by_name,
            false,
        ),
        // The entry does not reach a dependent that asks for `lake` under another name.
        (plain, plain, bare, "pool: lake@1.0.0", false),
    ] {
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            format!("overrides: {{{workspace}}}"),
        )?;
        std::fs::write(root.join("package.json"), package)?;
        write_overridden_lock(&root, locked, edge)?;
        let target = transitive("lake", "1.0.0", "2.0.0");
        let mut changes = vec![target.clone()];
        let skipped = tool
            .static_holds(&project(&root), &mut changes, &[])
            .await?;
        let reasons: Vec<_> = skipped.iter().map(|hold| hold.reason).collect();
        let case = format!("{workspace}, {package}, {edge}");
        if holds {
            assert_eq!(reasons, [SkipReason::DeclaredBoundHeld], "{case}");
        } else {
            assert_eq!(reasons, [], "{case}");
            assert_eq!(changes, [target], "{case}");
        }
    }
    Ok(())
}

#[test]
fn a_row_mentions_an_override_that_asks_for_the_old_version() {
    for (key, value, asks) in [
        ("@glen/lake", "1.0.0", true),
        ("@glen/lake@1", "1.0.0", true),
        ("brook>@glen/lake", "1.0.0", true),
        ("@glen/brook@2>@glen/lake@1", "1.0.0", true),
        ("brook@>=2 <3>@glen/lake@>=1", "1.0.0", true),
        ("@glen/lake@1", "^1.0.0", false),
        ("@glen/lake@1", "1.0.1", false),
        ("@glen/lakes@1", "1.0.0", false),
        ("@glen/lake@1>brook", "1.0.0", false),
    ] {
        let lock = format!("lockfileVersion: '9.0'\noverrides: {{'{key}': {value}}}\n");
        let mut rows = [Skipped {
            change: transitive("@glen/lake", "1.0.0", "1.1.0"),
            reason: SkipReason::ResolverConflict,
            offending: None,
            detail: Some("it did not land".to_string()),
        }];
        eligibility::note_overrides(&lock, &mut rows);
        let expected = if asks {
            "it did not land. pnpm-lock.yaml has an override that asks for @glen/lake 1.0.0"
        } else {
            "it did not land"
        };
        assert_eq!(rows[0].detail.as_deref(), Some(expected), "{key}: {value}");
    }
}

#[tokio::test]
async fn one_listing_per_root_and_settings_content_including_native_writes() -> eyre::Result<()> {
    let (_dir, root) = tempdir_root()?;
    let (_, plan) = single_direct_dependency(&root)?;
    let script = fake_pnpm(
        &root,
        indoc! {r#"
        'config list --json')
            if grep -q minimumReleaseAge pnpm-workspace.yaml; then
              echo '{"minimum-release-age":60}'
            else
              echo '{"minimum-release-age":20}'
            fi
            exit 0 ;;
    "#},
    )?;
    let tool = tool_with(&script)?;
    let project = project(&root);
    let mut changes = plan.changes;
    tool.static_holds(&project, &mut changes, &[]).await?;
    tool.joint_update_exclusions(&project, &[]).await?;
    assert_eq!(tool.settings(&root).await?.gate.minutes, Listed::Set(20));
    let calls = || read(&root, ".git/legs.log").map(|log| log.lines().count());
    assert_eq!(calls()?, 1);
    let mut state = gate_state(&project)?;
    let path = Utf8Path::new("pnpm-workspace.yaml");
    state.write_owned(path, b"minimumReleaseAge: 60")?;
    assert_eq!(tool.settings(&root).await?.gate.minutes, Listed::Set(60));
    assert_eq!(calls()?, 2);
    let (_other_dir, other) = tempdir_root()?;
    single_direct_dependency(&other)?;
    assert_eq!(tool.settings(&other).await?.gate.minutes, Listed::Set(20));
    assert_eq!(read(&other, ".git/legs.log")?.lines().count(), 1);
    Ok(())
}
