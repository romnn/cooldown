use super::{
    AbandonedFix, EdgeAudit, LockRows, LockTrail, ProjectLock, RowEvidence, SecurityFacts,
    TrailBreak, VerifiedBatch, digest, early_fix_warnings, fix_loss_warnings, lock_rows,
    report_unpaired,
};
use crate::app::change_key::ChangeKey;
use crate::app::upgrade::UpgradeAccum;
use crate::app::workspace::tests::project_ctx;
use crate::app::{LockEntry, SecurityInfo, SkippedInfo, UpgradeItem, UpgradeRow};
use camino::{Utf8Path, Utf8PathBuf};
use color_eyre::eyre;
use cooldown_core::{
    AdvisorySeverity, AdvisorySourceId, ApplyAttempt, ApplyObserver, ApplyReport, Change,
    EdgeBindingAction, EdgeRebind, FileImages, LockComparison, LockMove, LockRelease, MemberRef,
    PackageId, Plan, PreparedMutation, Project, ProjectMutationFile, ProjectMutationJournal,
    SkipReason, ToolId, ToolWrite, UpdateKind, VerifyReport, Version,
};
use indoc::{formatdoc, indoc};
use strum::IntoEnumIterator as _;

const CARGO: ToolId = ToolId("cargo");
const LOCK: &str = "Cargo.lock";

/// A project root on disk whose files a test writes, captures and reads back.
struct Root {
    _dir: tempfile::TempDir,
    path: Utf8PathBuf,
}

impl Root {
    fn new() -> eyre::Result<Self> {
        let dir = tempfile::tempdir()?;
        let path = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| eyre::eyre!("non-UTF-8 path {}", path.display()))?;
        Ok(Root { _dir: dir, path })
    }

    fn write(&self, path: &str, contents: &str) -> eyre::Result<()> {
        std::fs::write(self.path.join(path), contents)?;
        Ok(())
    }

    /// The files at `paths` as a step's journal captures them now.
    fn capture(&self, paths: &[&str]) -> eyre::Result<Vec<ProjectMutationFile>> {
        let journal = ProjectMutationJournal::capture(&self.path, paths.iter().map(Utf8Path::new))?;
        Ok(journal.files().to_vec())
    }
}

/// The lock `contents` alone, as a step that captured only the lock holds it.
fn lock_only(contents: &str) -> FileImages {
    FileImages::from([(Utf8PathBuf::from(LOCK), Some(contents.as_bytes().to_vec()))])
}

/// The evidence of the `cargo` project at `.` whose trail the run closes under `root`.
fn evidence(root: &Root) -> ProjectLock {
    ProjectLock::new(&project_ctx(CARGO, "."), LOCK, Some(&root.path))
}

/// Steps that each start where the previous one left keep the first step's start and close at
/// the last step's end; a step that starts elsewhere breaks the trail for good, and so does a
/// lock changed after the run's last step.
#[test]
fn a_trail_keeps_its_ends_only_while_each_step_continues_the_last() -> eyre::Result<()> {
    let root = Root::new()?;
    root.write(LOCK, "a")?;
    let mut lock = evidence(&root);
    lock.found(&root.capture(&[LOCK])?, &root.path, Vec::new());
    root.write(LOCK, "b")?;
    lock.left(&root.capture(&[LOCK])?);
    lock.found(&root.capture(&[LOCK])?, &root.path, Vec::new());
    root.write(LOCK, "c")?;
    lock.left(&root.capture(&[LOCK])?);
    let trail = lock.trail.clone().ok_or_else(|| eyre::eyre!("no trail"))?;

    // Closed by a read that finds what the last step left
    assert_eq!(
        trail.clone().close(&root.path, LOCK),
        LockTrail::Closed {
            first: lock_only("a"),
            last: lock_only("c"),
        }
    );

    // Someone else's edit after the run's last step
    root.write(LOCK, "x")?;
    assert_eq!(
        trail.close(&root.path, LOCK),
        LockTrail::Broken(TrailBreak::Changed)
    );

    // Someone else's edit between two steps, which a later matching step cannot repair
    lock.found(&root.capture(&[LOCK])?, &root.path, Vec::new());
    root.write(LOCK, "c")?;
    lock.found(&root.capture(&[LOCK])?, &root.path, Vec::new());
    assert_eq!(lock.trail, Some(LockTrail::Broken(TrailBreak::Changed)));
    Ok(())
}

/// A manifest is evidence for the start only when the run's first step captured it: one first
/// captured later never enters the first image, even after the lock returned to its start, and
/// the end holds every captured manifest as the read that closes the trail finds it.
#[test]
fn a_file_first_captured_later_never_enters_the_first_image() -> eyre::Result<()> {
    let root = Root::new()?;
    root.write(LOCK, "a")?;
    root.write("Cargo.toml", "m0")?;
    let mut lock = evidence(&root);
    lock.found(&root.capture(&[LOCK])?, &root.path, Vec::new());
    root.write(LOCK, "b")?;
    lock.left(&root.capture(&[LOCK])?);
    lock.found(&root.capture(&[LOCK])?, &root.path, Vec::new());
    root.write(LOCK, "a")?;
    lock.left(&root.capture(&[LOCK])?);
    lock.found(
        &root.capture(&[LOCK, "Cargo.toml"])?,
        &root.path,
        Vec::new(),
    );
    root.write("Cargo.toml", "m1")?;
    let trail = lock.trail.ok_or_else(|| eyre::eyre!("no trail"))?;

    let mut end = lock_only("a");
    end.insert(Utf8PathBuf::from("Cargo.toml"), Some(b"m1".to_vec()));
    assert_eq!(
        trail.close(&root.path, LOCK),
        LockTrail::Closed {
            first: lock_only("a"),
            last: end,
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_cargo_member_outside_the_write_set_can_prove_a_move() -> eyre::Result<()> {
    let root = Root::new()?;
    root.write(
        "Cargo.toml",
        indoc! {r#"
            [workspace]
            resolver = "3"
            members = ["members/*"]
            exclude = ["members/excluded"]
        "#},
    )?;
    for (name, manifest) in [
        ("early", "members/early/Cargo.toml"),
        ("late", "linked.toml"),
        ("excluded", "members/excluded/Cargo.toml"),
    ] {
        let member = root.path.join("members").join(name);
        std::fs::create_dir_all(member.join("src"))?;
        std::fs::write(member.join("src/lib.rs"), "")?;
        root.write(
            manifest,
            &formatdoc! {r#"
                [package]
                name = "{name}"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                itoa = "1"
            "#},
        )?;
    }
    let late = Utf8Path::new("members/late/Cargo.toml");
    let linked = root.path.join("linked.toml");
    std::fs::hard_link(&linked, root.path.join(late))?;

    let lock_text = |version| {
        formatdoc! {r#"
            version = 4

            [[package]]
            name = "late"
            version = "0.1.0"
            dependencies = ["itoa"]

            [[package]]
            name = "itoa"
            version = "{version}"
            source = "registry+https://github.com/rust-lang/crates.io-index"
        "#}
    };
    root.write(LOCK, &lock_text("1.0.10"))?;
    let mut pctx = project_ctx(CARGO, root.path.as_str());
    pctx.project.manifest = root.path.join("Cargo.toml");
    let tool = cooldown_cargo::CargoTool::from_http(cooldown_registry::SharedHttp::new(
        root.path.join("cache").as_std_path(),
        cooldown_registry::HttpOptions::default(),
    )?);
    let journal = tool
        .mutation_journal(&pctx.project, &Plan::default())
        .await?;
    assert!(journal.files().iter().all(|file| file.path() != late));
    let manifests = tool.lock_report_manifest_paths(&pctx.project).await?;
    assert!(manifests.iter().any(|path| path == late));
    assert!(
        !manifests
            .iter()
            .any(|path| path == "members/excluded/Cargo.toml")
    );

    let mut lock = evidence(&root);
    lock.found(journal.files(), &root.path, manifests);
    let mut owned = journal.state_for(&journal)?;
    owned.write_owned(Utf8Path::new(LOCK), lock_text("1.0.11").as_bytes())?;
    lock.left(owned.files());
    let trail = lock
        .trail
        .ok_or_else(|| eyre::eyre!("no trail"))?
        .close(&root.path, LOCK);
    let LockTrail::Closed { first, last } = trail else {
        eyre::bail!("the owned lock move must close its trail");
    };
    let comparison = tool.compare_lock(&pctx.project, &first, &last)?;
    let [moved] = comparison.moves.as_slice() else {
        eyre::bail!("expected exactly one proved version move");
    };
    assert_eq!(moved.package.name, "itoa");
    assert_eq!(moved.from.as_str(), "1.0.10");
    assert_eq!(moved.to.as_str(), "1.0.11");
    assert_eq!(
        moved.members,
        [MemberRef {
            name: "late".to_string(),
            path: "members/late".to_string(),
        }]
    );
    root.write("linked.toml", "still linked")?;
    assert_eq!(
        std::fs::read_to_string(root.path.join(late))?,
        "still linked"
    );
    Ok(())
}

/// A later step's evidence continues the earlier one's trail and replaces its edge audit, and a
/// later pass measures its edges from the run's first lock with the last audit as committed
/// evidence.
#[test]
fn a_later_step_continues_the_trail_and_its_audit_replaces_the_earlier_one() -> eyre::Result<()> {
    let root = Root::new()?;
    let pctx = project_ctx(CARGO, ".");
    let step = |first: &str, last: &str, rebinds: Vec<EdgeRebind>| -> eyre::Result<ProjectLock> {
        let mut trail = LockTrail::start(lock_only(first), LOCK)
            .ok_or_else(|| eyre::eyre!("the image holds the lock"))?;
        trail.left(Some(last.as_bytes()));
        Ok(ProjectLock {
            edges: Some(EdgeAudit {
                from: Some(first.as_bytes().to_vec()),
                to: Some(last.as_bytes().to_vec()),
                rebinds,
                incomplete: false,
            }),
            ..ProjectLock::of_trail(&pctx, LOCK, trail, Some(&root.path))
        })
    };
    let mut acc = UpgradeAccum::default();
    acc.record_lock(step("a", "b", vec![rebind(EdgeBindingAction::Rebound)])?);

    let baseline = acc
        .edge_baseline(&pctx)
        .ok_or_else(|| eyre::eyre!("a baseline after the first pass"))?;
    assert_eq!(baseline.before, b"a");
    assert_eq!(baseline.committed, [rebind(EdgeBindingAction::Rebound)]);

    // A rerun that undid the rebind audits from the run's first lock and reports nothing
    acc.record_lock(step("b", "a", Vec::new())?);
    let [lock] = acc.locks.as_slice() else {
        eyre::bail!("one project's evidence: {:?}", acc.locks);
    };
    assert_eq!(
        lock.edges.as_ref().map(|audit| audit.rebinds.as_slice()),
        Some([].as_slice())
    );
    root.write(LOCK, "a")?;
    let closed = lock
        .trail
        .clone()
        .map(|trail| trail.close(&root.path, LOCK));
    assert_eq!(
        closed,
        Some(LockTrail::Closed {
            first: lock_only("a"),
            last: lock_only("a"),
        })
    );

    // A step that starts from another lock breaks the joined trail
    acc.record_lock(step("x", "y", Vec::new())?);
    assert_eq!(
        acc.locks.first().and_then(|lock| lock.trail.clone()),
        Some(LockTrail::Broken(TrailBreak::Changed))
    );
    Ok(())
}

/// A later pass measures its edges from the run's first lock only when it started from the lock
/// the earlier steps left: a pass whose first step found a lock the user edited between two
/// steps, or that the run cannot follow, gets no baseline, so it never restores the pre-run
/// bindings over the edit.
#[test]
fn a_pass_gets_the_edge_baseline_only_where_it_continues_the_earlier_steps() -> eyre::Result<()> {
    let root = Root::new()?;
    let pctx = project_ctx(CARGO, ".");
    let mut earlier = evidence(&root);
    earlier.trail = LockTrail::start(lock_only("a"), LOCK);
    if let Some(trail) = &mut earlier.trail {
        trail.left(Some(b"b"));
    }
    let mut acc = UpgradeAccum::default();
    acc.record_lock(earlier);
    let baseline = || {
        acc.edge_baseline(&pctx)
            .ok_or_else(|| eyre::eyre!("a baseline after the first pass"))
    };
    let pass = |found: &str| -> ProjectLock {
        let mut pass = evidence(&root);
        pass.trail = LockTrail::start(lock_only(found), LOCK);
        pass
    };

    let continued = baseline()?.continued_by(Some(&pass("b")), b"b");
    assert_eq!(
        continued.map(|baseline| baseline.before),
        Some(b"a".to_vec())
    );
    // The user edited the lock after the snapshot was read
    assert!(baseline()?.continued_by(Some(&pass("c")), b"b").is_none());
    let mut broken = pass("b");
    broken.break_off(TrailBreak::Changed);
    assert!(baseline()?.continued_by(Some(&broken), b"b").is_none());
    // A pass no trail follows, such as an isolated trial's, started from its snapshot
    let unfollowed = evidence(&root);
    assert!(baseline()?.continued_by(Some(&unfollowed), b"b").is_some());
    assert!(baseline()?.continued_by(Some(&unfollowed), b"c").is_none());
    Ok(())
}

/// An applied row of `name` for the `cargo` project at `.`.
fn applied(name: &str) -> UpgradeItem {
    UpgradeItem {
        index: None,
        name: name.to_owned(),
        applied: true,
        skipped: None,
        ..held("1.0.0", "1.1.0")
    }
}

/// The evidence of batches of a writer that cannot pair its lock, the run having first found the
/// lock `a`.
fn unpaired_evidence(root: &Root, batches: &[(&str, &str, &str)]) -> ProjectLock {
    let mut lock = evidence(root);
    lock.trail = LockTrail::start(lock_only("a"), LOCK);
    lock.verified = batches
        .iter()
        .map(|(from, to, name)| VerifiedBatch {
            from: digest(Some(from.as_bytes())),
            to: digest(Some(to.as_bytes())),
            rows: vec![applied(name)],
        })
        .collect();
    lock
}

/// The applied rows `report_unpaired` keeps of `items` for `lock`.
fn unpaired_rows(lock: &ProjectLock, items: Vec<UpgradeItem>) -> (Vec<String>, usize) {
    let mut acc = UpgradeAccum {
        items,
        ..UpgradeAccum::default()
    };
    let ends = lock.run_ends();
    let warnings = report_unpaired(
        &project_ctx(CARGO, "."),
        LOCK,
        Some(lock),
        ends.as_ref(),
        &mut acc,
    );
    let names = acc.items.into_iter().map(|item| item.name).collect();
    (names, warnings.len())
}

/// For a writer that cannot pair its lock, the one batch that changed the lock keeps exactly its
/// own planned rows when it spans the run, and a collateral row of another batch is no planned
/// row of it; once two batches changed the lock, neither keeps its rows, even where a build put
/// back the lock the first one left.
#[test]
fn only_the_runs_one_lock_changing_batch_keeps_its_planned_rows() -> eyre::Result<()> {
    let root = Root::new()?;
    root.write(LOCK, "b")?;

    let one = unpaired_evidence(&root, &[("a", "b", "planned")]);
    assert_eq!(
        unpaired_rows(&one, vec![applied("planned"), applied("collateral")]),
        (vec!["planned".to_owned()], 1)
    );

    let two = unpaired_evidence(&root, &[("a", "b", "first"), ("b", "c", "second")]);
    assert_eq!(
        unpaired_rows(&two, vec![applied("first"), applied("second")]),
        (Vec::new(), 1)
    );
    Ok(())
}

/// A build is the first step that may change a lock no batch touched, so the trail starts at the
/// lock on disk before it, and the lock the build leaves reads as the run's change.
#[test]
fn a_build_that_writes_an_untouched_lock_changes_it() -> eyre::Result<()> {
    let root = Root::new()?;
    root.write(LOCK, "a")?;
    let mut lock = evidence(&root);

    lock.found_on_disk(&root.path);
    root.write(LOCK, "b")?;

    assert_eq!(
        lock.trail
            .clone()
            .map(|trail| trail.close(&root.path, LOCK)),
        Some(LockTrail::Broken(TrailBreak::Changed))
    );
    assert_eq!(unpaired_rows(&lock, Vec::new()), (Vec::new(), 1));
    Ok(())
}

/// A preview of a writer that cannot pair its lock ends at whatever lock its copy holds, as the
/// source run reads its lock, so a build that put the first lock back changed nothing; a paired
/// writer's preview still needs the lock the pass left.
#[test]
fn a_preview_of_an_unpaired_lock_ends_where_its_copy_does() -> eyre::Result<()> {
    let root = Root::new()?;
    root.write(LOCK, "a")?;
    let preview = || {
        let mut lock = unpaired_evidence(&root, &[("a", "b", "planned")]);
        if let Some(trail) = &mut lock.trail {
            trail.left(Some(b"b"));
        }
        lock
    };

    let mut unpaired = preview();
    unpaired.end_preview(&root.path, false);
    assert_eq!(
        unpaired.trail,
        Some(LockTrail::Closed {
            first: lock_only("a"),
            last: lock_only("a"),
        })
    );
    assert_eq!(
        unpaired_rows(&unpaired, vec![applied("planned")]),
        (Vec::new(), 0)
    );

    let mut paired = preview();
    paired.end_preview(&root.path, true);
    assert_eq!(paired.trail, Some(LockTrail::Broken(TrailBreak::Changed)));
    Ok(())
}

/// The trail's uncomparable states warn in fixed words, never an error's own text, which can
/// quote a lock and the credentials in its sources.
#[test]
fn an_uncompared_lock_warns_in_fixed_words() {
    for reason in TrailBreak::iter() {
        let warning = reason.diagnostic(LOCK);
        assert!(
            warning
                .message
                .starts_with("the changes to Cargo.lock could not be compared ("),
            "{warning:?}"
        );
    }
}

/// A writer whose lock holds the releases `held`, by `name@version`, answering for no other.
struct HeldReleases {
    held: &'static [&'static str],
}

#[async_trait::async_trait]
impl ToolWrite for HeldReleases {
    fn mutation_tool(&self) -> ToolId {
        CARGO
    }

    async fn mutation_journal(
        &self,
        project: &Project,
        _plan: &Plan,
    ) -> cooldown_core::Result<ProjectMutationJournal> {
        ProjectMutationJournal::capture(&project.root, std::iter::empty::<&Utf8Path>())
    }

    async fn apply(&self, _mutation: &PreparedMutation) -> cooldown_core::Result<ApplyReport> {
        Ok(ApplyReport::default())
    }

    async fn apply_with_observer(
        &self,
        mutation: &PreparedMutation,
        _observer: &dyn ApplyObserver,
    ) -> cooldown_core::Result<ApplyAttempt> {
        let journal = mutation.journal();
        let prepared = journal.state_for(journal)?;
        mutation.finished_attempt(self.apply(mutation).await, &prepared)
    }

    async fn build(&self, _project: &Project) -> cooldown_core::Result<VerifyReport> {
        Ok(VerifyReport {
            ok: true,
            detail: String::new(),
        })
    }

    fn locks_advisory_release(
        &self,
        _image: &FileImages,
        name: &str,
        version: &Version,
    ) -> Option<bool> {
        Some(self.held.contains(&format!("{name}@{version}").as_str()))
    }
}

/// The departure of `t` from `fixed` that `step` tells.
fn departure(fixed: &str, step: &str) -> AbandonedFix {
    AbandonedFix {
        package: package("t"),
        fixed: Version::new(fixed),
        step: step.to_owned(),
    }
}

/// Only a fix that a row lands is warned of, once however many copies move there, while it is
/// younger than the age the tool requires.
/// A held move to a release that another member already locks is none.
#[test]
fn an_early_fix_is_warned_of_while_the_tool_refuses_it() -> eyre::Result<()> {
    let root = Root::new()?;
    let mut lock = evidence(&root);
    for (name, version) in [("moved", "1.0.2"), ("held", "2.0.0")] {
        lock.early_fixes.insert(
            (PackageId::new(CARGO, name, None), Version::new(version)),
            "2026-06-10T00:00:00Z".parse()?,
        );
    }
    let named = |name: &str, item: UpgradeItem| UpgradeItem {
        name: name.to_owned(),
        registry: None,
        ..item
    };
    let items = [
        named("moved", applied_move("1.0.0", "1.0.2")),
        named("moved", applied_move("1.0.1", "1.0.2")),
        named("held", held("1.0.0", "2.0.0")),
        named("mature", applied_move("1.0.0", "1.1.0")),
    ];
    let messages = |days: i64| -> eyre::Result<Vec<String>> {
        let age = jiff::SignedDuration::from_hours(24 * days);
        let now = "2026-06-17T00:00:00Z".parse()?;
        let warnings = early_fix_warnings(&items, &lock, age, now);
        Ok(warnings
            .into_iter()
            .map(|warning| warning.message)
            .collect())
    };

    assert_eq!(
        messages(14)?,
        [
            "cargo is configured to require an age of 14d, with no exception for a security fix: \
          until 2026-06-24, a plain cargo update can take moved back from 1.0.2, or fail"
        ]
    );
    assert_eq!(messages(7)?, [""; 0]);
    Ok(())
}

/// One warning per fixed release carries every step that left it, each step once, and a release
/// the last lock still holds, or no read could check, is warned of accordingly.
#[test]
fn a_fix_is_warned_of_once_per_release_from_the_last_lock() -> eyre::Result<()> {
    let root = Root::new()?;
    root.write(LOCK, "after")?;
    let mut lock = evidence(&root);
    lock.trail = Some(LockTrail::Closed {
        first: lock_only("before"),
        last: lock_only("after"),
    });
    // Two copies left 1.0.2, fixing A and B, each toward a release another advisory affects; a
    // rerun repeats the first step; 2.0.0 was left too but is still locked.
    let to_1 = "the resolve moved t from 1.0.2 — the fix for A — to 1.1.0";
    let to_2 = "the resolve moved t from 1.0.2 — the fix for B — to 1.2.0";
    lock.abandoned_fixes = vec![
        departure("1.0.2", to_1),
        departure(
            "2.0.0",
            "the resolve rolled t back from 2.0.0 — the fix for C — to 1.9.0",
        ),
        departure("1.0.2", to_2),
        departure("1.0.2", to_1),
    ];
    let writer = HeldReleases { held: &["t@2.0.0"] };

    let messages = |lock: &ProjectLock, dry_run: bool| -> Vec<String> {
        fix_loss_warnings(lock, lock.last_lock(), &writer, dry_run)
            .into_iter()
            .map(|warning| warning.message)
            .collect()
    };

    // The release the last lock lost
    assert_eq!(
        messages(&lock, false),
        [format!(
            "{to_1}; {to_2}; the fix is no longer locked (pin or `baseline` it to keep it)"
        )]
    );
    assert_eq!(
        messages(&lock, true),
        [format!(
            "{to_1}; {to_2}; the fix would no longer be locked (pin or `baseline` it to keep it)"
        )]
    );

    // A trail broken by someone else's change has no last image to ask
    lock.trail = Some(LockTrail::Broken(TrailBreak::Changed));
    assert_eq!(
        messages(&lock, false),
        [
            format!(
                "{to_1}; {to_2}; cooldown could not confirm whether the final lock still holds t 1.0.2"
            ),
            "the resolve rolled t back from 2.0.0 — the fix for C — to 1.9.0; cooldown could not confirm whether the final lock still holds t 2.0.0"
                .to_owned(),
        ]
    );
    let preview = messages(&lock, true);
    assert!(
        preview
            .iter()
            .all(|message| message
                .contains("could not confirm whether the final lock would still hold")),
        "{preview:?}"
    );
    Ok(())
}

/// An edge rebind of `uuid` under `diesel` with `action`.
fn rebind(action: EdgeBindingAction) -> EdgeRebind {
    EdgeRebind {
        dependent: "diesel".to_owned(),
        dependent_version: Version::new("2.3.11"),
        dependent_source: None,
        from_source: package("uuid").registry,
        dependency: package("uuid"),
        from: Version::new("0.8.2"),
        to: Version::new("1.24.0"),
        action,
        reason: None,
    }
}

fn member(name: &str) -> MemberRef {
    MemberRef {
        name: name.to_owned(),
        path: name.to_owned(),
    }
}

fn package(name: &str) -> PackageId {
    PackageId::new(CARGO, name, Some("crates.io".to_owned()))
}

/// A proven move of `foo` from `from` to `to` that moved `members`' declarations.
fn proven(from: &str, to: &str, members: &[&str]) -> LockMove {
    LockMove {
        package: package("foo"),
        from: Version::new(from),
        to: Version::new(to),
        kind: UpdateKind::Major,
        downgrade: false,
        label_shared: false,
        members: members.iter().map(|name| member(name)).collect(),
    }
}

fn security(advisory: &str, to: &str) -> SecurityInfo {
    SecurityInfo {
        version: to.to_owned(),
        fixes: vec![advisory.to_owned()],
        severity: AdvisorySeverity::High,
        source: AdvisorySourceId("osv"),
        applied: true,
    }
}

/// The planner's change of `foo` from `from` to `to`.
fn change(from: &str, to: &str) -> Change {
    Change {
        package: package("foo"),
        from: Version::new(from),
        to: Version::new(to),
        kind: UpdateKind::Major,
        direct: false,
        downgrade: false,
        members: Vec::new(),
    }
}

/// A held pass row of `foo` from `from` to `to`.
fn held(from: &str, to: &str) -> UpgradeItem {
    UpgradeItem {
        index: None,
        name: "foo".to_owned(),
        tool: CARGO.as_str().to_owned(),
        project: ".".to_owned(),
        direct: true,
        downgrade: false,
        members: vec![member("web")],
        registry: Some("crates.io".to_owned()),
        from: from.to_owned(),
        to: to.to_owned(),
        kind: UpdateKind::Patch,
        applied: false,
        skipped: Some(SkippedInfo {
            reason: SkipReason::TransitiveInCooldown,
            message: "held".to_owned(),
            offending: None,
        }),
        error: None,
        edge: None,
        security: None,
        made_room_for: None,
    }
}

fn rows(moves: Vec<LockMove>, items: &[UpgradeItem], security: &SecurityFacts) -> LockRows {
    compared(
        &LockComparison {
            moves,
            ..LockComparison::default()
        },
        items,
        security,
    )
}

/// The rows of `comparison` beside the project's rows `items`.
fn compared(
    comparison: &LockComparison,
    items: &[UpgradeItem],
    security: &SecurityFacts,
) -> LockRows {
    stepped(comparison, items, security, &[])
}

/// The rows of `comparison` beside the project's rows `items`, its room batches having verified
/// the moves `steps`.
fn stepped(
    comparison: &LockComparison,
    items: &[UpgradeItem],
    security: &SecurityFacts,
    steps: &[UpgradeItem],
) -> LockRows {
    lock_rows(
        comparison,
        &RowEvidence {
            tool: CARGO,
            project: ".",
            items,
            security: Some(security),
            made_room: &std::collections::HashMap::new(),
            rooms: steps,
        },
    )
}

/// The release `name` `version`, labelled `registry`, that the moves `moves` end at.
fn release(name: &str, version: &str, registry: Option<&str>, moves: &[usize]) -> LockRelease {
    LockRelease {
        package: PackageId::new(CARGO, name, registry.map(str::to_owned)),
        version: Version::new(version),
        moves: moves.to_vec(),
    }
}

/// The row entry of the release `name` `version` of the `cargo` project at `.`.
fn entry(name: &str, version: &str, registry: Option<&str>) -> LockEntry {
    LockEntry {
        name: name.to_owned(),
        tool: CARGO.as_str().to_owned(),
        project: ".".to_owned(),
        registry: registry.map(str::to_owned),
        version: version.to_owned(),
    }
}

/// `web` moving 1 → 2 beside `api` moving 2 → 3 is two rows, each with its own members, never
/// one chained move.
#[test]
fn each_move_is_one_row_with_its_own_members() {
    let LockRows {
        moves: rows,
        releases,
    } = rows(
        vec![
            proven("1.0.0", "2.0.0", &["web"]),
            proven("2.0.0", "3.0.0", &["api"]),
        ],
        &[],
        &SecurityFacts::default(),
    );

    let shown: Vec<(&str, &str, &[MemberRef], bool)> = rows
        .iter()
        .map(|row| {
            (
                row.from.as_str(),
                row.to.as_str(),
                row.members.as_slice(),
                row.direct,
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("1.0.0", "2.0.0", [member("web")].as_slice(), true),
            ("2.0.0", "3.0.0", [member("api")].as_slice(), true),
        ]
    );
    assert!(releases.is_empty(), "{releases:?}");
}

/// A move carries a security block only from a verdict on exactly its endpoints, or else from the
/// gate's fact about the version it lands on: verdicts on its steps `1 → 2` and `2 → 3` say
/// nothing of `1 → 3`, two verdicts that disagree say nothing at all, and a label another source
/// shares carries none.
#[test]
fn a_moves_security_is_a_fact_about_its_exact_endpoints() {
    let advisory = "GHSA-0000-0000-0000";
    let mut steps = SecurityFacts::default();
    steps.note_verdict(
        ChangeKey::of(&change("1.0.0", "2.0.0")),
        security(advisory, "2.0.0"),
    );
    steps.note_verdict(
        ChangeKey::of(&change("2.0.0", "3.0.0")),
        security(advisory, "3.0.0"),
    );
    let block = |facts: &SecurityFacts, moved: LockMove| {
        rows(vec![moved], &[], facts)
            .moves
            .first()
            .and_then(|row| row.security.clone())
    };

    // Verdicts on the steps only
    assert_eq!(block(&steps, proven("1.0.0", "3.0.0", &["web"])), None);

    // A verdict on exactly the endpoints
    let mut exact = steps.clone();
    exact.note_verdict(
        ChangeKey::of(&change("1.0.0", "3.0.0")),
        security(advisory, "3.0.0"),
    );
    assert_eq!(
        block(&exact, proven("1.0.0", "3.0.0", &["web"])),
        Some(security(advisory, "3.0.0"))
    );
    let mut shared = proven("1.0.0", "3.0.0", &["web"]);
    shared.label_shared = true;
    assert_eq!(block(&exact, shared), None);

    // Two verdicts that disagree
    let mut disputed = exact.clone();
    disputed.note_verdict(
        ChangeKey::of(&change("1.0.0", "3.0.0")),
        security("GHSA-1111-1111-1111", "3.0.0"),
    );
    assert_eq!(block(&disputed, proven("1.0.0", "3.0.0", &["web"])), None);

    // No verdict, but the gate's fact about the version landed on
    let mut pinned = SecurityFacts::default();
    pinned.note_pin(
        package("foo"),
        Version::new("3.0.0"),
        security(advisory, "3.0.0"),
    );
    assert_eq!(
        block(&pinned, proven("1.0.0", "3.0.0", &[])),
        Some(security(advisory, "3.0.0"))
    );
}

/// A move with the exact package and versions of a change the run held would read as that
/// candidate landing, such as a copy that advanced for only some of its dependents, so it is no
/// row, whichever members it moved: the hold stays, and the target that arrived beside the source
/// that stayed is an addition of its own.
#[test]
fn a_move_matching_a_held_change_leaves_its_ends_to_release_rows() {
    let comparison = LockComparison {
        moves: vec![
            proven("1.0.0", "1.2.0", &["api"]),
            proven("2.0.0", "2.1.0", &[]),
        ],
        departed: vec![release("foo", "2.0.0", Some("crates.io"), &[1])],
        arrived: vec![
            release("foo", "1.2.0", Some("crates.io"), &[0]),
            release("foo", "2.1.0", Some("crates.io"), &[1]),
        ],
    };

    let LockRows { moves, releases } = compared(
        &comparison,
        &[held("1.0.0", "1.2.0")],
        &SecurityFacts::default(),
    );

    let shown: Vec<(&str, &str)> = moves
        .iter()
        .map(|row| (row.from.as_str(), row.to.as_str()))
        .collect();
    assert_eq!(shown, [("2.0.0", "2.1.0")]);
    assert_eq!(
        releases,
        [UpgradeRow::Added(entry("foo", "1.2.0", Some("crates.io")))]
    );
}

/// Every release that left or arrived is a row unless a reported move ends at it: a removal and an
/// addition each name their one version and the label the writer gave, none for a local release,
/// and a source switch at one version is one of each even where both sources share a label.
#[test]
fn releases_no_reported_move_ends_at_are_rows_of_their_own() {
    let shared = Some("sparse:index.example.com");
    let comparison = LockComparison {
        moves: vec![proven("1.0.0", "2.0.0", &["web"])],
        departed: vec![
            release("foo", "1.0.0", Some("crates.io"), &[0]),
            release("gone", "0.3.0", Some("crates.io"), &[]),
            release("twin", "1.0.0", shared, &[]),
        ],
        arrived: vec![
            release("foo", "2.0.0", Some("crates.io"), &[0]),
            release("local", "0.1.0", None, &[]),
            release("twin", "1.0.0", shared, &[]),
        ],
    };

    let LockRows { moves, releases } = compared(&comparison, &[], &SecurityFacts::default());

    assert_eq!(moves.len(), 1, "{moves:?}");
    assert_eq!(
        releases,
        [
            UpgradeRow::Removed(entry("gone", "0.3.0", Some("crates.io"))),
            UpgradeRow::Removed(entry("twin", "1.0.0", shared)),
            UpgradeRow::Added(entry("local", "0.1.0", None)),
            UpgradeRow::Added(entry("twin", "1.0.0", shared)),
        ]
    );
}

/// A room's move whose exact ends the comparison could not pair, because its only dependent moved
/// too, is that move: one row, the room's, and neither end a row of its own (#301).
#[test]
fn a_step_pairs_the_ends_the_comparison_could_not() {
    let comparison = LockComparison {
        departed: vec![release("foo", "0.2.19", Some("crates.io"), &[])],
        arrived: vec![release("foo", "0.2.6", Some("crates.io"), &[])],
        ..LockComparison::default()
    };
    let step = UpgradeItem {
        index: None,
        downgrade: true,
        ..applied_move("0.2.19", "0.2.6")
    };

    let LockRows { moves, releases } = stepped(
        &comparison,
        &[],
        &SecurityFacts::default(),
        std::slice::from_ref(&step),
    );

    assert_eq!(moves, [step]);
    assert_eq!(releases, []);
}

/// A room move pairs nothing when an end is missing, another copy of the package also departed, or the
/// run held the change: those ends stay release rows.
#[test]
fn a_step_pairs_only_its_exact_unambiguous_ends() {
    let unpaired = |departed: Vec<LockRelease>, items: &[UpgradeItem]| {
        let comparison = LockComparison {
            departed,
            arrived: vec![release("foo", "0.2.6", Some("crates.io"), &[])],
            ..LockComparison::default()
        };
        let rows = stepped(
            &comparison,
            items,
            &SecurityFacts::default(),
            &[applied_move("0.2.19", "0.2.6")],
        );
        rows.moves.is_empty()
    };
    let foo = |version: &str| release("foo", version, Some("crates.io"), &[]);

    assert!(unpaired(Vec::new(), &[]));
    assert!(unpaired(vec![foo("0.2.18")], &[]));
    assert!(unpaired(vec![foo("0.2.19"), foo("0.1.0")], &[]));
    assert!(unpaired(vec![foo("0.2.19")], &[held("0.2.19", "0.2.6")]));
}

/// The applied row of a pass's move of `foo` from `from` to `to`.
fn applied_move(from: &str, to: &str) -> UpgradeItem {
    UpgradeItem {
        index: None,
        applied: true,
        skipped: None,
        ..held(from, to)
    }
}
