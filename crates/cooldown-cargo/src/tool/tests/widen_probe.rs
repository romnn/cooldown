//! Joint widening commits only resolver-verified candidate subsets.

use super::*;
use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt as _;

struct WidenFixture {
    directory: tempfile::TempDir,
    project: Project,
    tool: CargoTool,
    changes: Vec<Change>,
}

impl WidenFixture {
    fn new(count: usize, behavior: &str) -> eyre::Result<Self> {
        let directory = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(directory.path().to_owned())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        let changes: Vec<_> = (0..count)
            .map(|index| Change {
                direct: false,
                ..change(&format!("pkg{index:03}"), "1.0.0", "2.0.0", false)
            })
            .collect();
        let mut manifest = String::from(indoc! {r#"
            [package]
            name = "app"
            version = "0.1.0"
            [dependencies]
        "#});
        for planned in &changes {
            writeln!(&mut manifest, r#"{} = "1""#, planned.package.name)?;
        }
        std::fs::write(root.join("Cargo.toml"), manifest)?;
        std::fs::write(root.join("Cargo.lock"), Self::lock(&changes, 0))?;
        std::fs::write(root.join("landed.lock"), Self::lock(&changes, count))?;
        std::fs::write(
            root.join("partial.lock"),
            Self::lock(&changes, count.saturating_sub(1)),
        )?;
        std::fs::write(
            root.join("metadata.json"),
            r#"{"packages": [], "workspace_members": [], "workspace_root": "", "resolve": null}"#,
        )?;
        let script = root.join("fake-cargo");
        std::fs::write(
            &script,
            formatdoc! {r#"
            #!/bin/sh
            set -eu
            printf '%s\n' "$*" >> invocations
            # Arithmetic expansion drops the padding BSD `wc` puts before the count.
            count=$(($(wc -l < invocations)))
            {behavior}
            cat metadata.json
        "#},
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let mut tool = CargoTool::from_http(SharedHttp::new(
            root.join("cache"),
            cooldown_registry::HttpOptions::default(),
        )?);
        tool.cargo = Cargo::with_bin(script.as_str());
        let project = Project {
            root: root.clone(),
            kind: CARGO_ID,
            manifest: root.join("Cargo.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        Ok(Self {
            directory,
            project,
            tool,
            changes,
        })
    }

    fn held_manifest(name: &str) -> String {
        formatdoc! {r#"
            [package]
            name = "holder"
            version = "0.1.0"
            [dependencies]
            {name} = "1"
        "#}
    }

    fn assert_held_manifest(&self, planned: &Change) -> eyre::Result<()> {
        assert_eq!(
            std::fs::read_to_string(
                self.project
                    .root
                    .join(&planned.package.name)
                    .join("Cargo.toml")
            )?,
            Self::held_manifest(&planned.package.name)
        );
        Ok(())
    }

    fn add_held_members(&mut self, first: usize) -> eyre::Result<()> {
        for planned in self.changes.iter_mut().skip(first) {
            let path = planned.package.name.clone();
            std::fs::create_dir(self.project.root.join(&path))?;
            std::fs::write(
                self.project.root.join(&path).join("Cargo.toml"),
                Self::held_manifest(&planned.package.name),
            )?;
            planned.members = vec![MemberRef {
                name: "holder".to_owned(),
                path,
            }];
        }
        Ok(())
    }

    fn inherit_members(&mut self) -> eyre::Result<()> {
        for planned in &mut self.changes {
            let name = &planned.package.name;
            std::fs::create_dir(self.project.root.join(name))?;
            std::fs::write(
                self.project.root.join(name).join("Cargo.toml"),
                formatdoc! {r#"
                    [package]
                    name = "{name}-owner"
                    version = "0.1.0"
                    [dependencies]
                    {name}.workspace = true
                "#},
            )?;
            planned.members = vec![MemberRef {
                name: format!("{name}-owner"),
                path: name.clone(),
            }];
        }
        Ok(())
    }

    fn checkpoint(&self, followers: &[MemberRef]) -> Result<ProjectMutationJournal> {
        // The test owns the files it set up, so the checkpoint is captured as they are.
        let candidates: Vec<_> = self.changes.iter().collect();
        ProjectMutationJournal::capture(&self.project.root, widen_paths(&candidates, followers))
    }

    fn lock(changes: &[Change], landed: usize) -> String {
        let mut lock = String::from("version = 4\n\n");
        for (index, planned) in changes.iter().enumerate() {
            let name = &planned.package.name;
            let version = if index < landed { "2.0.0" } else { "1.0.0" };
            let _ = writedoc! {lock, r#"
                [[package]]
                name = "{name}"
                version = "{version}"
                source = "registry+https://github.com/rust-lang/crates.io-index"

            "#};
        }
        lock
    }

    async fn journal(&self) -> Result<ProjectMutationJournal> {
        self.tool
            .mutation_journal(
                &self.project,
                &Plan {
                    changes: self.changes.clone(),
                    ..Plan::default()
                },
            )
            .await
    }

    async fn probe(
        &self,
        journal: &ProjectMutationJournal,
        stats: &mut WholeGraphStats,
    ) -> Result<Option<WidenEvidence>> {
        self.probe_dropping(journal, CulpritDrop::First, stats)
            .await
    }

    async fn probe_dropping(
        &self,
        journal: &ProjectMutationJournal,
        culprit_drop: CulpritDrop,
        stats: &mut WholeGraphStats,
    ) -> Result<Option<WidenEvidence>> {
        self.probe_recording(journal, culprit_drop, &mut PinRejections::new(), stats)
            .await
    }

    async fn probe_recording(
        &self,
        journal: &ProjectMutationJournal,
        culprit_drop: CulpritDrop,
        rejections: &mut PinRejections,
        stats: &mut WholeGraphStats,
    ) -> Result<Option<WidenEvidence>> {
        let mut owned = journal.state_for(journal)?;
        let candidates: Vec<_> = self.changes.iter().collect();
        self.tool
            .joint_widen_probe(
                WidenProbe {
                    project: &self.project,
                    plan: &plan_of(&self.changes),
                    rewrite: RewriteMode::Auto,
                    candidates: &candidates,
                    protected: &[],
                    followers: &[],
                    journal,
                    observer: None,
                },
                culprit_drop,
                rejections,
                stats,
                &mut owned,
            )
            .await
    }

    fn report(&self, rejections: &PinRejections) -> Result<ApplyReport> {
        let mut report = ApplyReport::default();
        classify_planned_changes(
            &Plan {
                changes: self.changes.clone(),
                ..Plan::default()
            },
            &read_lock(&self.project)?.crates_io_locked_versions(),
            None,
            rejections,
            &mut report,
        );
        Ok(report)
    }

    fn invocations(&self) -> eyre::Result<Vec<String>> {
        let path = self.directory.path().join("invocations");
        if !path.exists() {
            return Ok(Vec::new());
        }
        Ok(std::fs::read_to_string(path)?
            .lines()
            .map(str::to_owned)
            .collect())
    }
}

#[tokio::test]
async fn mutually_blocked_widens_land_in_one_resolve() -> eyre::Result<()> {
    let fixture = WidenFixture::new(
        2,
        indoc! {r#"
        grep -q 'pkg000 = "2' Cargo.toml
        grep -q 'pkg001 = "2' Cargo.toml
        cp landed.lock Cargo.lock
    "#},
    )?;
    let journal = fixture.journal().await?;
    let mut stats = WholeGraphStats::default();
    assert!(fixture.probe(&journal, &mut stats).await?.is_some());
    assert_eq!(fixture.invocations()?.len(), 1);
    assert_eq!(stats.joint_probes, 1);
    assert_eq!(stats.joint_full_successes, 1);
    for planned in &fixture.changes {
        assert!(read_lock(&fixture.project)?.has_crates_io_package(&planned.package.name, "2.0.0"));
    }
    Ok(())
}

/// A candidate whose target Cargo cannot select at all, such as one that dropped a feature a member
/// enables, no longer sinks the whole joint probe: the probe retries once without it and lands the
/// rest together, instead of leaving every candidate to its own per-change attempt.
#[tokio::test]
async fn a_joint_probe_retries_without_the_candidate_cargo_refused() -> eyre::Result<()> {
    let fixture = WidenFixture::new(
        3,
        indoc! {r#"
        if [ "$count" = 1 ]; then
          echo 'error: failed to select a version for `pkg001`.' >&2
          echo '    ... required by package `app v0.1.0`' >&2
          echo 'versions that meet the requirements `^2` (locked to 2.0.0) are: 2.0.0' >&2
          exit 101
        fi
        grep -q 'pkg001 = "1"' Cargo.toml
        cp dropped.lock Cargo.lock
    "#},
    )?;
    let mut dropped = fixture.changes.clone();
    dropped.swap(1, 2);
    std::fs::write(
        fixture.project.root.join("dropped.lock"),
        WidenFixture::lock(&dropped, 2),
    )?;
    let journal = fixture.journal().await?;
    let mut stats = WholeGraphStats::default();
    assert!(fixture.probe(&journal, &mut stats).await?.is_some());

    // One refused resolve, one retry that lands both remaining widens jointly.
    assert_eq!(fixture.invocations()?.len(), 2);
    assert_eq!(stats.joint_retries, 1);
    assert_eq!(stats.joint_full_successes, 1);

    // The refused candidate keeps its original requirement for its own per-change attempt.
    let manifest = std::fs::read_to_string(&fixture.project.manifest)?;
    assert!(manifest.contains(r#"pkg000 = "2"#), "{manifest}");
    assert!(manifest.contains(r#"pkg001 = "1""#), "{manifest}");
    assert!(manifest.contains(r#"pkg002 = "2"#), "{manifest}");
    Ok(())
}

/// Cargo names the crate it could not select, which can be a dependency of the widened candidate,
/// such as the `-sys` crate of a `links` clash; the retry then drops the candidate the
/// explanation's chain cites instead.
#[tokio::test]
async fn a_joint_probe_retries_without_the_candidate_its_refusal_chain_cites() -> eyre::Result<()> {
    let fixture = WidenFixture::new(
        3,
        indoc! {r#"
        if [ "$count" = 1 ]; then
          echo 'error: failed to select a version for `pkg001-sys`.' >&2
          echo '    ... required by package `other v1.0.0`' >&2
          echo 'versions that meet the requirements `^1` (locked to 1.0.0) are: 1.0.0' >&2
          echo 'previously selected package `pkg001-sys v2.0.0`' >&2
          echo '    ... which satisfies dependency `pkg001-sys = "^2"` of package `pkg001 v2.0.0`' >&2
          exit 101
        fi
        grep -q 'pkg001 = "1"' Cargo.toml
        cp dropped.lock Cargo.lock
    "#},
    )?;
    let mut dropped = fixture.changes.clone();
    dropped.swap(1, 2);
    std::fs::write(
        fixture.project.root.join("dropped.lock"),
        WidenFixture::lock(&dropped, 2),
    )?;
    let journal = fixture.journal().await?;
    let mut stats = WholeGraphStats::default();
    assert!(fixture.probe(&journal, &mut stats).await?.is_some());
    assert_eq!(fixture.invocations()?.len(), 2);
    assert_eq!(stats.joint_retries, 1);
    let manifest = std::fs::read_to_string(&fixture.project.manifest)?;
    assert!(manifest.contains(r#"pkg001 = "1""#), "{manifest}");
    Ok(())
}

/// A probe whose every candidate splits a declared crate stops without a survivor, and still
/// records each candidate's own split: their manifests may already admit the targets, so no
/// later widen of their own runs to explain the hold.
#[tokio::test]
async fn a_probe_that_drops_every_candidate_still_blames_each_one() -> eyre::Result<()> {
    for culprit_drop in [CulpritDrop::First, CulpritDrop::All] {
        let fixture = WidenFixture::new(
            2,
            indoc! {r#"
            widened=''
            for name in pkg000 pkg001 pkg002; do
              if grep -q "$name = \"2" Cargo.toml; then widened="${widened}1"; else widened="${widened}0"; fi
            done
            cp "lock-$widened" Cargo.lock
        "#},
        )?;
        let root = &fixture.project.root;
        std::fs::write(root.join("Cargo.lock"), splitting_lock([false; 3]))?;
        for widened in 0..8_u8 {
            let moved = [widened & 4 != 0, widened & 2 != 0, widened & 1 != 0];
            let name = moved.map(|moved| if moved { '1' } else { '0' });
            std::fs::write(
                root.join(format!("lock-{}", name.iter().collect::<String>())),
                splitting_lock(moved),
            )?;
        }
        let journal = fixture.journal().await?;
        let mut stats = WholeGraphStats::default();
        let mut rejections = PinRejections::new();
        let retained = fixture
            .probe_recording(&journal, culprit_drop, &mut rejections, &mut stats)
            .await?;

        // Nothing survives the probe.
        assert!(retained.is_none(), "{culprit_drop:?}");
        // Each candidate is blamed with its own split as an acceptance-rule violation.
        for (index, split) in [(0, "shared0"), (1, "shared1")] {
            let planned = fixture
                .changes
                .get(index)
                .ok_or_else(|| eyre::eyre!("missing planned change"))?;
            let detail = rejections
                .get(&rejection_key(planned))
                .ok_or_else(|| eyre::eyre!("{culprit_drop:?}: no rejection for {planned:?}"))?;
            assert_eq!(
                detail.origin,
                DiagnosticOrigin::Acceptance,
                "{culprit_drop:?}"
            );
            // The candidate itself reached its target in that resolve, so a later per-change
            // widen overshooting the target cannot replace this split.
            assert_eq!(detail.reach, TargetReach::Reached, "{culprit_drop:?}");
            assert!(
                detail.text.contains(split),
                "{culprit_drop:?}: {} blamed with {}",
                planned.package.name,
                detail.text
            );
        }
    }
    Ok(())
}

/// The lock the fake `cargo` of [`a_fast_joint_probe_drops_every_culprit_of_one_resolve`]
/// writes when `widened` names which of `pkg000`..`pkg002` moved to 2.0.0.
///
/// `app` declares `shared0` and `shared1` 1, which `pkg000` and `pkg001` 1.0.0 share with it.
/// Their 2.0.0 releases require `shared0` and `shared1` 2, so widening either one splits the
/// crate `app` declares, a violation naming that candidate; `pkg002` moves freely.
fn splitting_lock(widened: [bool; 3]) -> String {
    let [pkg000, pkg001, pkg002] = widened.map(|moved| if moved { "2.0.0" } else { "1.0.0" });
    let shared = |name: &str, moved: bool| {
        if moved {
            (format!(r#""{name} 1.0.0""#), format!(r#""{name} 2.0.0""#))
        } else {
            (format!(r#""{name}""#), format!(r#""{name}""#))
        }
    };
    let [moved0, moved1, _] = widened;
    let (app0, pkg0) = shared("shared0", moved0);
    let (app1, pkg1) = shared("shared1", moved1);
    let mut content = formatdoc! {r#"
        version = 4

        [[package]]
        name = "app"
        version = "0.1.0"
        dependencies = ["pkg000", "pkg001", "pkg002", {app0}, {app1}]

        [[package]]
        name = "pkg000"
        version = "{pkg000}"
        source = "registry+https://github.com/rust-lang/crates.io-index"
        dependencies = [{pkg0}]

        [[package]]
        name = "pkg001"
        version = "{pkg001}"
        source = "registry+https://github.com/rust-lang/crates.io-index"
        dependencies = [{pkg1}]

        [[package]]
        name = "pkg002"
        version = "{pkg002}"
        source = "registry+https://github.com/rust-lang/crates.io-index"
    "#};
    for (name, moved) in [("shared0", moved0), ("shared1", moved1)] {
        let versions: &[&str] = if moved {
            &["1.0.0", "2.0.0"]
        } else {
            &["1.0.0"]
        };
        for version in versions {
            let _ = writedoc! {content, r#"

                [[package]]
                name = "{name}"
                version = "{version}"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            "#};
        }
    }
    content
}

/// Under `upgrade --fast` a joint probe leaves out every culprit one resolve names at once: two
/// candidates that each split a declared crate cost one retry instead of one each, and the
/// candidate that splits nothing lands either way.
/// Either way each dropped candidate keeps the violation of its own split, not the first one the
/// resolve broke.
#[tokio::test]
async fn a_fast_joint_probe_drops_every_culprit_of_one_resolve() -> eyre::Result<()> {
    for (culprit_drop, resolves) in [(CulpritDrop::First, 3), (CulpritDrop::All, 2)] {
        let fixture = WidenFixture::new(
            3,
            indoc! {r#"
            widened=''
            for name in pkg000 pkg001 pkg002; do
              if grep -q "$name = \"2" Cargo.toml; then widened="${widened}1"; else widened="${widened}0"; fi
            done
            cp "lock-$widened" Cargo.lock
        "#},
        )?;
        let root = &fixture.project.root;
        std::fs::write(root.join("Cargo.lock"), splitting_lock([false; 3]))?;
        for widened in 0..8_u8 {
            let moved = [widened & 4 != 0, widened & 2 != 0, widened & 1 != 0];
            let name = moved.map(|moved| if moved { '1' } else { '0' });
            std::fs::write(
                root.join(format!("lock-{}", name.iter().collect::<String>())),
                splitting_lock(moved),
            )?;
        }
        let journal = fixture.journal().await?;
        let mut stats = WholeGraphStats::default();
        let mut rejections = PinRejections::new();
        let retained = fixture
            .probe_recording(&journal, culprit_drop, &mut rejections, &mut stats)
            .await?;

        // The probe keeps the one widen that splits nothing.
        let retained = retained.ok_or_else(|| eyre::eyre!("{culprit_drop:?}: pkg002 must land"))?;
        let [pkg000, pkg001, pkg002] = [0, 1, 2].map(|index| fixture.changes.get(index));
        assert!(pkg002.is_some_and(|change| retained.reached(change)));
        assert!(!pkg000.is_some_and(|change| retained.reached(change)));
        assert!(!pkg001.is_some_and(|change| retained.reached(change)));

        // Dropping one culprit per resolve takes a retry per splitting candidate; dropping every
        // culprit of the first resolve takes one.
        assert_eq!(fixture.invocations()?.len(), resolves, "{culprit_drop:?}");
        assert_eq!(stats.joint_retries, resolves - 1, "{culprit_drop:?}");

        // The splitting candidates keep their original requirements for their own attempts.
        let manifest = std::fs::read_to_string(&fixture.project.manifest)?;
        assert!(manifest.contains(r#"pkg000 = "1""#), "{manifest}");
        assert!(manifest.contains(r#"pkg001 = "1""#), "{manifest}");
        assert!(manifest.contains(r#"pkg002 = "2"#), "{manifest}");

        // Each splitting candidate is blamed with its own split as an acceptance-rule violation,
        // and the candidate that landed records nothing.
        for (planned, split) in [(pkg000, "shared0"), (pkg001, "shared1")] {
            let planned = planned.ok_or_else(|| eyre::eyre!("missing planned change"))?;
            let detail = rejections
                .get(&rejection_key(planned))
                .ok_or_else(|| eyre::eyre!("{culprit_drop:?}: no rejection for {planned:?}"))?;
            assert_eq!(
                detail.origin,
                DiagnosticOrigin::Acceptance,
                "{culprit_drop:?}"
            );
            assert!(
                detail.text.contains(split),
                "{culprit_drop:?}: {} blamed with {}",
                planned.package.name,
                detail.text
            );
        }
        assert_eq!(rejections.len(), 2, "{culprit_drop:?}: {rejections:?}");
    }
    Ok(())
}

#[tokio::test]
async fn partial_replay_keeps_only_the_independently_reached_widen() -> eyre::Result<()> {
    let fixture = WidenFixture::new(2, "cp partial.lock Cargo.lock")?;
    let journal = fixture.journal().await?;
    let mut stats = WholeGraphStats::default();
    assert!(fixture.probe(&journal, &mut stats).await?.is_some());
    assert_eq!(fixture.invocations()?.len(), 2);
    assert_eq!(stats.partial_replays_kept, 1);
    let manifest = std::fs::read_to_string(&fixture.project.manifest)?;
    assert!(manifest.contains(r#"pkg000 = "2"#), "{manifest}");
    assert!(manifest.contains(r#"pkg001 = "1""#), "{manifest}");
    Ok(())
}

#[tokio::test]
async fn partial_replay_that_needs_the_discarded_sibling_restores_exact_bytes() -> eyre::Result<()>
{
    let fixture = WidenFixture::new(
        2,
        indoc! {r#"
        if [ "$count" = 1 ]; then
          cp partial.lock Cargo.lock
        else
          grep -q 'pkg001 = "1"' Cargo.toml
          printf '\n# metadata touched the lock\n' >> Cargo.lock
          echo 'error: pkg000 requires the widened pkg001' >&2
          exit 101
        fi
    "#},
    )?;
    let original_manifest = std::fs::read(&fixture.project.manifest)?;
    let original_lock = std::fs::read(fixture.project.root.join("Cargo.lock"))?;
    let journal = fixture.journal().await?;
    let mut stats = WholeGraphStats::default();
    assert!(fixture.probe(&journal, &mut stats).await?.is_none());
    assert_eq!(fixture.invocations()?.len(), 2);
    assert_eq!(stats.partial_replays_discarded, 1);
    assert_eq!(std::fs::read(&fixture.project.manifest)?, original_manifest);
    assert_eq!(
        std::fs::read(fixture.project.root.join("Cargo.lock"))?,
        original_lock
    );
    Ok(())
}

#[tokio::test]
async fn fifty_candidate_partial_probe_uses_two_resolves() -> eyre::Result<()> {
    let fixture = WidenFixture::new(50, "cp partial.lock Cargo.lock")?;
    std::fs::write(
        fixture.project.root.join("partial.lock"),
        WidenFixture::lock(&fixture.changes, 47),
    )?;
    let journal = fixture.journal().await?;
    let mut stats = WholeGraphStats::default();
    assert!(fixture.probe(&journal, &mut stats).await?.is_some());
    assert_eq!(fixture.invocations()?.len(), 2);
    let lock = read_lock(&fixture.project)?;
    for (index, planned) in fixture.changes.iter().enumerate() {
        assert!(lock.has_crates_io_package(
            &planned.package.name,
            if index < 47 { "2.0.0" } else { "1.0.0" }
        ));
    }
    Ok(())
}

#[tokio::test]
async fn interrupted_joint_resolve_propagates_without_replay() -> eyre::Result<()> {
    let fixture = WidenFixture::new(2, r#"kill -TERM "$$""#)?;
    let original_manifest = std::fs::read(&fixture.project.manifest)?;
    let original_lock = std::fs::read(fixture.project.root.join("Cargo.lock"))?;
    let journal = fixture.journal().await?;
    let mut stats = WholeGraphStats::default();
    let err = fixture
        .probe(&journal, &mut stats)
        .await
        .err()
        .ok_or_else(|| eyre::eyre!("signal must terminate the probe"))?;
    assert!(matches!(
        err,
        CoreError::Tool {
            termination: cooldown_core::ToolTermination::Signal(15),
            ..
        }
    ));
    assert_eq!(fixture.invocations()?.len(), 1);
    assert_eq!(stats.joint_full_successes, 0);
    assert_eq!(stats.partial_replays_kept, 0);
    journal.restore()?;
    assert_eq!(std::fs::read(&fixture.project.manifest)?, original_manifest);
    assert_eq!(
        std::fs::read(fixture.project.root.join("Cargo.lock"))?,
        original_lock
    );
    Ok(())
}

#[tokio::test]
async fn local_filesystem_failure_propagates_without_replay() -> eyre::Result<()> {
    let fixture = WidenFixture::new(
        2,
        indoc! {"
        echo 'error: Permission denied reading the registry cache' >&2
        exit 101
    "},
    )?;
    let original_manifest = std::fs::read(&fixture.project.manifest)?;
    let original_lock = std::fs::read(fixture.project.root.join("Cargo.lock"))?;
    let journal = fixture.journal().await?;
    let mut stats = WholeGraphStats::default();
    let err = fixture
        .probe(&journal, &mut stats)
        .await
        .err()
        .ok_or_else(|| eyre::eyre!("local failure must terminate the probe"))?;
    assert!(err.is_local_environment_failure(), "{err:?}");
    assert_eq!(fixture.invocations()?.len(), 1);
    assert_eq!(stats.joint_full_successes, 0);
    journal.restore()?;
    assert_eq!(std::fs::read(&fixture.project.manifest)?, original_manifest);
    assert_eq!(
        std::fs::read(fixture.project.root.join("Cargo.lock"))?,
        original_lock
    );
    Ok(())
}

#[tokio::test]
async fn lock_topology_change_terminates_without_acceptance() -> eyre::Result<()> {
    let fixture = WidenFixture::new(
        2,
        indoc! {"
        mv Cargo.lock foreign.lock
        ln -s foreign.lock Cargo.lock
        echo 'error: joint resolve failed' >&2
        exit 101
    "},
    )?;
    let journal = fixture.journal().await?;
    let mut stats = WholeGraphStats::default();
    let err = fixture
        .probe(&journal, &mut stats)
        .await
        .err()
        .ok_or_else(|| eyre::eyre!("topology change must terminate the probe"))?;
    // The read of Cargo's output refuses a lock that is no longer a regular file.
    assert!(
        matches!(&err, CoreError::Filesystem(detail) if detail.contains("non-regular")),
        "{err:?}"
    );
    assert_eq!(fixture.invocations()?.len(), 1);
    assert_eq!(stats.joint_full_successes, 0);
    assert!(
        std::fs::symlink_metadata(fixture.project.root.join("Cargo.lock"))?
            .file_type()
            .is_symlink()
    );
    Ok(())
}

#[tokio::test]
async fn a_no_op_widen_companion_still_participates_in_the_joint_seed() -> eyre::Result<()> {
    let fixture = WidenFixture::new(2, "cp landed.lock Cargo.lock")?;
    let original = std::fs::read_to_string(&fixture.project.manifest)?;
    std::fs::write(
        &fixture.project.manifest,
        original.replace(r#"pkg001 = "1""#, r#"pkg001 = "2.0.0""#),
    )?;
    let journal = fixture.journal().await?;
    let mut stats = WholeGraphStats::default();
    assert!(fixture.probe(&journal, &mut stats).await?.is_some());
    assert_eq!(fixture.invocations()?.len(), 1);
    assert!(read_lock(&fixture.project)?.has_crates_io_package("pkg001", "2.0.0"));
    Ok(())
}

#[tokio::test]
async fn protected_member_reach_cannot_be_replaced_by_a_disconnected_target_copy()
-> eyre::Result<()> {
    let fixture = WidenFixture::new(2, "cp landed.lock Cargo.lock")?;
    std::fs::write(
        fixture.project.root.join("Cargo.lock"),
        WidenFixture::lock(&fixture.changes, 1),
    )?;
    let protected = Change {
        direct: true,
        members: vec![MemberRef {
            name: "app".to_owned(),
            path: ".".to_owned(),
        }],
        ..fixture.changes.first().expect("protected change").clone()
    };
    // The target remains present globally, while the authored member resolves the old copy.
    let metadata = serde_json::json!({
        "packages": [
            {"id": "app", "name": "app", "version": "0.1.0", "manifest_path": fixture.project.manifest, "dependencies": [{"name": "pkg000", "req": "^1"}]},
            {"id": "old", "name": "pkg000", "version": "1.0.0", "source": crate::lockfile::CRATES_IO_SOURCE},
            {"id": "target", "name": "pkg000", "version": "2.0.0", "source": crate::lockfile::CRATES_IO_SOURCE}
        ],
        "workspace_members": ["app"], "workspace_root": fixture.project.root,
        "resolve": {"nodes": [{"id": "app", "deps": [{"name": "pkg000", "pkg": "old"}]}, {"id": "old", "deps": []}, {"id": "target", "deps": []}]}
    });
    std::fs::write(
        fixture.project.root.join("metadata.json"),
        serde_json::to_vec(&metadata)?,
    )?;
    let original_manifest = std::fs::read(&fixture.project.manifest)?;
    let original_lock = std::fs::read(fixture.project.root.join("Cargo.lock"))?;
    let journal = fixture.journal().await?;
    let mut owned = journal.state_for(&journal)?;
    let candidates = [fixture.changes.last().expect("candidate change")];
    let protected = [&protected];
    let mut stats = WholeGraphStats::default();
    assert!(
        fixture
            .tool
            .joint_widen_probe(
                WidenProbe {
                    project: &fixture.project,
                    plan: &plan_of(&fixture.changes),
                    rewrite: RewriteMode::Auto,
                    candidates: &candidates,
                    protected: &protected,
                    followers: &[],
                    journal: &journal,
                    observer: None
                },
                CulpritDrop::First,
                &mut PinRejections::new(),
                &mut stats,
                &mut owned
            )
            .await?
            .is_none()
    );
    assert_eq!(std::fs::read(&fixture.project.manifest)?, original_manifest);
    assert_eq!(
        std::fs::read(fixture.project.root.join("Cargo.lock"))?,
        original_lock
    );
    assert_eq!(stats.joint_full_successes, 0);
    Ok(())
}

#[tokio::test]
async fn inherited_workspace_constraints_widen_at_the_shared_owner() -> eyre::Result<()> {
    let mut fixture = WidenFixture::new(2, "cp landed.lock Cargo.lock")?;
    std::fs::write(
        &fixture.project.manifest,
        indoc! {r#"
        [workspace]
        members = ["app"]
        [workspace.dependencies]
        pkg000 = "1"
        pkg001 = "1"
    "#},
    )?;
    std::fs::create_dir(fixture.project.root.join("app"))?;
    let member_manifest = fixture.project.root.join("app/Cargo.toml");
    let member_original = indoc! {r#"
        [package]
        name = "app"
        version = "0.1.0"
        [dependencies]
        pkg000.workspace = true
        pkg001.workspace = true
    "#};
    std::fs::write(&member_manifest, member_original)?;
    for planned in &mut fixture.changes {
        planned.members = vec![MemberRef {
            name: "app".to_owned(),
            path: "app".to_owned(),
        }];
    }
    let journal = fixture.journal().await?;
    assert!(
        fixture
            .probe(&journal, &mut WholeGraphStats::default())
            .await?
            .is_some()
    );
    let root = std::fs::read_to_string(&fixture.project.manifest)?;
    assert!(root.contains(r#"pkg000 = "2"#), "{root}");
    assert!(root.contains(r#"pkg001 = "2"#), "{root}");
    assert_eq!(std::fs::read_to_string(member_manifest)?, member_original);
    Ok(())
}

#[tokio::test]
async fn rejected_metadata_restores_removed_and_renamed_follower_entries_and_lock_bytes()
-> eyre::Result<()> {
    let mut fixture = WidenFixture::new(
        2,
        indoc! {r"
            ! grep -q 'pkg000-old =' hack/Cargo.toml
            ! grep -q 'pkg001-old =' hack/Cargo.toml
            grep -q 'pkg001-new =' hack/Cargo.toml
            printf '\n# metadata touched the lock\n' >> Cargo.lock
            echo 'error: joint resolve failed' >&2
            exit 101
        "},
    )?;
    std::fs::write(
        &fixture.project.manifest,
        indoc! {r#"
            [workspace]
            members = ["pkg000", "pkg001", "hack"]
            [workspace.dependencies]
            pkg000 = "1" # Preserve the shared owner's spelling.
            pkg001 = { version = "1", features = ["kept"] }
        "#},
    )?;
    fixture.inherit_members()?;
    std::fs::create_dir(fixture.project.root.join("hack"))?;
    let follower_manifest = fixture.project.root.join("hack/Cargo.toml");
    let follower_original = indoc! {r#"
        [package]
        name = "hack"
        version = "0.1.0"
        ### BEGIN HAKARI SECTION
        [dependencies]
        pkg000-old = { package = "pkg000", version = "=1.0.0" }
        pkg000-new = { package = "pkg000", version = "=2.0.0" }
        pkg001-old = { package = "pkg001", version = "=1.0.0" }
        [build-dependencies]
        pkg001-new = { package = "pkg001", version = "=2.0.0" }
        ### END HAKARI SECTION
    "#};
    std::fs::write(&follower_manifest, follower_original)?;
    let original_manifest = std::fs::read(&fixture.project.manifest)?;
    let original_lock = std::fs::read(fixture.project.root.join("Cargo.lock"))?;
    let candidates: Vec<_> = fixture.changes.iter().collect();
    let followers = [MemberRef {
        name: "hack".to_owned(),
        path: "hack".to_owned(),
    }];
    let journal = fixture.checkpoint(&followers)?;
    let mut owned = journal.state_for(&journal)?;
    let mut stats = WholeGraphStats::default();
    assert!(
        fixture
            .tool
            .joint_widen_probe(
                WidenProbe {
                    project: &fixture.project,
                    plan: &plan_of(&fixture.changes),
                    rewrite: RewriteMode::Auto,
                    candidates: &candidates,
                    protected: &[],
                    followers: &followers,
                    journal: &journal,
                    observer: None
                },
                CulpritDrop::First,
                &mut PinRejections::new(),
                &mut stats,
                &mut owned
            )
            .await?
            .is_none()
    );
    assert_eq!(std::fs::read(&fixture.project.manifest)?, original_manifest);
    assert_eq!(
        std::fs::read(fixture.project.root.join("Cargo.lock"))?,
        original_lock
    );
    assert_eq!(
        std::fs::read_to_string(follower_manifest)?,
        follower_original
    );
    for file in journal.files() {
        assert_eq!(
            std::fs::read(fixture.project.root.join(file.path()))?.as_slice(),
            file.contents().expect("captured file")
        );
    }
    assert!(fixture.tool.refused_alone.lock().is_empty());
    assert_eq!(fixture.invocations()?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn whole_graph_keeps_forty_seven_landings_and_three_original_manifests_with_details()
-> eyre::Result<()> {
    let mut fixture = WidenFixture::new(
        50,
        indoc! {r#"
        if [ "$1" = update ]; then
          shift
          name=''
          while [ "$#" -gt 0 ]; do
            if [ "$1" = -p ]; then shift; name="${1##*#}"; name="${name%@*}"; fi
            shift
          done
          printf 'error: failed to select a version for the requirement `%s = "1"`\n' "$name" >&2
          echo 'required by package `holder v1.0.0`' >&2
          exit 101
        fi
        if grep -q 'pkg000 = "2' Cargo.toml; then
          if [ ! -f widened-at ]; then cp invocations widened-at; fi
          cp partial.lock Cargo.lock
        else
          cp original.lock Cargo.lock
        fi
    "#},
    )?;
    std::fs::write(
        fixture.project.root.join("original.lock"),
        WidenFixture::lock(&fixture.changes, 0),
    )?;
    std::fs::write(
        fixture.project.root.join("partial.lock"),
        WidenFixture::lock(&fixture.changes, 47),
    )?;
    fixture.add_held_members(47)?;
    let journal = fixture.journal().await?;
    let plan = Plan {
        changes: fixture.changes.clone(),
        rewrite: RewriteMode::Auto,
        ..Plan::default()
    };
    let rejections = fixture
        .tool
        .whole_graph_resolve(&fixture.project, &plan, &journal, None)
        .await?;
    let lock = read_lock(&fixture.project)?;
    let report = fixture.report(&rejections)?;
    assert_eq!(report.applied.len(), 47);
    assert_eq!(report.skipped.len(), 3);
    assert!(report.skipped.iter().all(|skipped| {
        skipped.reason == SkipReason::ResolverConflict
            && skipped
                .detail
                .as_ref()
                .is_some_and(|detail| detail.contains("holder"))
    }));
    for (index, planned) in fixture.changes.iter().enumerate() {
        assert!(lock.has_crates_io_package(
            &planned.package.name,
            if index < 47 { "2.0.0" } else { "1.0.0" }
        ));
        if index >= 47 {
            fixture.assert_held_manifest(planned)?;
            let detail = rejections
                .get(&rejection_key(planned))
                .map(|detail| &detail.text)
                .expect("hopeless candidate detail");
            assert!(detail.contains(&planned.package.name), "{detail:?}");
        }
    }
    let initial = std::fs::read_to_string(fixture.project.root.join("widened-at"))?
        .lines()
        .count()
        .saturating_sub(1);
    let invocations = fixture.invocations()?;
    let widening_metadata = invocations
        .iter()
        .skip(initial)
        .filter(|arguments| arguments.starts_with("metadata "))
        .count();
    // Two resolves land the 47; three individual retries and two probes finish held candidates.
    // The next widen round reuses those three exact-input rejections.
    assert_eq!(widening_metadata, 4);
    assert_eq!(invocations.len() - initial, 7);
    let pins: Vec<_> = invocations
        .iter()
        .skip(initial)
        .filter(|arguments| arguments.starts_with("update "))
        .collect();
    assert_eq!(pins.len(), 3);
    for name in ["pkg047@", "pkg048@", "pkg049@"] {
        assert_eq!(
            pins.iter()
                .filter(|arguments| arguments.contains(name))
                .count(),
            1
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_dependent_partial_replay_returns_to_the_per_change_loop() -> eyre::Result<()> {
    let fixture = WidenFixture::new(
        2,
        indoc! {r#"
        if [ "$1" = update ]; then
          echo 'error: failed to select a version for the requirement `pkg000 = "1"`' >&2
          echo 'required by package `holder v1.0.0`' >&2
          exit 101
        fi
        if grep -q 'pkg000 = "2' Cargo.toml && grep -q 'pkg001 = "2' Cargo.toml; then
          cp invocations widened-at
          cp partial.lock Cargo.lock
        elif grep -q 'pkg000 = "2' Cargo.toml; then
          printf '\n# failed replay changed the lock\n' >> Cargo.lock
          echo 'error: pkg000 requires the widened pkg001' >&2
          exit 101
        else
          cp original.lock Cargo.lock
        fi
    "#},
    )?;
    let original_manifest = std::fs::read(&fixture.project.manifest)?;
    let original_lock = std::fs::read(fixture.project.root.join("Cargo.lock"))?;
    std::fs::write(fixture.project.root.join("original.lock"), &original_lock)?;
    let journal = fixture.journal().await?;
    let plan = Plan {
        changes: fixture.changes.clone(),
        rewrite: RewriteMode::Auto,
        ..Plan::default()
    };
    let rejections = fixture
        .tool
        .whole_graph_resolve(&fixture.project, &plan, &journal, None)
        .await?;
    assert_eq!(rejections.len(), 2);
    assert_eq!(std::fs::read(&fixture.project.manifest)?, original_manifest);
    assert_eq!(
        std::fs::read(fixture.project.root.join("Cargo.lock"))?,
        original_lock
    );
    let initial = std::fs::read_to_string(fixture.project.root.join("widened-at"))?
        .lines()
        .count();
    assert!(
        fixture
            .invocations()?
            .iter()
            .skip(initial)
            .filter(|arguments| arguments.starts_with("update "))
            .count()
            >= 2
    );
    Ok(())
}

#[tokio::test]
async fn a_seeded_third_version_is_discarded_and_restored() -> eyre::Result<()> {
    let mut fixture = WidenFixture::new(2, "cp third.lock Cargo.lock")?;
    // The manifest declares both crates; an undeclared crate on a third line was superseded.
    for planned in &mut fixture.changes {
        planned.direct = true;
    }
    std::fs::write(
        fixture.project.root.join("third.lock"),
        WidenFixture::lock(&fixture.changes, 2).replace("2.0.0", "3.0.0"),
    )?;
    let original_manifest = std::fs::read(&fixture.project.manifest)?;
    let original_lock = std::fs::read(fixture.project.root.join("Cargo.lock"))?;
    let journal = fixture.journal().await?;
    let mut stats = WholeGraphStats::default();
    assert!(fixture.probe(&journal, &mut stats).await?.is_none());
    // The acceptance rule names the first drifted candidate, and the other resolves once more
    // without it.
    assert_eq!(fixture.invocations()?.len(), 2);
    assert_eq!(std::fs::read(&fixture.project.manifest)?, original_manifest);
    assert_eq!(
        std::fs::read(fixture.project.root.join("Cargo.lock"))?,
        original_lock
    );
    assert_eq!(stats.joint_full_successes, 0);
    Ok(())
}

/// Cargo never writes a manifest, so one that appears while a Cargo command runs is someone
/// else's: the probe stops with a conflict and keeps it rather than restoring over it.
#[tokio::test]
async fn a_manifest_created_while_cargo_runs_stops_the_probe_and_is_kept() -> eyre::Result<()> {
    let mut fixture = WidenFixture::new(
        1,
        indoc! {r#"
        printf '[package]\nname = "created"\n' > missing/Cargo.toml
        echo 'error: joint resolve failed' >&2
        exit 101
    "#},
    )?;
    std::fs::create_dir(fixture.project.root.join("missing"))?;
    fixture.changes.first_mut().expect("candidate").members = vec![MemberRef {
        name: "created".to_owned(),
        path: "missing".to_owned(),
    }];
    let journal = fixture.journal().await?;
    let mut stats = WholeGraphStats::default();
    let err = fixture
        .probe(&journal, &mut stats)
        .await
        .err()
        .ok_or_else(|| eyre::eyre!("a manifest Cargo cannot have written must stop the probe"))?;
    assert!(
        matches!(&err, CoreError::LockConflict(detail) if detail.contains("missing/Cargo.toml")),
        "{err:?}"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.project.root.join("missing/Cargo.toml"))?,
        indoc! {r#"
            [package]
            name = "created"
        "#}
    );
    assert_eq!(fixture.invocations()?.len(), 1);
    Ok(())
}

/// A manifest write that fails midway through an apply's widen leaves the apply's state
/// expecting exactly the writes that landed, so the rollback against the state the apply hands
/// back restores the widen that did land.
#[tokio::test]
async fn a_write_failure_midway_through_an_apply_is_rolled_back_with_the_state_it_returns()
-> eyre::Result<()> {
    let mut fixture = WidenFixture::new(2, "cp landed.lock Cargo.lock")?;
    fixture.add_held_members(0)?;
    let first = fixture.project.root.join("pkg000/Cargo.toml");
    let second = fixture.project.root.join("pkg001");
    let first_original = std::fs::read(&first)?;
    let second_original = std::fs::read(second.join("Cargo.toml"))?;
    // Every requirement is widened before any pin, so the first member's widen lands and the
    // second's directory cannot take the replacement of its manifest.
    let plan = Plan {
        changes: fixture.changes.clone(),
        rewrite: RewriteMode::Always,
        ..Plan::default()
    };
    std::fs::set_permissions(&second, std::fs::Permissions::from_mode(0o555))?;
    let applied = apply_attempt(&fixture.tool, &fixture.project, &plan, &Unobserved).await;
    std::fs::set_permissions(&second, std::fs::Permissions::from_mode(0o755))?;
    let applied = applied?;

    // The failure ends the apply before Cargo runs, with the first widen on disk.
    assert!(
        matches!(applied.report, Err(CoreError::Filesystem(_))),
        "{:?}",
        applied.report
    );
    assert_ne!(std::fs::read(&first)?, first_original);
    assert_eq!(fixture.invocations()?, [] as [String; 0]);
    // The state handed back expects that widen, so the rollback restores it.
    applied
        .mutation
        .journal()
        .restore_if_unchanged(&applied.postimage)?;
    assert_eq!(std::fs::read(&first)?, first_original);
    assert_eq!(std::fs::read(second.join("Cargo.toml"))?, second_original);
    Ok(())
}

#[tokio::test]
async fn duplicate_lock_moves_keep_each_members_independent_reach_obligation() -> eyre::Result<()> {
    let mut fixture = WidenFixture::new(1, "cp landed.lock Cargo.lock")?;
    let original = fixture.changes.first().expect("candidate").clone();
    fixture.changes.clear();
    let mut packages = Vec::new();
    let mut nodes = Vec::new();
    let mut workspace_members = Vec::new();
    for member in ["app-a", "app-b"] {
        std::fs::create_dir(fixture.project.root.join(member))?;
        let manifest = fixture.project.root.join(member).join("Cargo.toml");
        std::fs::write(
            &manifest,
            formatdoc! {r#"
            [package]
            name = "{member}"
            version = "0.1.0"
            [dependencies]
            pkg000 = "1"
        "#},
        )?;
        fixture.changes.push(Change {
            direct: true,
            members: vec![MemberRef {
                name: member.to_owned(),
                path: member.to_owned(),
            }],
            ..original.clone()
        });
        packages.push(serde_json::json!({"id": member, "name": member, "version": "0.1.0", "manifest_path": manifest, "dependencies": [{"name": "pkg000", "req": "^1"}]}));
        nodes.push(serde_json::json!({"id": member, "deps": [{"name": "pkg000", "pkg": if member == "app-a" { "target" } else { "old" }}]}));
        workspace_members.push(member);
    }
    packages.push(serde_json::json!({"id": "old", "name": "pkg000", "version": "1.0.0", "source": crate::lockfile::CRATES_IO_SOURCE}));
    packages.push(serde_json::json!({"id": "target", "name": "pkg000", "version": "2.0.0", "source": crate::lockfile::CRATES_IO_SOURCE}));
    nodes.push(serde_json::json!({"id": "old", "deps": []}));
    nodes.push(serde_json::json!({"id": "target", "deps": []}));
    std::fs::write(
        fixture.project.root.join("metadata.json"),
        serde_json::to_vec(
            &serde_json::json!({"packages": packages, "workspace_members": workspace_members, "workspace_root": fixture.project.root, "resolve": {"nodes": nodes}}),
        )?,
    )?;
    let member_original = std::fs::read(fixture.project.root.join("app-b/Cargo.toml"))?;
    let journal = fixture.journal().await?;
    let mut stats = WholeGraphStats::default();
    assert!(fixture.probe(&journal, &mut stats).await?.is_some());
    assert_eq!(stats.joint_full_successes, 0);
    assert_eq!(stats.partial_replays_kept, 1);
    assert_eq!(fixture.invocations()?.len(), 2);
    assert_eq!(
        std::fs::read(fixture.project.root.join("app-b/Cargo.toml"))?,
        member_original
    );
    assert!(
        std::fs::read_to_string(fixture.project.root.join("app-a/Cargo.toml"))?
            .contains(r#"pkg000 = "2"#)
    );
    Ok(())
}

#[tokio::test]
async fn a_joint_filesystem_failure_after_one_widen_stops_before_resolving() -> eyre::Result<()> {
    let mut fixture = WidenFixture::new(2, "cp landed.lock Cargo.lock")?;
    fixture.add_held_members(0)?;
    let first = fixture.project.root.join("pkg000/Cargo.toml");
    let second = fixture.project.root.join("pkg001");
    let original = std::fs::read(&first)?;
    let journal = fixture.journal().await?;
    // The first write succeeds; the second candidate's directory cannot take the replacement of
    // its manifest.
    std::fs::set_permissions(&second, std::fs::Permissions::from_mode(0o555))?;
    let mut stats = WholeGraphStats::default();
    let err = fixture
        .probe(&journal, &mut stats)
        .await
        .err()
        .ok_or_else(|| eyre::eyre!("read-only candidate directory must terminate the probe"));
    std::fs::set_permissions(&second, std::fs::Permissions::from_mode(0o755))?;
    let err = err?;
    assert!(matches!(err, CoreError::Filesystem(_)), "{err:?}");
    assert_ne!(std::fs::read(&first)?, original);
    assert_eq!(fixture.invocations()?, [] as [String; 0]);
    assert_eq!(stats.joint_full_successes, 0);
    assert_eq!(stats.partial_replays_kept, 0);
    // Fatal errors unwind to the outer journal, without a rejected probe replay.
    journal.restore()?;
    for file in journal.files() {
        assert_eq!(
            std::fs::read(fixture.project.root.join(file.path()))?.as_slice(),
            file.contents().expect("captured file")
        );
    }
    Ok(())
}

fn lock_with_selected_targets(changes: &[Change], targets: &[&str]) -> String {
    let mut lock = String::from("version = 4\n\n");
    for planned in changes {
        let name = &planned.package.name;
        let version = if targets.contains(&name.as_str()) {
            "2.0.0"
        } else {
            "1.0.0"
        };
        let _ = writedoc! {lock, r#"
            [[package]]
            name = "{name}"
            version = "{version}"
            source = "registry+https://github.com/rust-lang/crates.io-index"

        "#};
    }
    lock
}

#[tokio::test]
async fn singleton_after_partial_replay_cannot_displace_retained_or_earlier_targets()
-> eyre::Result<()> {
    let mut fixture = WidenFixture::new(
        3,
        indoc! {r#"
        if [ "$1" = update ]; then
          if grep -q 'pkg001 = "2' Cargo.toml && grep -q 'pkg000 = "2' Cargo.toml; then
            cp displaced.lock Cargo.lock
            touch singleton-displaced
            exit 0
          fi
          echo 'error: failed to select a version for the requirement `pkg001 = "1"`' >&2
          echo 'required by package `holder v1.0.0`' >&2
          exit 101
        fi
        if grep -q 'pkg000 = "2' Cargo.toml; then
          cp retained.lock Cargo.lock
        else
          echo 'error: original requirements reject the seed' >&2
          exit 101
        fi
    "#},
    )?;
    fixture.tool = fixture.tool.with_rejection_memo(false);
    // pkg002 was reached before widening; pkg000 lands through the partial replay.
    std::fs::write(
        fixture.project.root.join("Cargo.lock"),
        lock_with_selected_targets(&fixture.changes, &["pkg002"]),
    )?;
    std::fs::write(
        fixture.project.root.join("retained.lock"),
        lock_with_selected_targets(&fixture.changes, &["pkg000", "pkg002"]),
    )?;
    std::fs::write(
        fixture.project.root.join("displaced.lock"),
        lock_with_selected_targets(&fixture.changes, &["pkg001"]),
    )?;
    let journal = fixture.journal().await?;
    let plan = Plan {
        changes: fixture.changes.clone(),
        rewrite: RewriteMode::Auto,
        ..Default::default()
    };
    let rejections = fixture
        .tool
        .whole_graph_resolve(&fixture.project, &plan, &journal, None)
        .await?;
    assert!(fixture.project.root.join("singleton-displaced").exists());
    let lock = read_lock(&fixture.project)?;
    assert!(lock.has_crates_io_package("pkg000", "2.0.0"));
    assert!(lock.has_crates_io_package("pkg002", "2.0.0"));
    assert!(lock.has_crates_io_package("pkg001", "1.0.0"));
    let manifest = std::fs::read_to_string(&fixture.project.manifest)?;
    assert!(manifest.contains(r#"pkg000 = "2"#), "{manifest}");
    assert!(manifest.contains(r#"pkg001 = "1""#), "{manifest}");
    assert_eq!(fixture.report(&rejections)?.applied.len(), 2);
    Ok(())
}

#[tokio::test]
async fn no_op_end_round_pin_cannot_displace_retained_or_earlier_targets() -> eyre::Result<()> {
    let mut fixture = WidenFixture::new(
        4,
        indoc! {r#"
        if [ "$1" = update ]; then
          case "$*" in
            *pkg002@*)
              if grep -q 'pkg000 = "2' Cargo.toml; then
                cp displaced.lock Cargo.lock
                touch no-op-displaced
                exit 0
              fi
              ;;
          esac
          echo 'error: failed to select a version for the requirement `pkg001 = "1"`' >&2
          echo 'required by package `holder v1.0.0`' >&2
          exit 101
        fi
        if grep -q 'pkg000 = "2' Cargo.toml; then
          cp retained.lock Cargo.lock
        else
          echo 'error: original requirements reject the seed' >&2
          exit 101
        fi
    "#},
    )?;
    fixture.tool = fixture.tool.with_rejection_memo(false);
    // pkg002 already admits its target, so its singleton widening is a no-op.
    let manifest = std::fs::read_to_string(&fixture.project.manifest)?
        .replace(r#"pkg002 = "1""#, r#"pkg002 = "2""#);
    std::fs::write(&fixture.project.manifest, manifest)?;
    std::fs::write(
        fixture.project.root.join("Cargo.lock"),
        lock_with_selected_targets(&fixture.changes, &["pkg003"]),
    )?;
    std::fs::write(
        fixture.project.root.join("retained.lock"),
        lock_with_selected_targets(&fixture.changes, &["pkg000", "pkg003"]),
    )?;
    std::fs::write(
        fixture.project.root.join("displaced.lock"),
        lock_with_selected_targets(&fixture.changes, &["pkg002"]),
    )?;
    let journal = fixture.journal().await?;
    let plan = Plan {
        changes: fixture.changes.clone(),
        rewrite: RewriteMode::Auto,
        ..Default::default()
    };
    let rejections = fixture
        .tool
        .whole_graph_resolve(&fixture.project, &plan, &journal, None)
        .await?;
    assert!(fixture.project.root.join("no-op-displaced").exists());
    let lock = read_lock(&fixture.project)?;
    assert!(lock.has_crates_io_package("pkg000", "2.0.0"));
    assert!(lock.has_crates_io_package("pkg003", "2.0.0"));
    assert!(lock.has_crates_io_package("pkg001", "1.0.0"));
    assert!(lock.has_crates_io_package("pkg002", "1.0.0"));
    let manifest = std::fs::read_to_string(&fixture.project.manifest)?;
    assert!(manifest.contains(r#"pkg000 = "2"#), "{manifest}");
    assert!(manifest.contains(r#"pkg001 = "1""#), "{manifest}");
    assert!(manifest.contains(r#"pkg002 = "2""#), "{manifest}");
    assert_eq!(fixture.report(&rejections)?.applied.len(), 2);
    Ok(())
}

#[tokio::test]
async fn rejected_singleton_restores_bytes_permissions_and_absent_member_manifest()
-> eyre::Result<()> {
    let mut fixture = WidenFixture::new(
        1,
        indoc! {r#"
        printf '\n# cargo touched the lock\n' >> Cargo.lock
        chmod 600 Cargo.lock
        echo 'error: failed to select a version for the requirement `pkg000 = "1"`' >&2
        echo 'required by package `holder v1.0.0`' >&2
        exit 101
    "#},
    )?;
    std::fs::create_dir(fixture.project.root.join("missing"))?;
    fixture
        .changes
        .first_mut()
        .ok_or_else(|| eyre::eyre!("candidate"))?
        .members = [("app", "."), ("created", "missing")]
        .map(|(name, path)| MemberRef {
            name: name.to_owned(),
            path: path.to_owned(),
        })
        .to_vec();
    let lock = fixture.project.root.join("Cargo.lock");
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o640))?;
    let original_manifest = std::fs::read(&fixture.project.manifest)?;
    let original_lock = std::fs::read(&lock)?;
    let journal = fixture.journal().await?;
    let mut owned = journal.state_for(&journal)?;
    let planned = fixture
        .changes
        .first()
        .ok_or_else(|| eyre::eyre!("candidate"))?;
    let result = fixture
        .tool
        .tentative_widen_logged(
            WidenProbe {
                project: &fixture.project,
                plan: &plan_of(&fixture.changes),
                rewrite: RewriteMode::Auto,
                candidates: &[planned],
                protected: &[],
                followers: &[],
                journal: &journal,
                observer: None,
            },
            planned,
            &mut PinRejections::new(),
            &mut MemoStats::default(),
            &mut owned,
        )
        .await?;
    assert!(matches!(result, TentativeWiden::Rejected));
    // A rejected singleton restores the same byte checkpoint as a joint probe: the widened
    // manifest, and the lock Cargo rewrote before it failed, with its permissions.
    assert_eq!(std::fs::read(&fixture.project.manifest)?, original_manifest);
    assert_eq!(std::fs::read(&lock)?, original_lock);
    assert_eq!(
        std::fs::metadata(&lock)?.permissions().mode() & 0o777,
        0o640
    );
    assert!(!fixture.project.root.join("missing/Cargo.toml").exists());
    assert_eq!(fixture.invocations()?.len(), 1);
    Ok(())
}

fn singleton_displacement_fixture() -> eyre::Result<WidenFixture> {
    let mut fixture = WidenFixture::new(
        2,
        indoc! {r#"
        if [ "$1" = update ]; then
          echo 'error: failed to select a version for the requirement `pkg001 = "1"`' >&2
          echo 'required by package `holder v1.0.0`' >&2
          exit 101
        fi
        cp displaced.lock Cargo.lock
    "#},
    )?;
    for planned in &mut fixture.changes {
        planned.direct = true;
        planned.members = vec![MemberRef {
            name: "app".to_owned(),
            path: ".".to_owned(),
        }];
    }
    let original_manifest = std::fs::read_to_string(&fixture.project.manifest)?
        .replace(r#"pkg000 = "1""#, r#"pkg000 = "2""#);
    std::fs::write(&fixture.project.manifest, &original_manifest)?;
    let original_lock = lock_with_selected_targets(&fixture.changes, &["pkg000"]);
    std::fs::write(fixture.project.root.join("Cargo.lock"), &original_lock)?;
    std::fs::write(
        fixture.project.root.join("displaced.lock"),
        lock_with_selected_targets(&fixture.changes, &["pkg001"]),
    )?;
    // Metadata can land B despite its rejected precise pin, while moving A back to its old copy.
    let metadata = serde_json::json!({
        "packages": [
            {"id": "app", "name": "app", "version": "0.1.0", "manifest_path": fixture.project.manifest,
             "dependencies": [{"name": "pkg000", "req": "^2"}, {"name": "pkg001", "req": "^2"}]},
            {"id": "old-a", "name": "pkg000", "version": "1.0.0", "source": crate::lockfile::CRATES_IO_SOURCE},
            {"id": "target-b", "name": "pkg001", "version": "2.0.0", "source": crate::lockfile::CRATES_IO_SOURCE}
        ],
        "workspace_members": ["app"], "workspace_root": fixture.project.root,
        "resolve": {"nodes": [
            {"id": "app", "deps": [{"name": "pkg000", "pkg": "old-a"}, {"name": "pkg001", "pkg": "target-b"}]},
            {"id": "old-a", "deps": []}, {"id": "target-b", "deps": []}
        ]}
    });
    std::fs::write(
        fixture.project.root.join("metadata.json"),
        serde_json::to_vec(&metadata)?,
    )?;
    Ok(fixture)
}

#[tokio::test]
async fn protected_displacement_does_not_memoize_a_candidate_only_widen_rejection()
-> eyre::Result<()> {
    let fixture = singleton_displacement_fixture()?;
    let original_manifest = std::fs::read_to_string(&fixture.project.manifest)?;
    let original_lock = std::fs::read_to_string(fixture.project.root.join("Cargo.lock"))?;
    let journal = fixture.journal().await?;
    let mut owned = journal.state_for(&journal)?;
    let protected = fixture
        .changes
        .first()
        .ok_or_else(|| eyre::eyre!("protected candidate"))?;
    let candidate = fixture
        .changes
        .last()
        .ok_or_else(|| eyre::eyre!("widen candidate"))?;
    let mut stats = MemoStats::default();
    let mut rejections = PinRejections::new();
    let first = fixture
        .tool
        .tentative_widen_logged(
            WidenProbe {
                project: &fixture.project,
                plan: &plan_of(&fixture.changes),
                rewrite: RewriteMode::Auto,
                candidates: &[candidate],
                protected: &[protected],
                followers: &[],
                journal: &journal,
                observer: None,
            },
            candidate,
            &mut rejections,
            &mut stats,
            &mut owned,
        )
        .await?;
    assert!(matches!(first, TentativeWiden::Rejected));
    assert_eq!(fixture.invocations()?.len(), 2);
    assert_eq!(
        std::fs::read_to_string(&fixture.project.manifest)?,
        original_manifest
    );
    assert_eq!(
        std::fs::read_to_string(fixture.project.root.join("Cargo.lock"))?,
        original_lock
    );

    // The exact same inputs are viable when retaining A is no longer an obligation: neither
    // protected nor planned.
    let second = fixture
        .tool
        .tentative_widen_logged(
            WidenProbe {
                project: &fixture.project,
                plan: &plan_of(std::slice::from_ref(candidate)),
                rewrite: RewriteMode::Auto,
                candidates: &[candidate],
                protected: &[],
                followers: &[],
                journal: &journal,
                observer: None,
            },
            candidate,
            &mut rejections,
            &mut stats,
            &mut owned,
        )
        .await?;
    match second {
        TentativeWiden::Landed(evidence) => {
            assert!(evidence.reached(candidate));
            assert!(!evidence.reached(protected));
        }
        TentativeWiden::Unchanged | TentativeWiden::Rejected => {
            eyre::bail!("unprotected retry must resolve and land the candidate");
        }
    }
    let invocations = fixture.invocations()?;
    assert_eq!(invocations.len(), 3);
    assert!(
        invocations
            .last()
            .is_some_and(|arguments| arguments.starts_with("metadata "))
    );
    // Only the legitimate inner precise rejection is reused; both outer widen lookups miss.
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.misses, 3);
    Ok(())
}

#[tokio::test]
async fn transitive_widen_memo_does_not_skip_a_later_member_metadata_mode() -> eyre::Result<()> {
    let fixture = WidenFixture::new(
        2,
        indoc! {r#"
        echo 'error: failed to select a version for the requirement `pkg001 = "1"`' >&2
        echo 'required by package `holder v1.0.0`' >&2
        exit 101
    "#},
    )?;
    std::fs::write(
        fixture.project.root.join("Cargo.lock"),
        lock_with_selected_targets(&fixture.changes, &["pkg000"]),
    )?;
    let journal = fixture.journal().await?;
    let mut owned = journal.state_for(&journal)?;
    let original_manifest = std::fs::read(&fixture.project.manifest)?;
    let original_lock = std::fs::read(fixture.project.root.join("Cargo.lock"))?;
    let candidate = fixture
        .changes
        .last()
        .ok_or_else(|| eyre::eyre!("candidate"))?;
    let protected = Change {
        direct: true,
        members: vec![MemberRef {
            name: "app".to_owned(),
            path: ".".to_owned(),
        }],
        ..fixture
            .changes
            .first()
            .ok_or_else(|| eyre::eyre!("protected candidate"))?
            .clone()
    };
    let mut stats = MemoStats::default();
    for protected in [&[][..], &[&protected][..]] {
        let result = fixture
            .tool
            .tentative_widen_logged(
                WidenProbe {
                    project: &fixture.project,
                    plan: &plan_of(&fixture.changes),
                    rewrite: RewriteMode::Auto,
                    candidates: &[candidate],
                    protected,
                    followers: &[],
                    journal: &journal,
                    observer: None,
                },
                candidate,
                &mut PinRejections::new(),
                &mut stats,
                &mut owned,
            )
            .await?;
        assert!(matches!(result, TentativeWiden::Rejected));
        assert_eq!(std::fs::read(&fixture.project.manifest)?, original_manifest);
        assert_eq!(
            std::fs::read(fixture.project.root.join("Cargo.lock"))?,
            original_lock
        );
    }
    // The original transitive rejection skips metadata; the changed mode must run it.
    let invocations = fixture.invocations()?;
    assert_eq!(invocations.len(), 2);
    assert!(
        invocations
            .first()
            .is_some_and(|arguments| arguments.starts_with("update "))
    );
    assert!(
        invocations
            .last()
            .is_some_and(|arguments| arguments.starts_with("metadata "))
    );
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.misses, 3);
    Ok(())
}

#[tokio::test]
async fn composite_widen_transport_failures_disqualify_the_outer_rejection() -> eyre::Result<()> {
    for update_transport in [true, false] {
        let mut fixture = WidenFixture::new(
            1,
            indoc! {r#"
            if [ "$1" = update ]; then
              if [ -f update-transport ]; then
                echo 'error: failed to download config.json' >&2
                echo 'Caused by: Could not resolve host: index.crates.io' >&2
              else
                echo 'error: failed to select a version for the requirement `pkg000 = "1"`' >&2
                echo 'required by package `holder v1.0.0`' >&2
              fi
              exit 101
            fi
            if [ -f metadata-transport ]; then
              rm metadata-transport
              echo 'error: failed to download config.json' >&2
              echo 'Caused by: Could not resolve host: index.crates.io' >&2
              exit 101
            fi
            if [ -f update-transport ]; then
              echo 'error: failed to select a version for the requirement `pkg000 = "1"`' >&2
              echo 'required by package `holder v1.0.0`' >&2
              exit 101
            fi
        "#},
        )?;
        let marker = if update_transport {
            "update-transport"
        } else {
            "metadata-transport"
        };
        std::fs::write(fixture.project.root.join(marker), "")?;
        let candidate = fixture
            .changes
            .first_mut()
            .ok_or_else(|| eyre::eyre!("candidate"))?;
        candidate.direct = true;
        candidate.members = vec![MemberRef {
            name: "app".to_owned(),
            path: ".".to_owned(),
        }];
        let journal = fixture.journal().await?;
        let mut owned = journal.state_for(&journal)?;
        let candidate = fixture
            .changes
            .first()
            .ok_or_else(|| eyre::eyre!("candidate"))?;
        let original_manifest = std::fs::read(&fixture.project.manifest)?;
        let original_lock = std::fs::read(fixture.project.root.join("Cargo.lock"))?;
        let mut stats = MemoStats::default();
        for _ in 0..2 {
            let result = fixture
                .tool
                .tentative_widen_logged(
                    WidenProbe {
                        project: &fixture.project,
                        plan: &plan_of(&fixture.changes),
                        rewrite: RewriteMode::Auto,
                        candidates: &[candidate],
                        protected: &[],
                        followers: &[],
                        journal: &journal,
                        observer: None,
                    },
                    candidate,
                    &mut PinRejections::new(),
                    &mut stats,
                    &mut owned,
                )
                .await?;
            assert!(matches!(result, TentativeWiden::Rejected));
            assert_eq!(std::fs::read(&fixture.project.manifest)?, original_manifest);
            assert_eq!(
                std::fs::read(fixture.project.root.join("Cargo.lock"))?,
                original_lock
            );
        }
        let invocations = fixture.invocations()?;
        let updates = invocations
            .iter()
            .filter(|arguments| arguments.starts_with("update "))
            .count();
        let metadata = invocations
            .iter()
            .filter(|arguments| arguments.starts_with("metadata "))
            .count();
        assert_eq!(metadata, 2);
        assert_eq!(updates, if update_transport { 2 } else { 1 });
        // A resolver rejection cannot erase the earlier transport failure's disqualification.
        assert_eq!(stats.hits, usize::from(!update_transport));
    }
    Ok(())
}

/// A refused in-range pin leaves an admitting requirement alone in the default mode, even when
/// raising the floor would let Cargo land it, so other projects that resolve the manifest keep
/// their locks; `--rewrite` still normalizes it.
#[tokio::test]
async fn a_refused_in_range_pin_raises_its_requirement_only_under_rewrite() -> eyre::Result<()> {
    for (rewrite, requirement, landed) in [
        (RewriteMode::Auto, r#"pkg000 = "1""#, false),
        (RewriteMode::Always, r#"pkg000 = "1.5.0""#, true),
    ] {
        // Only a raised floor lets Cargo re-resolve the target; every pin and seed is refused.
        let mut fixture = WidenFixture::new(
            1,
            indoc! {r#"
            if grep -q 'pkg000 = "1.5.0"' Cargo.toml; then
              cp raised.lock Cargo.lock
            else
              echo 'error: failed to select a version for `pkg000`.' >&2
              exit 101
            fi
        "#},
        )?;
        for planned in &mut fixture.changes {
            planned.to = Version::new("1.5.0");
        }
        std::fs::write(
            fixture.project.root.join("raised.lock"),
            WidenFixture::lock(&fixture.changes, 0).replace("1.0.0", "1.5.0"),
        )?;
        let journal = fixture.journal().await?;
        let plan = Plan {
            changes: fixture.changes.clone(),
            rewrite,
            ..Plan::default()
        };

        let rejections = fixture
            .tool
            .whole_graph_resolve(&fixture.project, &plan, &journal, None)
            .await?;

        let manifest = std::fs::read_to_string(&fixture.project.manifest)?;
        assert!(manifest.contains(requirement), "{rewrite:?}: {manifest}");
        assert_eq!(
            read_lock(&fixture.project)?.has_crates_io_package("pkg000", "1.5.0"),
            landed,
            "{rewrite:?}: {rejections:?}"
        );
    }
    Ok(())
}

/// A per-change widen of `pkg000` whose precise pin Cargo refuses for `holder` and whose widened
/// resolve binds `app`'s own `pkg000` past the target on the target's line.
struct OvershootCase {
    /// The requirement `app` declares, which does not admit the target.
    requirement: &'static str,
    target: &'static str,
    /// The version the widened resolve binds `app`'s `pkg000` at.
    overshoot: &'static str,
    /// The version `holder` binds after the widened resolve, which pinning `app`'s copy back
    /// leaves alone.
    holder: &'static str,
}

impl OvershootCase {
    /// The issue #166 shape: `holder` requires `pkg000 = ">=0.9, <1.1"`, so the widened resolve
    /// moves it to the 0.9 line `app` already binds through a renamed declaration, and the 1.x
    /// line keeps one version.
    const SAME_LINE: Self = Self {
        requirement: "~1.0",
        target: "1.1.0",
        overshoot: "1.3.0",
        holder: "0.9.0",
    };

    /// The issue #156 shape: `holder` requires `pkg000 = "^1"`, so `app`'s target on line 2 forks
    /// `pkg000` beside the line 1 `holder` retains.
    const NEW_LINE: Self = Self {
        requirement: "1",
        target: "2.0.0",
        overshoot: "2.1.0",
        holder: "1.0.0",
    };

    fn fixture(&self) -> eyre::Result<WidenFixture> {
        let Self {
            requirement,
            target,
            overshoot,
            holder,
        } = self;
        // Only the pin back of `app`'s copy lands, unless a `refuse-pin-back` file makes Cargo
        // refuse that too; a locked read leaves the lock alone.
        let mut fixture = WidenFixture::new(
            1,
            &formatdoc! {r##"
                case "$*" in
                  *"#pkg000@{overshoot} --precise {target}"*)
                    if [ -f refuse-pin-back ]; then
                      echo 'error: failed to select a version for the requirement `pkg000 = "^1.2"`' >&2
                      echo 'required by package `other v1.0.0`' >&2
                      exit 101
                    fi
                    cp landed.lock Cargo.lock
                    ;;
                  update*)
                    echo 'error: failed to select a version for `pkg000`.' >&2
                    echo '    ... required by package `holder v1.0.0`' >&2
                    exit 101
                    ;;
                  *--locked*) ;;
                  *)
                    if ! grep -q 'pkg000 = "{requirement}"' Cargo.toml; then
                      cp overshot.lock Cargo.lock
                    fi
                    ;;
                esac
                for state in base overshot landed; do
                  if cmp -s Cargo.lock "$state.lock"; then cp "$state.json" metadata.json; fi
                done
            "##},
        )?;
        for planned in &mut fixture.changes {
            planned.to = Version::new(*target);
            planned.direct = true;
            planned.members = vec![MemberRef {
                name: "app".to_owned(),
                path: ".".to_owned(),
            }];
        }
        let manifest = std::fs::read_to_string(&fixture.project.manifest)?
            .replace(r#"pkg000 = "1""#, &format!(r#"pkg000 = "{requirement}""#));
        std::fs::write(&fixture.project.manifest, manifest)?;
        let root = fixture.project.root.clone();
        for (state, app, holder) in [
            ("base", "1.0.0", "1.0.0"),
            ("overshot", overshoot, holder),
            ("landed", target, holder),
        ] {
            std::fs::write(
                root.join(format!("{state}.lock")),
                overshoot_lock(app, holder),
            )?;
            std::fs::write(
                root.join(format!("{state}.json")),
                serde_json::to_vec(&overshoot_metadata(&fixture.project, app))?,
            )?;
        }
        std::fs::write(root.join("Cargo.lock"), overshoot_lock("1.0.0", "1.0.0"))?;
        Ok(fixture)
    }
}

/// The lock where `app` binds `helper` 1.0.0, `pkg000` 0.9.0 under a renamed declaration and
/// `pkg000` at `app`, and the crates.io `holder` binds `pkg000` at `holder`.
fn overshoot_lock(app: &str, holder: &str) -> String {
    let crates_io = crate::lockfile::CRATES_IO_SOURCE;
    let mut versions = vec!["0.9.0", app, holder];
    versions.sort_unstable();
    versions.dedup();
    let mut lock = formatdoc! {r#"
        version = 4

        [[package]]
        name = "app"
        version = "0.1.0"
        dependencies = ["helper", "holder", "pkg000 0.9.0", "pkg000 {app}"]

        [[package]]
        name = "helper"
        version = "1.0.0"
        source = "{crates_io}"

        [[package]]
        name = "holder"
        version = "1.0.0"
        source = "{crates_io}"
        dependencies = ["pkg000 {holder}"]
    "#};
    for version in versions {
        let _ = writedoc! {lock, r#"

            [[package]]
            name = "pkg000"
            version = "{version}"
            source = "{crates_io}"
        "#};
    }
    lock
}

/// The member graph of [`overshoot_lock`], where `app` binds `pkg000` 0.9.0 and `pkg000` at `app`.
fn overshoot_metadata(project: &Project, app: &str) -> serde_json::Value {
    let crates_io = crate::lockfile::CRATES_IO_SOURCE;
    serde_json::json!({
        "packages": [
            {"id": "app", "name": "app", "version": "0.1.0", "manifest_path": project.manifest},
            {"id": "legacy", "name": "pkg000", "version": "0.9.0", "source": crates_io},
            {"id": "own", "name": "pkg000", "version": app, "source": crates_io}
        ],
        "workspace_members": ["app"], "workspace_root": project.root,
        "resolve": {"nodes": [
            {"id": "app", "deps": [
                {"name": "pkg000_legacy", "pkg": "legacy"}, {"name": "pkg000", "pkg": "own"}
            ]},
            {"id": "legacy", "deps": []}, {"id": "own", "deps": []}
        ]}
    })
}

/// Runs the per-change widen of the fixture's only change under `plan`.
async fn widen_alone(
    fixture: &WidenFixture,
    plan: &[Change],
    journal: &ProjectMutationJournal,
    rejections: &mut PinRejections,
    stats: &mut MemoStats,
) -> eyre::Result<TentativeWiden> {
    let mut owned = journal.state_for(journal)?;
    let candidate = &fixture.changes[0];
    Ok(fixture
        .tool
        .tentative_widen_logged(
            WidenProbe {
                project: &fixture.project,
                plan: &plan_of(plan),
                rewrite: RewriteMode::Auto,
                candidates: &[candidate],
                protected: &[],
                followers: &[],
                journal,
                observer: None,
            },
            candidate,
            rejections,
            stats,
            &mut owned,
        )
        .await?)
}

/// A per-change widen whose precise pin Cargo refuses, and whose widened resolve binds the
/// change's own declaration past its target on the target's line, pins that copy back and lands
/// the exact target.
///
/// The step is judged against the lock it started from.
/// Judged against the overshot lock, `app`'s move from 1.3.0 to the target would be a move of
/// a declaration no planned change makes.
#[tokio::test]
async fn a_widen_overshooting_its_target_lands_once_pinned_back() -> eyre::Result<()> {
    let case = OvershootCase::SAME_LINE;
    let fixture = case.fixture()?;
    let journal = fixture.journal().await?;

    let outcome = widen_alone(
        &fixture,
        &fixture.changes,
        &journal,
        &mut PinRejections::new(),
        &mut MemoStats::default(),
    )
    .await?;

    // `app` reaches the target while `holder` keeps the 0.9 line, and the widen stays.
    let TentativeWiden::Landed(evidence) = outcome else {
        eyre::bail!(
            "the pinned-back widen must land: {:?}",
            fixture.invocations()?
        );
    };
    assert!(evidence.reached(&fixture.changes[0]));
    assert_eq!(
        std::fs::read_to_string(fixture.project.root.join("Cargo.lock"))?,
        overshoot_lock(case.target, case.holder)
    );
    assert!(!std::fs::read_to_string(&fixture.project.manifest)?.contains(r#"pkg000 = "~1.0""#));
    // The copy `app` binds is pinned, and the member graph is read again from the pinned lock.
    let invocations = fixture.invocations()?;
    let pin_back = invocations
        .iter()
        .position(|arguments| arguments.contains("#pkg000@1.3.0 --precise 1.1.0"));
    let locked_read = invocations.iter().rposition(|arguments| {
        arguments.starts_with("metadata ") && arguments.contains("--locked")
    });
    assert!(
        matches!((pin_back, locked_read), (Some(pin), Some(read)) if pin < read),
        "{invocations:?}"
    );
    Ok(())
}

/// A widen whose pinned-back target still forks a declared crate stays held with the split it
/// would cause, which outranks Cargo's refusal of the precise pin.
///
/// The pin back also moves `app`'s `helper` binding, which only a plan carrying `helper`'s move
/// authorizes, so the verdict depends on the plan and a later attempt under another plan judges
/// the step again instead of replaying it.
#[tokio::test]
async fn a_pinned_back_split_is_judged_again_under_another_plan() -> eyre::Result<()> {
    let fixture = OvershootCase::NEW_LINE.fixture()?;
    let landed = fixture.project.root.join("landed.lock");
    let moved_helper = std::fs::read_to_string(&landed)?.replace(
        indoc! {r#"
            name = "helper"
            version = "1.0.0""#},
        indoc! {r#"
            name = "helper"
            version = "1.1.0""#},
    );
    std::fs::write(&landed, moved_helper)?;
    let helper = Change {
        members: fixture.changes[0].members.clone(),
        ..change("helper", "1.0.0", "1.1.0", false)
    };
    let with_helper = [fixture.changes[0].clone(), helper];
    let journal = fixture.journal().await?;
    let manifest = std::fs::read_to_string(&fixture.project.manifest)?;
    let key = rejection_key(&fixture.changes[0]);
    let mut stats = MemoStats::default();

    for (plan, reason) in [
        (
            &with_helper[..],
            "would resolve direct dependency pkg000 at another incompatible line",
        ),
        (
            &fixture.changes[..],
            "would move directly declared helper 1.0.0 to 1.1.0",
        ),
    ] {
        let mut rejections = PinRejections::new();
        let outcome = widen_alone(&fixture, plan, &journal, &mut rejections, &mut stats).await?;

        // The step is restored either way, and held with the first rule this plan breaks.
        assert!(matches!(outcome, TentativeWiden::Rejected), "{reason}");
        assert_eq!(
            std::fs::read_to_string(&fixture.project.manifest)?,
            manifest
        );
        assert_eq!(
            std::fs::read_to_string(fixture.project.root.join("Cargo.lock"))?,
            overshoot_lock("1.0.0", "1.0.0")
        );
        let detail = rejections
            .get(&key)
            .ok_or_else(|| eyre::eyre!("{reason}: {rejections:?}"))?;
        assert_eq!(detail.origin, DiagnosticOrigin::Acceptance, "{detail:?}");
        assert!(detail.text.contains(reason), "{detail:?}");
    }
    // Both attempts pinned the overshoot back themselves.
    let pins_back = fixture
        .invocations()?
        .iter()
        .filter(|arguments| arguments.contains("#pkg000@2.1.0 --precise 2.0.0"))
        .count();
    assert_eq!(pins_back, 2);
    Ok(())
}

/// A pin back Cargo refuses leaves the widen past its target, so the step is restored with
/// Cargo's refusal of the pin back, which outranks the overshoot, and a retry runs the widen
/// again instead of replaying it.
#[tokio::test]
async fn a_refused_pin_back_is_held_with_its_refusal_and_not_replayed() -> eyre::Result<()> {
    let fixture = OvershootCase::SAME_LINE.fixture()?;
    std::fs::write(fixture.project.root.join("refuse-pin-back"), "")?;
    let journal = fixture.journal().await?;
    let manifest = std::fs::read_to_string(&fixture.project.manifest)?;
    let key = rejection_key(&fixture.changes[0]);

    let mut stats = MemoStats::default();
    for attempt in 1..=2 {
        let mut rejections = PinRejections::new();
        let outcome = widen_alone(
            &fixture,
            &fixture.changes,
            &journal,
            &mut rejections,
            &mut stats,
        )
        .await?;

        assert!(
            matches!(outcome, TentativeWiden::Rejected),
            "attempt {attempt}"
        );
        assert_eq!(
            std::fs::read_to_string(&fixture.project.manifest)?,
            manifest
        );
        assert_eq!(
            std::fs::read_to_string(fixture.project.root.join("Cargo.lock"))?,
            overshoot_lock("1.0.0", "1.0.0")
        );
        let detail = rejections
            .get(&key)
            .ok_or_else(|| eyre::eyre!("attempt {attempt}: {rejections:?}"))?;
        assert_eq!(detail.origin, DiagnosticOrigin::Resolver, "{detail:?}");
        assert!(detail.text.contains(r#"pkg000 = "^1.2""#), "{detail:?}");
        // Each attempt tried the pin back itself.
        let pins_back = fixture
            .invocations()?
            .iter()
            .filter(|arguments| arguments.contains("#pkg000@1.3.0 --precise 1.1.0"))
            .count();
        assert_eq!(pins_back, attempt);
    }
    Ok(())
}

/// A joint widen of `pkg000` and `pkg001`, each `1.0.0 → 1.1.0` and declared `~1.0` by `app`,
/// whose resolve binds both at 1.3.0.
///
/// Pinning `pkg000` back also moves `pkg001` to 1.2.0, and `pkg001` can then be pinned back from
/// there, unless a `refuse-pkg001` file makes Cargo refuse that.
/// Files switch the rest of the shape:
///
/// - `a-held-by-b`: `pkg001` 1.3.0 requires `pkg000` 1.3.0, so `pkg000` cannot be pinned back
///   first, and pinning `pkg001` back leaves `pkg000` at 1.3.0 free to follow.
/// - `b-moves-both`: pinning `pkg001` back moves `pkg000` to its target too.
/// - `b-stays`: the joint resolve leaves `pkg001` at 1.0.0.
/// - `refuse-alone`: `pkg000` cannot be pinned back while `pkg001` is not widened.
///
/// Any other pin, such as one of a copy that is gone, is refused.
fn pair_fixture() -> eyre::Result<WidenFixture> {
    let mut fixture = WidenFixture::new(
        2,
        indoc! {r##"
            widened() { ! grep -q "$1 = \"~1.0\"" Cargo.toml; }
            refuse() {
              echo "error: failed to select a version for the requirement \`$1\`" >&2
              echo "required by package \`$2\`" >&2
              exit 101
            }
            state=seeded
            for known in base overshot first-overshot first-pinned first-landed second-pinned landed; do
              if cmp -s Cargo.lock "$known.lock"; then state="$known"; fi
            done
            case "$*" in
              *"#pkg000@1.3.0 --precise 1.1.0"*)
                case "$state" in
                  overshot)
                    if [ -f a-held-by-b ]; then refuse 'pkg000 = "=1.3.0"' 'pkg001 v1.3.0'; fi
                    cp first-pinned.lock Cargo.lock
                    ;;
                  first-overshot)
                    if [ -f refuse-alone ] && ! widened pkg001; then
                      refuse 'pkg000 = "^1.2"' 'pkg001 v1.0.0'
                    fi
                    cp first-landed.lock Cargo.lock
                    ;;
                  second-pinned) cp landed.lock Cargo.lock ;;
                esac
                ;;
              *"#pkg001@1.3.0 --precise 1.1.0"*)
                if [ -f b-moves-both ]; then
                  cp landed.lock Cargo.lock
                else
                  cp second-pinned.lock Cargo.lock
                fi
                ;;
              *"#pkg001@1.2.0 --precise 1.1.0"*)
                if [ -f refuse-pkg001 ]; then refuse 'pkg001 = "^1.2"' 'pkg000 v1.1.0'; fi
                cp landed.lock Cargo.lock
                ;;
              update*)
                echo 'error: package ID specification did not match any packages' >&2
                exit 101
                ;;
              *--locked*) ;;
              *)
                if widened pkg000 && widened pkg001 && [ ! -f b-stays ]; then
                  cp overshot.lock Cargo.lock
                elif widened pkg000; then
                  cp first-overshot.lock Cargo.lock
                fi
                ;;
            esac
            for known in base overshot first-overshot first-pinned first-landed second-pinned landed; do
              if cmp -s Cargo.lock "$known.lock"; then cp "$known.json" metadata.json; fi
            done
        "##},
    )?;
    for planned in &mut fixture.changes {
        planned.to = Version::new("1.1.0");
        planned.direct = true;
        planned.members = vec![MemberRef {
            name: "app".to_owned(),
            path: ".".to_owned(),
        }];
    }
    let manifest =
        std::fs::read_to_string(&fixture.project.manifest)?.replace(r#" = "1""#, r#" = "~1.0""#);
    std::fs::write(&fixture.project.manifest, manifest)?;
    let root = fixture.project.root.clone();
    for (state, first, second) in [
        ("base", "1.0.0", "1.0.0"),
        ("overshot", "1.3.0", "1.3.0"),
        ("first-overshot", "1.3.0", "1.0.0"),
        ("first-pinned", "1.1.0", "1.2.0"),
        ("first-landed", "1.1.0", "1.0.0"),
        ("second-pinned", "1.3.0", "1.1.0"),
        ("landed", "1.1.0", "1.1.0"),
    ] {
        std::fs::write(root.join(format!("{state}.lock")), pair_lock(first, second))?;
        std::fs::write(
            root.join(format!("{state}.json")),
            serde_json::to_vec(&pair_metadata(&fixture.project, first, second))?,
        )?;
    }
    std::fs::write(root.join("Cargo.lock"), pair_lock("1.0.0", "1.0.0"))?;
    Ok(fixture)
}

/// The lock where `app` binds `pkg000` at `first` and `pkg001` at `second`.
fn pair_lock(first: &str, second: &str) -> String {
    let crates_io = crate::lockfile::CRATES_IO_SOURCE;
    formatdoc! {r#"
        version = 4

        [[package]]
        name = "app"
        version = "0.1.0"
        dependencies = ["pkg000", "pkg001"]

        [[package]]
        name = "pkg000"
        version = "{first}"
        source = "{crates_io}"

        [[package]]
        name = "pkg001"
        version = "{second}"
        source = "{crates_io}"
    "#}
}

/// The member graph of [`pair_lock`].
fn pair_metadata(project: &Project, first: &str, second: &str) -> serde_json::Value {
    let crates_io = crate::lockfile::CRATES_IO_SOURCE;
    serde_json::json!({
        "packages": [
            {"id": "app", "name": "app", "version": "0.1.0", "manifest_path": project.manifest},
            {"id": "first", "name": "pkg000", "version": first, "source": crates_io},
            {"id": "second", "name": "pkg001", "version": second, "source": crates_io}
        ],
        "workspace_members": ["app"], "workspace_root": project.root,
        "resolve": {"nodes": [
            {"id": "app", "deps": [
                {"name": "pkg000", "pkg": "first"}, {"name": "pkg001", "pkg": "second"}
            ]},
            {"id": "first", "deps": []}, {"id": "second", "deps": []}
        ]}
    })
}

/// A joint widen pins each overshoot back from the copy the earlier pins left, so a pin that
/// moves another candidate's copy is followed by that copy's own pin, and both land exactly.
#[tokio::test]
async fn a_joint_pin_back_follows_a_copy_an_earlier_pin_moved() -> eyre::Result<()> {
    let fixture = pair_fixture()?;
    let journal = fixture.journal().await?;

    let evidence = fixture
        .probe(&journal, &mut WholeGraphStats::default())
        .await?
        .ok_or_else(|| eyre::eyre!("the joint widen lands: {:?}", fixture.invocations()))?;

    assert!(
        fixture
            .changes
            .iter()
            .all(|change| evidence.reached(change))
    );
    assert_eq!(
        std::fs::read_to_string(fixture.project.root.join("Cargo.lock"))?,
        pair_lock("1.1.0", "1.1.0")
    );
    // `pkg001` is pinned from 1.2.0, where the `pkg000` pin moved it, not from the 1.3.0 the
    // resolve had bound.
    let invocations = fixture.invocations()?;
    assert!(
        invocations
            .iter()
            .any(|arguments| arguments.contains("#pkg001@1.2.0 --precise 1.1.0")),
        "{invocations:?}"
    );
    assert!(
        !invocations
            .iter()
            .any(|arguments| arguments.contains("#pkg001@1.3.0")),
        "{invocations:?}"
    );
    Ok(())
}

/// A joint pin back Cargo refuses refuses the group with that refusal attached to the candidate
/// it left short: the candidate keeps Cargo's reason, and the group resolves again without it.
#[tokio::test]
async fn a_refused_joint_pin_back_holds_its_candidate_with_the_refusal() -> eyre::Result<()> {
    let fixture = pair_fixture()?;
    std::fs::write(fixture.project.root.join("refuse-pkg001"), "")?;
    let journal = fixture.journal().await?;
    let mut rejections = PinRejections::new();

    let evidence = fixture
        .probe_recording(
            &journal,
            CulpritDrop::First,
            &mut rejections,
            &mut WholeGraphStats::default(),
        )
        .await?
        .ok_or_else(|| eyre::eyre!("the rest of the group lands: {:?}", fixture.invocations()))?;

    // `pkg000` lands alone at its target, and `pkg001` stays at its original version.
    assert!(evidence.reached(&fixture.changes[0]));
    assert_eq!(
        std::fs::read_to_string(fixture.project.root.join("Cargo.lock"))?,
        pair_lock("1.1.0", "1.0.0")
    );
    // The held `pkg001` reports why Cargo refused its exact target.
    let detail = rejections
        .get(&rejection_key(&fixture.changes[1]))
        .ok_or_else(|| eyre::eyre!("the short candidate keeps a reason: {rejections:?}"))?;
    assert_eq!(detail.origin, DiagnosticOrigin::Resolver, "{detail:?}");
    assert!(detail.text.contains(r#"pkg001 = "^1.2""#), "{detail:?}");
    Ok(())
}

/// A refused pin back holds only for the lock Cargo saw: `pkg000` cannot be pinned back while
/// `pkg001` 1.3.0 requires it there, but pinning `pkg001` back either moves `pkg000` to its
/// target as well or frees it for a pin of its own, and both land with no reason left on either
/// row.
#[tokio::test]
async fn a_pin_back_refused_first_lands_once_a_later_pin_frees_it() -> eyre::Result<()> {
    for (shape, files) in [
        ("moves both", &["a-held-by-b", "b-moves-both"][..]),
        ("frees the first", &["a-held-by-b"][..]),
    ] {
        let fixture = pair_fixture()?;
        for file in files {
            std::fs::write(fixture.project.root.join(file), "")?;
        }
        let journal = fixture.journal().await?;
        let mut rejections = PinRejections::new();

        let evidence = fixture
            .probe_recording(
                &journal,
                CulpritDrop::First,
                &mut rejections,
                &mut WholeGraphStats::default(),
            )
            .await?
            .ok_or_else(|| eyre::eyre!("{shape}: the group lands: {:?}", fixture.invocations()))?;

        // `app` binds both crates at their exact targets.
        assert!(
            fixture
                .changes
                .iter()
                .all(|change| evidence.reached(change)),
            "{shape}"
        );
        assert_eq!(
            std::fs::read_to_string(fixture.project.root.join("Cargo.lock"))?,
            pair_lock("1.1.0", "1.1.0"),
            "{shape}"
        );
        assert!(rejections.is_empty(), "{shape}: {rejections:?}");
    }
    Ok(())
}

/// A subset replay that Cargo refuses to pin back keeps the refused candidate's reason, ranked
/// above a weaker one, and restores every file, alike with a cold and a warm memo.
///
/// The joint resolve leaves `pkg001` alone and lands `pkg000`, so only `pkg000` is replayed,
/// and without `pkg001`'s widen Cargo refuses to pin `pkg000` back.
/// The project is a registered staged copy, so the warm run replays Cargo's outcomes.
#[tokio::test]
async fn a_subset_replay_refused_a_pin_back_keeps_the_reason() -> eyre::Result<()> {
    let fixture = pair_fixture()?;
    for file in ["b-stays", "refuse-alone"] {
        std::fs::write(fixture.project.root.join(file), "")?;
    }
    let root = &fixture.project.root;
    fixture.tool.rejection_memo.register_origin(root, root)?;
    // Staging registers the canonical directory of its copy, and a temporary directory is a
    // symbolic link on macOS (`/var` is `/private/var`).
    let tree = Utf8PathBuf::from_path_buf(std::fs::canonicalize(root)?)
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    fixture.tool.staged_trees.register(root, &tree, true);
    let journal = fixture.journal().await?;
    let manifest = std::fs::read(&fixture.project.manifest)?;
    let lock = std::fs::read(fixture.project.root.join("Cargo.lock"))?;
    let key = rejection_key(&fixture.changes[0]);
    let overshoot = RejectionDetail::violation(
        "would move directly declared pkg000 1.0.0 to 1.3.0".to_owned(),
        TargetReach::Overshot,
    );

    let mut runs = Vec::new();
    let mut calls = Vec::new();
    for _ in 0..2 {
        let mut rejections = PinRejections::from([(key.clone(), overshoot.clone())]);
        let evidence = fixture
            .probe_recording(
                &journal,
                CulpritDrop::First,
                &mut rejections,
                &mut WholeGraphStats::default(),
            )
            .await?;

        // Nothing lands, and every file is as the probe found it.
        assert!(evidence.is_none());
        assert_eq!(std::fs::read(&fixture.project.manifest)?, manifest);
        assert_eq!(
            std::fs::read(fixture.project.root.join("Cargo.lock"))?,
            lock
        );
        runs.push(rejections);
        calls.push(fixture.invocations()?.len());
    }
    // The warm run replayed outcomes the cold run recorded instead of running Cargo for them.
    assert!(calls[1] - calls[0] < calls[0], "{calls:?}");
    // Cargo's refusal of the exact target outranks the overshoot, in both runs.
    let detail = runs[0]
        .get(&key)
        .ok_or_else(|| eyre::eyre!("the replayed candidate keeps a reason: {runs:?}"))?;
    assert_eq!(detail.origin, DiagnosticOrigin::Resolver, "{detail:?}");
    assert!(detail.text.contains(r#"pkg000 = "^1.2""#), "{detail:?}");
    assert_eq!(runs[0], runs[1]);
    Ok(())
}

/// The lock where the workspace member `app` 0.1.0 binds `pkg000` at `member`, and the excluded
/// path package `app` 2.0.0 it depends on binds `pkg000` at `excluded`.
fn excluded_lock(member: &str, excluded: &str) -> String {
    let crates_io = crate::lockfile::CRATES_IO_SOURCE;
    let mut versions = vec![member, excluded];
    versions.sort_unstable();
    versions.dedup();
    let mut lock = formatdoc! {r#"
        version = 4

        [[package]]
        name = "app"
        version = "0.1.0"
        dependencies = ["app 2.0.0", "pkg000 {member}"]

        [[package]]
        name = "app"
        version = "2.0.0"
        dependencies = ["pkg000 {excluded}"]
    "#};
    for version in versions {
        let _ = writedoc! {lock, r#"

            [[package]]
            name = "pkg000"
            version = "{version}"
            source = "{crates_io}"
        "#};
    }
    lock
}

/// The member graph of [`excluded_lock`], where only `app` 0.1.0 is a workspace member.
fn excluded_metadata(project: &Project, member: &str, excluded: &str) -> serde_json::Value {
    let crates_io = crate::lockfile::CRATES_IO_SOURCE;
    serde_json::json!({
        "packages": [
            {"id": "member", "name": "app", "version": "0.1.0", "manifest_path": project.manifest},
            {"id": "excluded", "name": "app", "version": "2.0.0",
             "manifest_path": project.root.join("vendor/app/Cargo.toml")},
            {"id": "member-pkg", "name": "pkg000", "version": member, "source": crates_io},
            {"id": "excluded-pkg", "name": "pkg000", "version": excluded, "source": crates_io}
        ],
        "workspace_members": ["member"], "workspace_root": project.root,
        "resolve": {"nodes": [
            {"id": "member", "deps": [
                {"name": "vendored_app", "pkg": "excluded"}, {"name": "pkg000", "pkg": "member-pkg"}
            ]},
            {"id": "excluded", "deps": [{"name": "pkg000", "pkg": "excluded-pkg"}]},
            {"id": "member-pkg", "deps": []}, {"id": "excluded-pkg", "deps": []}
        ]}
    })
}

/// A pin back addresses the workspace member the change names, never an excluded path package
/// that shares its name: when only the excluded package's `pkg000` moves past the target its copy
/// gets no precise pin, and when the member's own `pkg000` does, the member's pin back runs.
#[tokio::test]
async fn a_pin_back_ignores_an_excluded_package_sharing_the_members_name() -> eyre::Result<()> {
    for (moved, member, excluded, pins) in [
        ("excluded package", "1.0.0", "2.3.0", 0),
        ("member", "2.3.0", "1.0.0", 1),
    ] {
        let mut fixture = WidenFixture::new(
            1,
            indoc! {r##"
                case "$*" in
                  *"#pkg000@2.3.0 --precise 2.1.0"*) cp landed.lock Cargo.lock ;;
                  update*)
                    echo 'error: failed to select a version for `pkg000`.' >&2
                    exit 101
                    ;;
                  *--locked*) ;;
                  *)
                    if ! grep -q 'pkg000 = "1"' Cargo.toml; then cp overshot.lock Cargo.lock; fi
                    ;;
                esac
                for known in base overshot landed; do
                  if cmp -s Cargo.lock "$known.lock"; then cp "$known.json" metadata.json; fi
                done
            "##},
        )?;
        for planned in &mut fixture.changes {
            planned.to = Version::new("2.1.0");
            planned.direct = true;
            planned.members = vec![MemberRef {
                name: "app".to_owned(),
                path: ".".to_owned(),
            }];
        }
        let landed = |version: &'static str| -> &'static str {
            if version == "2.3.0" { "2.1.0" } else { version }
        };
        let root = fixture.project.root.clone();
        for (state, member, excluded) in [
            ("base", "1.0.0", "1.0.0"),
            ("overshot", member, excluded),
            ("landed", landed(member), landed(excluded)),
        ] {
            std::fs::write(
                root.join(format!("{state}.lock")),
                excluded_lock(member, excluded),
            )?;
            std::fs::write(
                root.join(format!("{state}.json")),
                serde_json::to_vec(&excluded_metadata(&fixture.project, member, excluded))?,
            )?;
        }
        std::fs::write(root.join("Cargo.lock"), excluded_lock("1.0.0", "1.0.0"))?;
        let journal = fixture.journal().await?;

        widen_alone(
            &fixture,
            &fixture.changes,
            &journal,
            &mut PinRejections::new(),
            &mut MemoStats::default(),
        )
        .await?;

        let pins_back = fixture
            .invocations()?
            .iter()
            .filter(|arguments| arguments.contains("#pkg000@2.3.0 --precise"))
            .count();
        assert_eq!(pins_back, pins, "the {moved} moved");
    }
    Ok(())
}
