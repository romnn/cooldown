//! Every lock-changing step is judged by the acceptance rule: a step that moves a directly declared
//! crate outside the plan is refused and rolled back, and a pin that overshoots its own target is
//! re-pinned before it is judged.

use super::*;
use std::os::unix::fs::PermissionsExt as _;

/// The fake `cargo`: every precise pin of `pkg`, and every unlocked resolve of a lock seeded away
/// from the original, lands the target and replaces `declared` 1.0.0 by 0.9.0, the way Cargo
/// floats a dependency of the target.
const SCRIPT: &str = indoc! {r#"
    #!/bin/sh
    set -eu
    printf '%s\n' "$*" >> invocations
    case "$1" in
      metadata)
        if ! cmp -s Cargo.lock original.lock; then cp moved.lock Cargo.lock; fi
        echo '{"packages": [], "workspace_members": [], "workspace_root": "", "resolve": null}'
        exit 0
        ;;
      update)
        cp moved.lock Cargo.lock
        exit 0
        ;;
    esac
    exit 102
"#};

const MANIFEST: &str = indoc! {r#"
    [package]
    name = "app"
    version = "0.1.0"

    [dependencies]
    pkg = "1"
    declared = "1"
"#};

/// A lock of `app` at `pkg` and `dependency` (the crate `pkg` requires), where `app` lists
/// `app_dependencies`.
fn lock(app_dependencies: &str, pkg: &str, dependency: &str) -> String {
    formatdoc! {r#"
        version = 4

        [[package]]
        name = "app"
        version = "0.1.0"
        dependencies = [{app_dependencies}]

        [[package]]
        name = "declared"
        version = "{dependency}"
        source = "registry+https://github.com/rust-lang/crates.io-index"

        [[package]]
        name = "pkg"
        version = "{pkg}"
        source = "registry+https://github.com/rust-lang/crates.io-index"
        dependencies = ["declared"]
    "#}
}

/// `app` declares both crates.
const DECLARING: &str = r#""declared", "pkg""#;

/// `app` declares only `pkg`, so `declared` is a transitive dependency of it.
const TRANSITIVE: &str = r#""pkg""#;

struct DeclaredFixture {
    directory: tempfile::TempDir,
    project: Project,
    tool: CargoTool,
}

impl DeclaredFixture {
    fn new(app_dependencies: &str, target: &str) -> eyre::Result<Self> {
        Self::with_locks(
            &lock(app_dependencies, "1.0.0", "1.0.0"),
            &lock(app_dependencies, target, "0.9.0"),
        )
    }

    /// A fixture starting from the `original` lock, which every pin and every resolve of a seeded
    /// lock replaces by `moved`.
    fn with_locks(original: &str, moved: &str) -> eyre::Result<Self> {
        let directory = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        std::fs::write(root.join("Cargo.toml"), MANIFEST)?;
        std::fs::write(root.join("Cargo.lock"), original)?;
        std::fs::write(root.join("original.lock"), original)?;
        std::fs::write(root.join("moved.lock"), moved)?;
        let fake = root.join("fake-cargo");
        std::fs::write(&fake, SCRIPT)?;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755))?;
        let mut tool = CargoTool::from_http(SharedHttp::new(
            root.join("cache"),
            cooldown_registry::HttpOptions::default(),
        )?);
        tool.cargo = Cargo::with_bin(fake.as_str());
        let project = Project {
            manifest: root.join("Cargo.toml"),
            root,
            kind: CARGO_ID,
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        Ok(Self {
            directory,
            project,
            tool,
        })
    }

    fn plan(change: &Change) -> Plan {
        Plan {
            changes: vec![change.clone()],
            rewrite: RewriteMode::Auto,
            ..Plan::default()
        }
    }

    fn read(&self, relative: &str) -> eyre::Result<String> {
        Ok(std::fs::read_to_string(
            self.directory.path().join(relative),
        )?)
    }

    /// Resolves the plan of `planned` and returns the rejections it recorded.
    async fn resolve(&self, planned: &Change) -> eyre::Result<PinRejections> {
        let plan = DeclaredFixture::plan(planned);
        let journal = self.tool.mutation_journal(&self.project, &plan).await?;
        Ok(self
            .tool
            .whole_graph_resolve(&self.project, &plan, &journal, None)
            .await?)
    }
}

/// The precise pin Cargo completes is still refused when it floats the declared crate: the lock
/// is restored byte for byte, and the candidate is held with the move it would have made.
#[tokio::test]
async fn a_pin_that_moves_a_declared_crate_is_refused_and_held() -> eyre::Result<()> {
    let fixture = DeclaredFixture::new(DECLARING, "1.2.0")?;
    let planned = change("pkg", "1.0.0", "1.2.0", false);
    let plan = DeclaredFixture::plan(&planned);
    let journal = fixture
        .tool
        .mutation_journal(&fixture.project, &plan)
        .await?;

    let rejections = fixture
        .tool
        .whole_graph_resolve(&fixture.project, &plan, &journal, None)
        .await?;

    assert_eq!(
        fixture.read("Cargo.lock")?,
        lock(DECLARING, "1.0.0", "1.0.0")
    );
    let detail = rejections
        .get(&rejection_key(&planned))
        .map(|detail| &detail.text)
        .ok_or_else(|| eyre::eyre!("the refused pin records why: {rejections:?}"))?;
    assert_eq!(
        detail,
        "would move directly declared declared 1.0.0 to 0.9.0"
    );
    let mut report = ApplyReport::default();
    classify_planned_changes(
        &plan,
        &read_lock(&fixture.project)?.crates_io_locked_versions(),
        None,
        &rejections,
        &mut report,
    );
    assert!(report.applied.is_empty(), "{:?}", report.applied);
    let held: Vec<_> = report
        .skipped
        .iter()
        .map(|skipped| (skipped.change.package.name.as_str(), skipped.reason))
        .collect();
    assert_eq!(held, [("pkg", SkipReason::ResolverConflict)]);
    Ok(())
}

/// The same move of a crate the workspace does not declare lands, and the dependency it floats
/// gets no collateral row: its only requirer, the moved crate, changed version, so no requirement
/// continues across the two locks to prove the dependency moved rather than left and arrived.
#[tokio::test]
async fn the_same_move_of_a_transitive_crate_lands_without_an_unproven_collateral_row()
-> eyre::Result<()> {
    let fixture = DeclaredFixture::new(TRANSITIVE, "1.2.0")?;
    let planned = change("pkg", "1.0.0", "1.2.0", false);
    let plan = DeclaredFixture::plan(&planned);
    let journal = fixture
        .tool
        .mutation_journal(&fixture.project, &plan)
        .await?;

    let rejections = fixture
        .tool
        .whole_graph_resolve(&fixture.project, &plan, &journal, None)
        .await?;

    assert!(rejections.is_empty(), "{rejections:?}");
    let image = |lock: Vec<u8>| FileImages::from([(Utf8PathBuf::from("Cargo.lock"), Some(lock))]);
    let before = image(lock(TRANSITIVE, "1.0.0", "1.0.0").into_bytes());
    let after = image(std::fs::read(fixture.project.root.join("Cargo.lock"))?);
    let mut report = ApplyReport {
        applied: vec![planned.clone()],
        ..ApplyReport::default()
    };
    add_collateral_changes(
        &before,
        &after,
        &fixture.project.generated_members,
        &mut report,
    )?;
    assert_eq!(report.applied, [planned]);
    Ok(())
}

/// A joint widen whose resolve moves the declared crate restores the manifest it widened along
/// with the lock, not just the lock bytes.
#[tokio::test]
async fn a_joint_widen_that_moves_a_declared_crate_restores_its_manifest_edit() -> eyre::Result<()>
{
    let fixture = DeclaredFixture::new(DECLARING, "2.0.0")?;
    let planned = change("pkg", "1.0.0", "2.0.0", false);
    let plan = DeclaredFixture::plan(&planned);
    let journal = fixture
        .tool
        .mutation_journal(&fixture.project, &plan)
        .await?;
    let mut owned = journal.state_for(&journal)?;
    let mut stats = WholeGraphStats::default();

    let retained = fixture
        .tool
        .joint_widen_probe(
            WidenProbe {
                project: &fixture.project,
                plan: &plan,
                rewrite: RewriteMode::Auto,
                candidates: &[&planned],
                protected: &[],
                followers: &[],
                journal: &journal,
                observer: None,
            },
            CulpritDrop::First,
            &mut PinRejections::new(),
            &mut stats,
            &mut owned,
        )
        .await?;

    assert!(retained.is_none(), "the violating widen must not be kept");
    let invocations = fixture.read("invocations")?;
    assert!(invocations.starts_with("metadata"), "{invocations}");
    assert_eq!(fixture.read("Cargo.toml")?, MANIFEST);
    assert_eq!(
        fixture.read("Cargo.lock")?,
        lock(DECLARING, "1.0.0", "1.0.0")
    );
    Ok(())
}

/// Without the declared crate's move, the same widen is kept: the refusal above is the rule's.
#[tokio::test]
async fn a_joint_widen_that_keeps_declared_crates_is_retained() -> eyre::Result<()> {
    let fixture = DeclaredFixture::new(TRANSITIVE, "2.0.0")?;
    let planned = change("pkg", "1.0.0", "2.0.0", false);
    let plan = DeclaredFixture::plan(&planned);
    let journal = fixture
        .tool
        .mutation_journal(&fixture.project, &plan)
        .await?;
    let mut owned = journal.state_for(&journal)?;
    let mut stats = WholeGraphStats::default();

    let retained = fixture
        .tool
        .joint_widen_probe(
            WidenProbe {
                project: &fixture.project,
                plan: &plan,
                rewrite: RewriteMode::Auto,
                candidates: &[&planned],
                protected: &[],
                followers: &[],
                journal: &journal,
                observer: None,
            },
            CulpritDrop::First,
            &mut PinRejections::new(),
            &mut stats,
            &mut owned,
        )
        .await?
        .ok_or_else(|| eyre::eyre!("the admissible widen must be kept"))?;

    assert!(retained.reached(&planned));
    assert!(fixture.read("Cargo.toml")?.contains(r#"pkg = "2"#));
    Ok(())
}

/// The fake `cargo` of the overshoot tests: the pin of `pkg` 1.0.0 resolves the widened line
/// freshly to 2.1.0, and the re-pin from there lands the target 2.0.0 unless `refuse` exists.
const OVERSHOOT_SCRIPT: &str = indoc! {r#"
    #!/bin/sh
    set -eu
    printf '%s\n' "$*" >> invocations
    case "$*" in
      *'#pkg@1.0.0 --precise 2.0.0') cp overshot.lock Cargo.lock; exit 0 ;;
      *'#pkg@2.1.0 --precise 2.0.0')
        if [ -f refuse ]; then
          echo 'error: failed to select a version for the requirement `pkg = "^2.1"`' >&2
          exit 101
        fi
        cp landed.lock Cargo.lock
        exit 0
        ;;
    esac
    echo 'error: unexpected invocation' >&2
    exit 101
"#};

impl DeclaredFixture {
    fn overshooting() -> eyre::Result<Self> {
        let fixture = Self::new(DECLARING, "2.0.0")?;
        let root = &fixture.project.root;
        std::fs::write(
            root.join("overshot.lock"),
            lock(DECLARING, "2.1.0", "1.0.0"),
        )?;
        std::fs::write(root.join("landed.lock"), lock(DECLARING, "2.0.0", "1.0.0"))?;
        std::fs::write(root.join("fake-cargo"), OVERSHOOT_SCRIPT)?;
        Ok(fixture)
    }

    async fn pin(&self, planned: &Change) -> eyre::Result<PinRejections> {
        let plan = std::slice::from_ref(planned);
        let journal = self
            .tool
            .mutation_journal(&self.project, &DeclaredFixture::plan(planned))
            .await?;
        let mut owned = journal.state_for(&journal)?;
        let mut rejections = PinRejections::new();
        self.tool
            .pin_individually(
                PinPass {
                    scope: PinScope {
                        project: &self.project,
                        plan: &plan_of(plan),
                        journal: &journal,
                        observer: None,
                    },
                    batch: &[planned],
                },
                &[planned],
                &mut rejections,
                &mut PinBatchStats::default(),
                &mut owned,
            )
            .await?;
        Ok(rejections)
    }
}

/// A pin that leaves its own candidate past the target, as one into a widened major does, is
/// re-pinned to the target in the same step instead of being judged a drift.
#[tokio::test]
async fn a_pin_that_overshoots_its_own_target_is_repinned_to_it() -> eyre::Result<()> {
    let fixture = DeclaredFixture::overshooting()?;
    let planned = change("pkg", "1.0.0", "2.0.0", false);

    let rejections = fixture.pin(&planned).await?;

    assert!(rejections.is_empty(), "{rejections:?}");
    assert_eq!(
        fixture.read("Cargo.lock")?,
        lock(DECLARING, "2.0.0", "1.0.0")
    );
    let invocations = fixture.read("invocations")?;
    assert!(
        invocations.contains("#pkg@2.1.0 --precise 2.0.0"),
        "{invocations}"
    );
    Ok(())
}

/// When Cargo refuses the re-pin, the overshoot is not kept: the lock is restored and the
/// candidate is held with Cargo's refusal.
#[tokio::test]
async fn a_refused_repin_restores_the_lock_the_overshoot_replaced() -> eyre::Result<()> {
    let fixture = DeclaredFixture::overshooting()?;
    std::fs::write(fixture.project.root.join("refuse"), "")?;
    let planned = change("pkg", "1.0.0", "2.0.0", false);

    let rejections = fixture.pin(&planned).await?;

    assert_eq!(
        fixture.read("Cargo.lock")?,
        lock(DECLARING, "1.0.0", "1.0.0")
    );
    let detail = rejections
        .get(&rejection_key(&planned))
        .map(|detail| &detail.text)
        .ok_or_else(|| eyre::eyre!("the refused re-pin records why: {rejections:?}"))?;
    assert!(detail.contains("failed to select a version"), "{detail}");
    Ok(())
}

/// A lock of the crates.io `packages`, given as `(name, version, dependencies)`, beside the local
/// `locals`, given the same way, which carry no source.
fn graph_lock(locals: &[(&str, &str, &[&str])], packages: &[(&str, &str, &[&str])]) -> String {
    let block = |name: &str, version: &str, dependencies: &[&str], source: Option<&str>| {
        let source = source
            .map(|source| format!(r#"source = "{source}""#))
            .unwrap_or_default();
        let entries: Vec<String> = dependencies
            .iter()
            .map(|entry| format!(r#""{entry}""#))
            .collect();
        let entries = entries.join(", ");
        formatdoc! {r#"

            [[package]]
            name = "{name}"
            version = "{version}"
            {source}
            dependencies = [{entries}]
        "#}
    };
    let mut lock = String::from("version = 4\n");
    for (name, version, dependencies) in locals {
        lock.push_str(&block(name, version, dependencies, None));
    }
    for (name, version, dependencies) in packages {
        lock.push_str(&block(
            name,
            version,
            dependencies,
            Some("registry+https://github.com/rust-lang/crates.io-index"),
        ));
    }
    lock
}

/// A plan for one member's line of a crate authorizes only that member's binding: cargo unifying
/// the other member's declared 2.0.0 onto the planned 2.1.0 target, although it shares the
/// target's compatibility line, is refused and the lock restored.
#[tokio::test]
async fn a_planned_line_does_not_move_another_members_declared_major() -> eyre::Result<()> {
    let original = graph_lock(
        &[
            ("a", "0.1.0", &["foo 1.0.0"]),
            ("b", "0.1.0", &["foo 2.0.0"]),
        ],
        &[("foo", "1.0.0", &[]), ("foo", "2.0.0", &[])],
    );
    let unified = graph_lock(
        &[("a", "0.1.0", &["foo"]), ("b", "0.1.0", &["foo"])],
        &[("foo", "2.1.0", &[])],
    );
    let fixture = DeclaredFixture::with_locks(&original, &unified)?;
    let planned = change("foo", "1.0.0", "2.1.0", false);

    let rejections = fixture.resolve(&planned).await?;

    assert_eq!(fixture.read("Cargo.lock")?, original);
    let detail = rejections
        .get(&rejection_key(&planned))
        .map(|detail| &detail.text)
        .ok_or_else(|| eyre::eyre!("the refused pin records why: {rejections:?}"))?;
    assert_eq!(detail, "would move directly declared foo 2.0.0 to 2.1.0");
    Ok(())
}

/// The control: the same plan lands when the other member keeps its own 2.0.0.
#[tokio::test]
async fn a_planned_line_lands_beside_another_members_declared_major() -> eyre::Result<()> {
    let original = graph_lock(
        &[
            ("a", "0.1.0", &["foo 1.0.0"]),
            ("b", "0.1.0", &["foo 2.0.0"]),
        ],
        &[("foo", "1.0.0", &[]), ("foo", "2.0.0", &[])],
    );
    let split = graph_lock(
        &[
            ("a", "0.1.0", &["foo 2.1.0"]),
            ("b", "0.1.0", &["foo 2.0.0"]),
        ],
        &[("foo", "2.0.0", &[]), ("foo", "2.1.0", &[])],
    );
    let fixture = DeclaredFixture::with_locks(&original, &split)?;
    let planned = change("foo", "1.0.0", "2.1.0", false);

    let rejections = fixture.resolve(&planned).await?;

    assert!(rejections.is_empty(), "{rejections:?}");
    assert_eq!(fixture.read("Cargo.lock")?, split);
    Ok(())
}

/// The `app → parent 1 → shim → leaf` graph, where `shim` is a path package (a
/// `[patch.crates-io]` replacement outside the workspace members) whose own declaration binds
/// `leaf`.
fn patched_shim_lock(parent: &str, leaf: &str) -> String {
    graph_lock(
        &[("app", "0.1.0", &["parent"]), ("shim", "0.1.0", &["leaf"])],
        &[("leaf", leaf, &[]), ("parent", parent, &["shim"])],
    )
}

/// Upgrading to a parent that no longer needs the patched `shim` drops it from the lock, and its
/// `leaf` declaration goes with it instead of refusing the cleanup.
#[tokio::test]
async fn an_upgrade_that_drops_a_patched_path_crate_lands() -> eyre::Result<()> {
    let original = patched_shim_lock("1.0.0", "1.0.0");
    let upgraded = format!(
        "{}{}",
        graph_lock(
            &[("app", "0.1.0", &["parent"])],
            &[("parent", "2.0.0", &[])]
        ),
        indoc! {r#"

            [[patch.unused]]
            name = "shim"
            version = "0.1.0"
        "#},
    );
    let fixture = DeclaredFixture::with_locks(&original, &upgraded)?;
    let planned = change("parent", "1.0.0", "2.0.0", false);

    let rejections = fixture.resolve(&planned).await?;

    assert!(rejections.is_empty(), "{rejections:?}");
    assert_eq!(fixture.read("Cargo.lock")?, upgraded);
    Ok(())
}

/// The control: while the parent still reaches `shim`, the path crate's declared `leaf` is
/// protected like a member's, so a pin that moves it is refused and the lock restored.
#[tokio::test]
async fn a_reachable_path_crates_declared_dependency_still_holds() -> eyre::Result<()> {
    let original = patched_shim_lock("1.0.0", "1.0.0");
    let fixture = DeclaredFixture::with_locks(&original, &patched_shim_lock("1.1.0", "1.2.0"))?;
    let planned = change("parent", "1.0.0", "1.1.0", false);

    let rejections = fixture.resolve(&planned).await?;

    assert_eq!(fixture.read("Cargo.lock")?, original);
    let detail = rejections
        .get(&rejection_key(&planned))
        .map(|detail| &detail.text)
        .ok_or_else(|| eyre::eyre!("the refused pin records why: {rejections:?}"))?;
    assert_eq!(detail, "would move directly declared leaf 1.0.0 to 1.2.0");
    Ok(())
}

/// A pin replayed from the outcome Cargo returned before is judged again under the plan of the
/// step that replays it: the same native result is refused while it moves a declared crate the
/// plan leaves alone, and lands once the plan moves that crate there too.
#[tokio::test]
async fn a_replayed_pin_is_judged_against_the_plan_of_its_step() -> eyre::Result<()> {
    let fixture = DeclaredFixture::new(DECLARING, "1.2.0")?;
    fixture
        .tool
        .rejection_memo
        .register_origin(&fixture.project.root, &fixture.project.root)?;
    // Staging registers the canonical directory of its copy, and a temporary directory is a
    // symbolic link on macOS (`/var` is `/private/var`).
    let tree = camino::Utf8PathBuf::from_path_buf(std::fs::canonicalize(&fixture.project.root)?)
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    fixture
        .tool
        .staged_trees
        .register(&fixture.project.root, &tree, true);
    let planned = change("pkg", "1.0.0", "1.2.0", false);
    let collateral = change("declared", "1.0.0", "0.9.0", true);
    let alone = [planned.clone()];
    let together = [planned.clone(), collateral];
    let journal = fixture
        .tool
        .mutation_journal(&fixture.project, &DeclaredFixture::plan(&planned))
        .await?;
    let mut owned = journal.state_for(&journal)?;
    let mut pin = async |plan: &[Change]| {
        fixture
            .tool
            .update_precise(
                PinScope {
                    project: &fixture.project,
                    plan: &plan_of(plan),
                    journal: &journal,
                    observer: None,
                },
                &planned,
                "1.0.0",
                &mut owned,
                &mut MemoStats::default(),
            )
            .await
    };

    // The plan of the pin alone refuses the move of `declared` and restores the lock.
    let refused = pin(&alone).await?;
    assert!(
        matches!(&refused, PrecisePinOutcome::Rejected { detail: Some(detail), .. }
            if detail.text == "would move directly declared declared 1.0.0 to 0.9.0"),
        "{refused:?}"
    );
    assert_eq!(
        fixture.read("Cargo.lock")?,
        lock(DECLARING, "1.0.0", "1.0.0")
    );
    // The pin, and the seed tried in its place.
    assert_eq!(fixture.read("invocations")?.lines().count(), 2);

    // The plan that moves `declared` too keeps the replayed landing, without running Cargo again.
    let landed = pin(&together).await?;
    assert!(matches!(landed, PrecisePinOutcome::Completed), "{landed:?}");
    assert_eq!(
        fixture.read("Cargo.lock")?,
        lock(DECLARING, "1.2.0", "0.9.0")
    );
    assert_eq!(fixture.read("invocations")?.lines().count(), 2);
    Ok(())
}

/// The fake `cargo` of a pin that changes more than a seed: every precise pin lands `moved.lock`,
/// while an unlocked resolve keeps the lock it finds.
/// A `refuse-seed` file makes that resolve fail, and a `seeded.lock` is what it writes instead.
const REBINDING: &str = indoc! {r#"
    #!/bin/sh
    set -eu
    case "$1" in
      update) cp moved.lock Cargo.lock ;;
      metadata)
        if [ -f refuse-seed ]; then
          echo 'error: failed to select a version for `dep`.' >&2
          exit 101
        fi
        if [ -f seeded.lock ]; then cp seeded.lock Cargo.lock; fi
        echo '{"packages": [], "workspace_members": [], "workspace_root": "", "resolve": null}'
        ;;
    esac
"#};

/// A pin of `pkg` that rebinds `wide` from one locked line of `dep` to the other gives way to a seed,
/// which changes `pkg` alone.
/// Where Cargo refuses the seed, the pin is judged as it landed: a member that lost its binding
/// refuses it, while the rebind of a registry crate is left for the edge policy.
#[tokio::test]
async fn a_pin_that_rebinds_another_crate_gives_way_to_a_seed() -> eyre::Result<()> {
    let lock = |source: &str, pkg: &str, dep: &str| {
        formatdoc! {r#"
            version = 4

            [[package]]
            name = "app"
            version = "0.1.0"
            dependencies = ["pkg", "narrow", "wide"]

            [[package]]
            name = "dep"
            version = "0.30.1"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "dep"
            version = "0.32.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "narrow"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"
            dependencies = ["dep 0.30.1"]

            [[package]]
            name = "pkg"
            version = "{pkg}"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "wide"
            version = "1.0.0"
            {source}dependencies = ["dep {dep}"]
        "#}
    };
    let member = "";
    let registry = "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
    let planned = change("pkg", "1.0.0", "1.1.0", true);
    for (source, refuse_seed, expected) in [
        (member, false, Some("0.32.0")),
        (registry, false, Some("0.32.0")),
        (member, true, None),
        (registry, true, Some("0.30.1")),
    ] {
        let original = lock(source, "1.0.0", "0.32.0");
        let fixture = DeclaredFixture::with_locks(&original, &lock(source, "1.1.0", "0.30.1"))?;
        let root = &fixture.project.root;
        std::fs::write(root.join("fake-cargo"), REBINDING)?;
        if refuse_seed {
            std::fs::write(root.join("refuse-seed"), "")?;
        }
        let journal = fixture
            .tool
            .mutation_journal(&fixture.project, &DeclaredFixture::plan(&planned))
            .await?;
        let mut rejections = PinRejections::new();
        fixture
            .tool
            .pin_batch(
                &fixture.project,
                std::slice::from_ref(&planned),
                &journal,
                None,
                &mut rejections,
            )
            .await?;

        let landed = expected.map_or(original, |dep| lock(source, "1.1.0", dep));
        assert_eq!(fixture.read("Cargo.lock")?, landed, "{source:?}");
        let details: Vec<_> = rejections.values().map(|detail| &detail.text).collect();
        if expected.is_none() {
            assert_eq!(
                details,
                ["would move directly declared dep 0.32.0 to 0.30.1"]
            );
        } else {
            assert!(details.is_empty(), "{details:?}");
        }
    }
    Ok(())
}

/// A lock of `app` with `pkg` and the registry crate `wide`, which binds `dep` at `wide_binds`,
/// beside every one of the `copies` of `dep`.
fn copies_lock(pkg: &str, wide_binds: &str, copies: &[&str]) -> String {
    let copies: String = copies
        .iter()
        .map(|version| {
            formatdoc! {r#"
                [[package]]
                name = "dep"
                version = "{version}"
                source = "registry+https://github.com/rust-lang/crates.io-index"

            "#}
        })
        .collect();
    formatdoc! {r#"
        version = 4

        [[package]]
        name = "app"
        version = "0.1.0"
        dependencies = ["pkg", "wide"]

        {copies}[[package]]
        name = "pkg"
        version = "{pkg}"
        source = "registry+https://github.com/rust-lang/crates.io-index"

        [[package]]
        name = "wide"
        version = "1.0.0"
        source = "registry+https://github.com/rust-lang/crates.io-index"
        dependencies = ["dep {wide_binds}"]
    "#}
}

/// The lock that a step leaves which pins `planned`, where the pin writes `pinned` and the seed
/// `seeded`.
/// The apply started from `accepted`, and its earlier steps left `step_start`.
async fn lock_after_step(
    accepted: &str,
    step_start: &str,
    planned: &Change,
    pinned: &str,
    seeded: &str,
    fail_on_new_duplicate: bool,
) -> eyre::Result<String> {
    let fixture = DeclaredFixture::with_locks(accepted, pinned)?;
    let root = &fixture.project.root;
    std::fs::write(root.join("fake-cargo"), REBINDING)?;
    std::fs::write(root.join("seeded.lock"), seeded)?;
    let plan = Plan {
        single_copy: cooldown_core::SingleCopyPolicy {
            every_name: fail_on_new_duplicate,
            ..cooldown_core::SingleCopyPolicy::default()
        },
        ..plan_of(std::slice::from_ref(planned))
    };
    let journal = fixture
        .tool
        .mutation_journal(&fixture.project, &plan)
        .await?;
    let mut owned = journal.state_for(&journal)?;
    owned.write_owned(Utf8Path::new("Cargo.lock"), step_start.as_bytes())?;

    let outcome = fixture
        .tool
        .update_precise(
            PinScope {
                project: &fixture.project,
                plan: &plan,
                journal: &journal,
                observer: None,
            },
            planned,
            planned.from.as_str(),
            &mut owned,
            &mut MemoStats::default(),
        )
        .await?;

    // The step lands either way, on the lock the end of the apply accepts.
    assert!(
        matches!(outcome, PrecisePinOutcome::Completed),
        "{outcome:?}"
    );
    fixture.read("Cargo.lock")
}

/// The cooldown can still refuse a release after the apply, so a seed that has one of its own gives
/// way to the pin: one that it brings, such as for a feature of the newer `dep`, or one that an
/// earlier step of the apply brought and the pin drops.
#[tokio::test]
async fn a_seed_with_a_release_of_its_own_gives_way_to_the_pin() -> eyre::Result<()> {
    let (older, both) = (&["0.30.1"], &["0.30.1", "0.32.0"]);
    let step_start = copies_lock("1.0.0", "0.32.0", both);
    let pinned = copies_lock("1.1.0", "0.30.1", older);
    let clean = copies_lock("1.1.0", "0.32.0", both);
    let grown = clean.clone()
        + indoc! {r#"

            [[package]]
            name = "young"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"
        "#};
    let without_newer = copies_lock("1.0.0", "0.30.1", older);
    let planned = change("pkg", "1.0.0", "1.1.0", false);
    for (accepted, seeded, landed) in [
        (&step_start, &clean, &clean),
        (&step_start, &grown, &pinned),
        (&without_newer, &clean, &pinned),
    ] {
        let lock = lock_after_step(accepted, &step_start, &planned, &pinned, seeded, false).await?;
        assert_eq!(&lock, landed);
    }
    Ok(())
}

/// Under `--fail-on-new-duplicate`, a seed stands exactly where the end of the apply accepts the
/// copies it keeps, and the end counts them against the lock the run started from.
/// A copy that the run added before this step is refused there, so the pin that drops it stays.
/// A copy that the run removed before this step may come back, so the seed that restores it stands.
#[tokio::test]
async fn a_seed_keeps_the_copies_the_run_started_with() -> eyre::Result<()> {
    struct Case {
        run_start: String,
        step_start: String,
        planned: Change,
        pinned: String,
        seeded: String,
        seed_stands: bool,
    }
    // `wide` admits both lines of `dep`, and the pin of `pkg` moves it to the older one.
    let (older, newer, both) = (&["0.30.1"], &["0.32.0"], &["0.30.1", "0.32.0"]);
    let cases = [
        // The run added the newer copy before this step: the seed keeps it and the pin drops it.
        Case {
            run_start: copies_lock("1.0.0", "0.30.1", older),
            step_start: copies_lock("1.0.0", "0.32.0", both),
            planned: change("pkg", "1.0.0", "1.1.0", false),
            pinned: copies_lock("1.1.0", "0.30.1", older),
            seeded: copies_lock("1.1.0", "0.32.0", both),
            seed_stands: false,
        },
        // The run removed the older copy before this step, and the earlier `pkg` needs it again.
        Case {
            run_start: copies_lock("1.1.0", "0.32.0", both),
            step_start: copies_lock("1.1.0", "0.32.0", newer),
            planned: change("pkg", "1.1.0", "1.0.0", true),
            pinned: copies_lock("1.0.0", "0.30.1", older),
            seeded: copies_lock("1.0.0", "0.32.0", both),
            seed_stands: true,
        },
    ];
    for case in cases {
        let Case {
            run_start,
            step_start,
            planned,
            pinned,
            seeded,
            seed_stands,
        } = case;
        let lock =
            lock_after_step(&run_start, &step_start, &planned, &pinned, &seeded, true).await?;
        let landed = if seed_stands { seeded } else { pinned };
        assert_eq!(lock, landed, "{seed_stands}");
    }
    Ok(())
}
