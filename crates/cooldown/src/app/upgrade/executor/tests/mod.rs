use super::batch::HoldAttestation;
use super::planning::{
    crosses_line, current_line_target, effective_hold, line_leaving_nodes, lower_adoptable_targets,
    plan_baseline_violations, target_package, upgrade_view,
};
use super::{
    AttestedHolds, BatchOutcome, CommittedBatch, PlanMode, TrialRollback, admitted_crossings,
    candidate_scope, collapse_applied_legs, collateral_rows, combine_lock_status, compact_duration,
    conflict_skip_message, conservative_hold, followed_manifest_warning, indeterminate_trial,
    insert_graph_violation, is_downgrade, landed_upgrade_changes, newly_introduced_violations,
    package_label, planned_changes_landed, preserve_rollback_entries, sort_planned_changes,
    starts_at_introduced_pin, unauthorized_crossings, verify_applied_targets, violation_identity,
};
use crate::app::change_key::ChangeKey;
use crate::app::{TransitiveGate, UpgradeItem};
use color_eyre::eyre;
use cooldown_core::{
    ApplyReport, BaselineViolation, Change, DepScope, Dependency, Diagnostic, DiagnosticKind,
    EdgeBindingAction, GraphHoldEdge, GraphHoldKind, LockStatus, MajorKey, MemberRef, PackageId,
    ProjectMutationJournal, Release, ReleaseOrder, ReleaseQuality, SkipReason, ToolId, UpdateKind,
    Version,
};
use std::collections::HashSet;

mod cargo_trials;
mod node_trials;

/// A residual hold names its offender's age and window in the largest whole unit, so a window
/// under a day still reads as more than zero.
#[test]
fn compact_durations_keep_their_unit_under_a_day() {
    let duration = jiff::SignedDuration::from_secs;
    assert_eq!(compact_duration(duration(10 * 24 * 60 * 60 + 5)), "10d");
    assert_eq!(compact_duration(duration(5 * 60 * 60 + 59)), "5h");
    assert_eq!(compact_duration(duration(12 * 60)), "12m");
    assert_eq!(compact_duration(duration(30)), "30s");
    assert_eq!(compact_duration(duration(0)), "0s");
    assert_eq!(compact_duration(duration(-5)), "0s");
}

/// A forward move an exact manifest pin holds stays a deliberate, strict-clean choice, while a
/// downgrade it holds leaves the cooldown violation, so a strict `fix` is incomplete.
#[test]
fn a_pin_hold_fails_only_a_strict_fix() {
    let upgrade = PlanMode::Upgrade {
        transitive: TransitiveGate::Enforce,
    };
    for downgrade_pinned in [false, true] {
        let fix = PlanMode::Fix {
            transitive: TransitiveGate::Enforce,
            downgrade_pinned,
        };
        assert!(!conservative_hold(SkipReason::PinHeld, fix));
    }
    assert!(conservative_hold(SkipReason::PinHeld, upgrade));
}

#[test]
fn upgrade_walks_the_graph_unless_transitive_hidden() {
    // Resolvers promote only the minimum a requirement forces, so a matured in-range release of a
    // transitive can sit unadopted forever (the quinn-proto/dompurify class). `upgrade` therefore
    // plans the whole resolved graph; `Allow` still advances (it only relaxes the post-apply
    // residual gate), and `--transitive hide` narrows to direct deps.
    assert_eq!(
        candidate_scope(PlanMode::Upgrade {
            transitive: TransitiveGate::Enforce,
        }),
        DepScope::Graph
    );
    assert_eq!(
        candidate_scope(PlanMode::Upgrade {
            transitive: TransitiveGate::Allow,
        }),
        DepScope::Graph
    );
    assert_eq!(
        candidate_scope(PlanMode::Upgrade {
            transitive: TransitiveGate::Hide,
        }),
        DepScope::Direct
    );
}

#[test]
fn fix_walks_the_graph_unless_transitive_hidden() {
    // `fix` must see the resolved graph to downgrade too-fresh transitives.
    assert_eq!(
        candidate_scope(PlanMode::Fix {
            transitive: TransitiveGate::Enforce,
            downgrade_pinned: false,
        }),
        DepScope::Graph
    );
    assert_eq!(
        candidate_scope(PlanMode::Fix {
            transitive: TransitiveGate::Allow,
            downgrade_pinned: false,
        }),
        DepScope::Graph
    );
    // `--transitive hide` narrows `fix` candidates to direct deps.
    assert_eq!(
        candidate_scope(PlanMode::Fix {
            transitive: TransitiveGate::Hide,
            downgrade_pinned: false,
        }),
        DepScope::Direct
    );
}

#[test]
fn rollback_journal_keeps_the_first_snapshot_for_each_path() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = camino::Utf8Path::from_path(directory.path())
        .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
    std::fs::write(root.join("package-lock.json"), b"baseline lock")?;
    let mut rollback =
        ProjectMutationJournal::capture(root, [camino::Utf8Path::new("package-lock.json")])?;
    std::fs::write(root.join("package-lock.json"), b"trial lock")?;
    std::fs::write(root.join("package.json"), b"baseline manifest")?;
    let later = ProjectMutationJournal::capture(
        root,
        [
            camino::Utf8Path::new("package-lock.json"),
            camino::Utf8Path::new("package.json"),
        ],
    )?;

    preserve_rollback_entries(&mut rollback, &later)?;

    assert_eq!(rollback.files().len(), 2);
    let mut files = rollback.files().iter();
    let lock = files
        .next()
        .ok_or_else(|| eyre::eyre!("rollback journal omitted the lockfile"))?;
    let manifest = files
        .next()
        .ok_or_else(|| eyre::eyre!("rollback journal omitted the manifest"))?;
    assert_eq!(lock.contents(), Some(b"baseline lock".as_slice()));
    assert_eq!(manifest.path(), "package.json");
    assert!(files.next().is_none());
    Ok(())
}

#[test]
fn trial_rollback_refuses_to_overwrite_external_drift() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = camino::Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let path = root.join("Cargo.toml");
    std::fs::write(&path, b"original")?;
    let journal = ProjectMutationJournal::capture(&root, [camino::Utf8Path::new("Cargo.toml")])?;
    let mut rollback = TrialRollback::default();
    rollback.preserve(&journal)?;

    std::fs::write(&path, b"cooldown candidate")?;
    rollback.accept(journal.capture_state()?)?;
    std::fs::write(&path, b"external edit")?;

    let error = rollback
        .restore()
        .err()
        .ok_or_else(|| eyre::eyre!("independent drift unexpectedly allowed trial rollback"))?;
    std::assert_matches!(error, cooldown_core::CoreError::LockConflict(_));
    assert_eq!(std::fs::read(path)?, b"external edit");
    Ok(())
}

/// A later batch whose journal captured a shared file edited since the forward batch is refused
/// before it changes anything, so no trial restore can write the trial's preimage over the edit.
#[test]
fn trial_rollback_refuses_a_batch_that_captured_an_edit_made_between_batches() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = camino::Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let lock = root.join("pnpm-lock.yaml");
    let native = root.join("pnpm-workspace.yaml");
    std::fs::write(&lock, b"baseline lock")?;
    std::fs::write(&native, b"packages: []\n")?;
    let write_set = [
        camino::Utf8Path::new("pnpm-lock.yaml"),
        camino::Utf8Path::new("pnpm-workspace.yaml"),
    ];

    let forward = ProjectMutationJournal::capture(&root, write_set)?;
    let mut rollback = TrialRollback::default();
    rollback.preserve(&forward)?;
    std::fs::write(&lock, b"forward lock")?;
    rollback.accept(forward.capture_state()?)?;

    let edited = b"# kept by hand\npackages: []\n";
    std::fs::write(&native, edited)?;
    let second = ProjectMutationJournal::capture(&root, write_set)?;
    let error = rollback
        .preserve(&second)
        .err()
        .ok_or_else(|| eyre::eyre!("a batch adopted an edit made between batches"))?;
    std::assert_matches!(error, cooldown_core::CoreError::LockConflict(_));
    assert_eq!(std::fs::read(&native)?, edited);

    // The trial cannot be restored over the edit either.
    std::assert_matches!(
        rollback.restore(),
        Err(cooldown_core::CoreError::LockConflict(_))
    );
    assert_eq!(std::fs::read(&native)?, edited);
    assert_eq!(std::fs::read(&lock)?, b"forward lock");
    Ok(())
}

/// A later batch whose journal captured only what the earlier batch left continues the trial,
/// and a file only it writes joins the trial's rollback.
#[test]
fn trial_rollback_continues_with_a_batch_that_captured_the_accepted_state() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = camino::Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let lock = root.join("pnpm-lock.yaml");
    let manifest = root.join("package.json");
    std::fs::write(&lock, b"baseline lock")?;
    std::fs::write(&manifest, b"baseline manifest")?;

    let forward =
        ProjectMutationJournal::capture(&root, [camino::Utf8Path::new("pnpm-lock.yaml")])?;
    let mut rollback = TrialRollback::default();
    rollback.preserve(&forward)?;
    std::fs::write(&lock, b"forward lock")?;
    rollback.accept(forward.capture_state()?)?;

    let second = ProjectMutationJournal::capture(
        &root,
        [
            camino::Utf8Path::new("pnpm-lock.yaml"),
            camino::Utf8Path::new("package.json"),
        ],
    )?;
    rollback.preserve(&second)?;
    std::fs::write(&lock, b"second lock")?;
    std::fs::write(&manifest, b"second manifest")?;
    rollback.accept(second.capture_state()?)?;
    rollback.restore()?;

    assert_eq!(std::fs::read(lock)?, b"baseline lock");
    assert_eq!(std::fs::read(manifest)?, b"baseline manifest");
    Ok(())
}

#[test]
fn trial_rollback_refreshes_expected_state_after_restore() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = camino::Utf8PathBuf::from_path_buf(directory.path().to_owned())
        .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
    let manifest = root.join("package.json");
    let lock = root.join("package-lock.json");
    std::fs::write(&manifest, b"baseline manifest")?;
    std::fs::write(&lock, b"baseline lock")?;

    let first = ProjectMutationJournal::capture(
        &root,
        [
            camino::Utf8Path::new("package.json"),
            camino::Utf8Path::new("package-lock.json"),
        ],
    )?;
    let mut rollback = TrialRollback::default();
    rollback.preserve(&first)?;
    std::fs::write(&manifest, b"first trial manifest")?;
    std::fs::write(&lock, b"first trial lock")?;
    rollback.accept(first.capture_state()?)?;
    rollback.restore()?;

    let second =
        ProjectMutationJournal::capture(&root, [camino::Utf8Path::new("package-lock.json")])?;
    rollback.preserve(&second)?;
    std::fs::write(&lock, b"second trial lock")?;
    rollback.accept(second.capture_state()?)?;
    rollback.restore()?;

    assert_eq!(std::fs::read(manifest)?, b"baseline manifest");
    assert_eq!(std::fs::read(lock)?, b"baseline lock");
    Ok(())
}

#[test]
fn conflict_skip_message_names_a_different_offender() {
    // A resolver conflict blamed on another package — adopting it would have regressed that
    // package — names it, so the report explains which dependency holds the candidate back.
    assert_eq!(
        conflict_skip_message(
            SkipReason::ResolverConflict,
            Some("typer"),
            "huggingface-hub"
        ),
        "held: conflicts with typer"
    );
}

#[test]
fn conflict_skip_message_names_a_graph_ceilings_capping_package() {
    // A ceiling the adapter attributed reads like a conflict, since the named package is what
    // holds the candidate; an unattributed one keeps the reason's own held sentence, which is
    // distinct from the rejection message so the two outcomes never read alike.
    assert_eq!(
        conflict_skip_message(
            SkipReason::GraphCeilingHeld,
            Some("typer"),
            "huggingface-hub"
        ),
        "held: conflicts with typer"
    );
    assert_eq!(
        conflict_skip_message(SkipReason::GraphCeilingHeld, Some("foo"), "foo"),
        SkipReason::GraphCeilingHeld.message()
    );
    assert_ne!(
        SkipReason::GraphCeilingHeld.message(),
        SkipReason::ResolverConflict.message()
    );
}

#[test]
fn conflict_skip_message_keeps_generic_message_when_offender_is_self() {
    // The resolver rejected the pin itself (no other package to blame): keep the generic message.
    assert_eq!(
        conflict_skip_message(SkipReason::ResolverConflict, Some("foo"), "foo"),
        SkipReason::ResolverConflict.message()
    );
    assert_eq!(
        conflict_skip_message(SkipReason::ResolverConflict, None, "foo"),
        SkipReason::ResolverConflict.message()
    );
}

/// A collateral ceiling hold names the package it would lift, since that package's
/// `max-major` is the one to raise; a planned target above its own ceiling keeps the
/// reason's own message.
#[test]
fn conflict_skip_message_names_the_package_a_ceiling_hold_would_lift() {
    let message = conflict_skip_message(SkipReason::MaxMajorHeld, Some("child"), "parent");
    assert!(
        message.contains("child") && message.contains("max-major"),
        "{message}"
    );
    assert_eq!(
        conflict_skip_message(SkipReason::MaxMajorHeld, Some("parent"), "parent"),
        SkipReason::MaxMajorHeld.message()
    );
    assert_eq!(
        conflict_skip_message(SkipReason::MaxMajorHeld, None, "parent"),
        SkipReason::MaxMajorHeld.message()
    );
}

#[test]
fn conflict_skip_message_passes_through_non_conflict_reasons() {
    assert_eq!(
        conflict_skip_message(SkipReason::NeedsMajor, Some("bar"), "foo"),
        SkipReason::NeedsMajor.message()
    );
}

fn rel(version: &str, order: u8) -> Release {
    Release {
        version: Version::new(version),
        order: ReleaseOrder(vec![order]),
        major: MajorKey(String::new()),
        major_number: version
            .trim_start_matches('v')
            .split('.')
            .next()
            .and_then(|major| major.parse().ok()),
        kind_from_current: None,
        beyond_declared_bound: false,
        beyond_latest_tag: false,
        published_at: None,
        yanked: false,
        quality: ReleaseQuality::Stable,
    }
}

fn dep(name: &str, version: &str) -> Dependency {
    Dependency {
        package: PackageId::new(ToolId("mock"), name, None),
        advisory_identity: Some(name.to_string()),
        current: Version::new(version),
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

#[test]
fn fallback_targets_are_adoptable_on_the_selected_line_and_bounded() -> eyre::Result<()> {
    let dependency = dep("runtime", "1.0.0");
    let mut releases = vec![
        rel("1.0.0", 0),
        rel("1.9.0", 1),
        rel("2.0.0", 2),
        rel("2.0.1", 3),
        rel("2.0.2", 4),
        rel("2.0.3", 5),
        rel("2.0.4", 6),
        rel("2.0.5", 7),
        rel("2.0.6", 8),
        rel("3.0.0", 9),
    ];
    for release in &mut releases {
        release.major = MajorKey(release.major_number.unwrap_or_default().to_string());
        release.kind_from_current = Some(UpdateKind::Major);
        release.published_at = Some("2026-09-01T00:00:00Z".parse()?);
        if release.version.as_str() == "2.0.3" {
            release.published_at = Some("2026-10-08T00:00:00Z".parse()?);
        }
        if release.version.as_str() == "2.0.2" {
            release.published_at = None;
        }
    }
    let verdict = cooldown_core::evaluate(
        &dependency,
        &releases,
        &[cooldown_core::config::builtin_default_layer()],
        &cooldown_core::ResolveContext {
            tool: ToolId("mock"),
            project: camino::Utf8Path::new("."),
            allow_major: true,
            honor_declared_bounds: false,
            honor_latest_tag: false,
        },
        "2026-10-09T00:00:00Z".parse()?,
    );
    let targets = lower_adoptable_targets(&releases, &verdict, &Version::new("2.0.6"));
    // Cooling and unknown-age releases cannot be fallback targets; another major is untouched.
    assert_eq!(
        targets
            .iter()
            .map(|candidate| candidate.version.as_str())
            .collect::<Vec<_>>(),
        ["2.0.5", "2.0.4", "2.0.1"]
    );
    assert!(lower_adoptable_targets(&releases, &verdict, &Version::new("missing")).is_empty());
    // A target with no lower candidate on its own line has no fallback.
    let targets = lower_adoptable_targets(&releases, &verdict, &Version::new("3.0.0"));
    assert!(targets.is_empty());
    Ok(())
}

/// The current-line alternative is the highest adoptable or exempt release on the current
/// version's line, and exists only for a target on another line.
#[test]
fn current_line_target_is_the_highest_adoptable_release_on_the_current_line() -> eyre::Result<()> {
    let dependency = dep("runtime", "1.0.0");
    let mut releases = vec![
        rel("1.0.0", 0),
        rel("1.1.0", 1),
        rel("1.2.0", 2),
        rel("1.3.0", 3),
        rel("2.0.0", 4),
        rel("2.1.0", 5),
    ];
    for release in &mut releases {
        release.major = MajorKey(release.major_number.unwrap_or_default().to_string());
        release.kind_from_current = Some(UpdateKind::Minor);
        release.published_at = Some("2026-09-01T00:00:00Z".parse()?);
        // The newest in-line release is still cooling and 1.2.0's age is unknown, so neither
        // is adoptable.
        if release.version.as_str() == "1.3.0" {
            release.published_at = Some("2026-10-08T00:00:00Z".parse()?);
        }
        if release.version.as_str() == "1.2.0" {
            release.published_at = None;
        }
    }
    let evaluate = |releases: &[Release]| -> eyre::Result<cooldown_core::Verdict> {
        Ok(cooldown_core::evaluate(
            &dependency,
            releases,
            &[cooldown_core::config::builtin_default_layer()],
            &cooldown_core::ResolveContext {
                tool: ToolId("mock"),
                project: camino::Utf8Path::new("."),
                allow_major: true,
                honor_declared_bounds: false,
                honor_latest_tag: false,
            },
            "2026-10-09T00:00:00Z".parse()?,
        ))
    };
    let verdict = evaluate(&releases)?;
    let target_of = |from: &str, target: &str| {
        current_line_target(
            &releases,
            &verdict,
            &Version::new(from),
            &Version::new(target),
        )
        .map(|candidate| candidate.version.as_str().to_string())
    };

    // A cross-major target falls back to the highest matured 1.x release, past cooling and
    // unknown-age ones.
    assert_eq!(target_of("1.0.0", "2.1.0").as_deref(), Some("1.1.0"));
    // A same-line target has none, since lower targets are the lower-line strategy's concern.
    assert_eq!(target_of("1.0.0", "1.1.0"), None);
    // Unknown endpoints cannot prove which line they sit on.
    assert_eq!(target_of("1.0.0", "missing"), None);
    assert_eq!(target_of("0.1.0", "2.1.0"), None);

    // No matured in-line release leaves the cross-major target without an alternative.
    releases.retain(|release| release.version.as_str() != "1.1.0");
    let verdict = evaluate(&releases)?;
    assert!(
        current_line_target(
            &releases,
            &verdict,
            &Version::new("1.0.0"),
            &Version::new("2.1.0"),
        )
        .is_none()
    );
    // The lower-line strategy is unaffected: it still walks down the selected 2.x line.
    let lower = lower_adoptable_targets(&releases, &verdict, &Version::new("2.1.0"));
    assert_eq!(
        lower
            .iter()
            .map(|candidate| candidate.version.as_str())
            .collect::<Vec<_>>(),
        ["2.0.0"]
    );
    Ok(())
}

fn member(name: &str, path: &str) -> MemberRef {
    MemberRef {
        name: name.to_string(),
        path: path.to_string(),
    }
}

fn hold_edge(
    requirer: &str,
    requirer_version: &str,
    bound: &str,
    kind: GraphHoldKind,
) -> GraphHoldEdge {
    GraphHoldEdge {
        requirer: requirer.to_string(),
        requirer_version: Version::new(requirer_version),
        requirement: format!("^{bound}"),
        bound: Version::new(bound),
        kind,
    }
}

fn violation_set(entries: &[(&str, &str)]) -> HashSet<(String, String)> {
    entries
        .iter()
        .map(|(name, version)| ((*name).to_string(), (*version).to_string()))
        .collect()
}

/// The circular-family shape: every floor edge holding the violation comes from requirers that
/// are themselves violations, so the effective constraints vanish and the dep becomes plannable.
#[test]
fn a_hold_from_co_moving_violations_is_discounted() {
    let mut zerovec = dep("zerovec", "0.11.8");
    zerovec.graph_floor = Some(Version::new("0.11.8"));
    zerovec.hold_edges = vec![
        hold_edge("icu_properties", "2.3.0", "0.11.8", GraphHoldKind::Floor),
        hold_edge("icu_normalizer", "2.3.0", "0.11.8", GraphHoldKind::Floor),
    ];
    let releases = [rel("0.11.2", 1), rel("0.11.8", 2)];
    let violations = violation_set(&[
        ("zerovec", "0.11.8"),
        ("icu_properties", "2.3.0"),
        ("icu_normalizer", "2.3.0"),
    ]);

    let effective = effective_hold(&zerovec, &releases, &violations);

    assert!(effective.discounted);
    assert_eq!(effective.dep.graph_floor, None);
    assert_eq!(effective.dep.graph_ceiling, None);
    assert!(effective.compliant_holder.is_none());
}

/// A compliant requirer's floor survives the discount and clamps the downgrade range without
/// holding the dep at its current version.
#[test]
fn a_compliant_floor_clamps_but_does_not_hold() {
    let mut zerovec = dep("zerovec", "0.11.8");
    zerovec.graph_floor = Some(Version::new("0.11.8"));
    zerovec.hold_edges = vec![
        hold_edge("icu_properties", "2.3.0", "0.11.8", GraphHoldKind::Floor),
        hold_edge("hayagriva", "0.10.1", "0.11.2", GraphHoldKind::Floor),
    ];
    let releases = [rel("0.11.0", 1), rel("0.11.2", 2), rel("0.11.8", 3)];
    let violations = violation_set(&[("zerovec", "0.11.8"), ("icu_properties", "2.3.0")]);

    let effective = effective_hold(&zerovec, &releases, &violations);

    assert!(effective.discounted);
    assert_eq!(effective.dep.graph_floor, Some(Version::new("0.11.2")));
    assert!(effective.compliant_holder.is_none());
}

/// A compliant requirer flooring the dep at its current version is a genuine hold, and the edge
/// is surfaced so the warning can name it.
#[test]
fn a_compliant_hold_at_current_stays_held_and_names_the_requirer() {
    let mut provider = dep("icu_provider", "2.3.0");
    provider.graph_floor = Some(Version::new("2.3.0"));
    provider.hold_edges = vec![
        hold_edge("icu_normalizer", "2.3.0", "2.3.0", GraphHoldKind::Floor),
        hold_edge("hayagriva", "0.10.1", "2.3.0", GraphHoldKind::Floor),
    ];
    let releases = [rel("2.2.0", 1), rel("2.3.0", 2)];
    let violations = violation_set(&[("icu_provider", "2.3.0"), ("icu_normalizer", "2.3.0")]);

    let effective = effective_hold(&provider, &releases, &violations);

    assert!(effective.discounted);
    assert_eq!(effective.dep.graph_floor, Some(Version::new("2.3.0")));
    let holder = effective
        .compliant_holder
        .expect("the compliant requirer must be surfaced for the warning");
    assert_eq!(holder.requirer, "hayagriva");
}

/// Without attribution the collapsed constraints stand: nothing is discounted and the verdict is
/// whatever the raw floor implies.
#[test]
fn missing_attribution_disables_discounting() {
    let mut provider = dep("icu_provider", "2.3.0");
    provider.graph_floor = Some(Version::new("2.3.0"));
    let releases = [rel("2.2.0", 1), rel("2.3.0", 2)];
    let violations = violation_set(&[("icu_provider", "2.3.0")]);

    let effective = effective_hold(&provider, &releases, &violations);

    assert!(!effective.discounted);
    assert_eq!(effective.dep.graph_floor, Some(Version::new("2.3.0")));
    assert!(effective.compliant_holder.is_none());
}

/// An exact-pin ceiling from a violating requirer is discounted with it; one from a compliant
/// requirer keeps capping the node and is surfaced as the holder.
#[test]
fn ceiling_edges_follow_their_requirers() {
    let mut serde = dep("serde", "1.0.300");
    serde.graph_ceiling = Some(Version::new("1.0.300"));
    serde.hold_edges = vec![hold_edge(
        "fresh-pinner",
        "9.9.9",
        "1.0.300",
        GraphHoldKind::Ceiling,
    )];
    let releases = [rel("1.0.200", 1), rel("1.0.300", 2)];
    let violations = violation_set(&[("serde", "1.0.300"), ("fresh-pinner", "9.9.9")]);

    let discounted = effective_hold(&serde, &releases, &violations);
    assert!(discounted.discounted);
    assert_eq!(discounted.dep.graph_ceiling, None);
    assert!(discounted.compliant_holder.is_none());

    let compliant_only = violation_set(&[("serde", "1.0.300")]);
    let kept = effective_hold(&serde, &releases, &compliant_only);
    assert!(!kept.discounted);
    assert_eq!(kept.dep.graph_ceiling, Some(Version::new("1.0.300")));
    let holder = kept
        .compliant_holder
        .expect("the pinning requirer must be surfaced for the warning");
    assert_eq!(holder.requirer, "fresh-pinner");
}

/// A declared dependency's upgrade targets disregard a third-party exact pin's ceiling, while an
/// undeclared dependency and a cap without attribution keep it.
#[test]
fn upgrade_view_lifts_only_an_attributed_ceiling_on_a_declared_dependency() {
    let mut shared = dep("wasm-bindgen-shared", "0.2.104");
    shared.graph_ceiling = Some(shared.current.clone());
    shared.graph_floor = Some(shared.current.clone());
    shared.hold_edges = vec![hold_edge(
        "wasm-bindgen-backend",
        "0.2.104",
        "0.2.104",
        GraphHoldKind::Ceiling,
    )];

    // The declared dependency is judged uncapped, and keeps its floor and the pin's evidence.
    let declared = upgrade_view(&shared);
    assert_eq!(declared.graph_ceiling, None);
    assert_eq!(declared.graph_floor, shared.graph_floor);
    assert_eq!(declared.hold_edges, shared.hold_edges);

    // An undeclared one follows its requirers instead.
    shared.direct = false;
    assert_eq!(upgrade_view(&shared).graph_ceiling, shared.graph_ceiling);

    // Without attribution the cap's source is unknown.
    shared.direct = true;
    shared.hold_edges.clear();
    assert_eq!(upgrade_view(&shared).graph_ceiling, shared.graph_ceiling);
}

/// A release on the major line `line`, which [`rel`] leaves unclassified.
fn rel_on(version: &str, order: u8, line: &str) -> Release {
    Release {
        major: MajorKey(line.to_string()),
        ..rel(version, order)
    }
}

#[test]
fn crossing_a_line_needs_both_versions_classified() {
    let releases = [
        rel_on("48.0.7", 1, "48"),
        rel_on("48.0.8", 2, "48"),
        rel_on("50.0.1", 3, "50"),
    ];
    assert!(crosses_line(
        &releases,
        &Version::new("48.0.7"),
        &Version::new("50.0.1")
    ));
    assert!(!crosses_line(
        &releases,
        &Version::new("48.0.7"),
        &Version::new("48.0.8")
    ));
    // An unknown version cannot prove a line change.
    assert!(!crosses_line(
        &releases,
        &Version::new("48.0.7"),
        &Version::new("51.0.0")
    ));
}

/// The internals a crossing requirer pins, and the crates only those internals require, follow the
/// requirer off its line; a node one staying requirer still holds, a declared node, and a node
/// without attribution keep being planned on their own.
#[test]
fn nodes_whose_every_requirer_leaves_its_line_follow_it() {
    let held = |name: &str, version: &str, requirers: &[(&str, &str)], kind: GraphHoldKind| {
        let mut dependency = dep(name, version);
        dependency.direct = false;
        dependency.hold_edges = requirers
            .iter()
            .map(|(requirer, at)| hold_edge(requirer, at, version, kind))
            .collect();
        dependency
    };
    let pinned = |name: &str, version: &str, requirers: &[(&str, &str)]| {
        held(name, version, requirers, GraphHoldKind::Ceiling)
    };
    let mut declared = pinned("declared-internal", "48.0.7", &[("wasmtime", "48.0.7")]);
    declared.direct = true;
    let deps = [
        dep("wasmtime", "48.0.7"),
        pinned("wasmtime-environ", "48.0.7", &[("wasmtime", "48.0.7")]),
        // Only pinned by a node that follows, so it follows too.
        pinned(
            "cranelift-bforest",
            "0.135.7",
            &[("wasmtime-environ", "48.0.7")],
        ),
        // A requirer staying on its line still holds it.
        pinned(
            "shared",
            "1.2.0",
            &[("wasmtime", "48.0.7"), ("unrelated", "3.0.0")],
        ),
        // A ranged requirement follows too: the successor's own requirement is unknown here.
        held(
            "ranged",
            "1.0.0",
            &[("wasmtime", "48.0.7")],
            GraphHoldKind::Floor,
        ),
        declared,
        pinned("unattributed", "1.0.0", &[]),
    ];

    let leaving = line_leaving_nodes(&deps, violation_set(&[("wasmtime", "48.0.7")]));

    assert_eq!(
        leaving,
        violation_set(&[
            ("wasmtime", "48.0.7"),
            ("wasmtime-environ", "48.0.7"),
            ("cranelift-bforest", "0.135.7"),
            ("ranged", "1.0.0"),
        ])
    );
}

fn change(name: &str, from: &str, to: &str) -> Change {
    Change {
        package: PackageId::new(ToolId("mock"), name, None),
        from: Version::new(from),
        to: Version::new(to),
        kind: UpdateKind::Minor,
        downgrade: false,
        direct: true,
        members: Vec::new(),
    }
}

#[test]
fn planned_changes_restore_stable_order_after_concurrent_fetches() {
    let mut changes = vec![
        change("referencing", "0.46.5", "0.46.6"),
        change("jsonschema", "0.46.5", "0.46.6"),
    ];

    sort_planned_changes(&mut changes);

    assert_eq!(
        changes
            .iter()
            .map(|change| change.package.name.as_str())
            .collect::<Vec<_>>(),
        vec!["jsonschema", "referencing"]
    );
}

#[test]
fn collateral_rows_keep_a_held_candidates_real_movement() {
    let planned = vec![change("referencing", "0.46.5", "0.46.6")];
    // The adapter reported the held candidate's real float (an off-target row for a planned
    // package) and an unplanned transitive move; the plan's own claimed row is the only one
    // excluded from collateral.
    let applied = vec![
        change("referencing", "0.46.5", "0.46.6"),
        change("referencing", "0.46.5", "0.46.10"),
        change("quote", "1.0.44", "1.0.45"),
    ];

    let collateral = collateral_rows(&applied, &planned);

    assert_eq!(
        collateral
            .iter()
            .map(|change| (change.package.name.as_str(), change.to.as_str()))
            .collect::<Vec<_>>(),
        vec![("referencing", "0.46.10"), ("quote", "1.0.45")],
        "a package-level filter would drop the held candidate's movement row"
    );
}

/// Two copies of one transitive converging on one target are two changes, and only the planned
/// copy's row is the plan's own: the other copy's move is collateral and must surface.
#[test]
fn collateral_rows_keep_a_sibling_copy_move_to_a_planned_target() {
    let planned = vec![change("seroval", "1.6.11", "1.7.5")];
    let applied = vec![
        change("seroval", "1.6.11", "1.7.5"),
        change("seroval", "1.7.4", "1.7.5"),
    ];

    let collateral = collateral_rows(&applied, &planned);

    assert_eq!(
        collateral
            .iter()
            .map(|change| (change.from.as_str(), change.to.as_str()))
            .collect::<Vec<_>>(),
        vec![("1.7.4", "1.7.5")],
        "a source-blind filter would drop the other copy's move"
    );
}

/// The regeneration note for a followed generated manifest speaks in the run's mood — a preview
/// or dry run has rewritten nothing the user keeps — and names the manifest as its path so a
/// consumer can key on it.
#[test]
fn followed_manifest_warning_matches_the_run_mood() {
    let rel = camino::Utf8Path::new("crates/workspace-hack/Cargo.toml");
    let landed = followed_manifest_warning(rel, false);
    let dry = followed_manifest_warning(rel, true);
    for warning in [&landed, &dry] {
        assert_eq!(warning.kind, cooldown_core::DiagnosticKind::StaleLock);
        assert_eq!(warning.path.as_deref(), Some(rel.as_str()));
        assert!(warning.message.contains("cargo hakari generate"));
    }
    assert!(
        landed.message.contains("was rewritten"),
        "{}",
        landed.message
    );
    assert!(dry.message.contains("would rewrite"), "{}", dry.message);
    assert!(!dry.message.contains("was rewritten"), "{}", dry.message);
}

#[test]
fn verify_applied_targets_turns_unreached_planned_success_into_skip() {
    let planned = vec![change("serde", "1.0.0", "1.0.1")];
    let report = ApplyReport {
        applied: planned.clone(),
        ..ApplyReport::default()
    };

    let verified = verify_applied_targets(report, &planned, &[dep("serde", "1.0.0")]);

    assert_eq!(verified.applied, []);
    let [skip] = verified.skipped.as_slice() else {
        panic!("one skip: {:?}", verified.skipped);
    };
    // A miss shows only that the target did not land, so no requirer is blamed for a cap.
    assert_eq!(skip.reason, SkipReason::ResolverConflict);
    assert_eq!(skip.change.package.name, "serde");
    assert_eq!(skip.offending, None);
    assert_eq!(
        skip.detail.as_deref(),
        Some("requested 1.0.1, resolved 1.0.0")
    );
}

/// An overshoot is reported as what landed, not as a ceiling below the target (#220).
#[test]
fn verify_applied_targets_reports_an_overshoot_as_what_resolved() {
    let planned = vec![change("lodash", "4.0.0", "4.1.0")];
    let report = ApplyReport {
        applied: planned.clone(),
        ..ApplyReport::default()
    };

    let verified = verify_applied_targets(report, &planned, &[dep("lodash", "4.1.2")]);

    let [skip] = verified.skipped.as_slice() else {
        panic!("one skip: {:?}", verified.skipped);
    };
    assert_eq!(skip.reason, SkipReason::ResolverConflict);
    assert_eq!(
        skip.detail.as_deref(),
        Some("requested 4.1.0, resolved 4.1.2")
    );
}

#[test]
fn verify_applied_targets_keys_same_package_by_target_version() {
    let landed = change("serde", "1.0.0", "1.0.1");
    let missed = change("serde", "1.0.0", "1.0.2");
    let planned = vec![landed.clone(), missed.clone()];
    let report = ApplyReport {
        applied: planned.clone(),
        ..ApplyReport::default()
    };

    let verified = verify_applied_targets(report, &planned, &[dep("serde", "1.0.1")]);

    assert_eq!(verified.applied, vec![landed]);
    assert_eq!(verified.skipped.len(), 1);
    assert_eq!(verified.skipped[0].change, missed);
}

#[test]
fn verify_applied_targets_requires_the_planned_direct_member_to_land() {
    let mut planned_change = change("nix", "0.28.0", "0.31.3");
    planned_change.members = vec![member("micromux-mcp", "crates/micromux-mcp")];
    let planned = vec![planned_change.clone()];
    let report = ApplyReport {
        applied: planned.clone(),
        ..ApplyReport::default()
    };
    let mut old_dep = dep("nix", "0.28.0");
    old_dep.members = vec![member("micromux-mcp", "crates/micromux-mcp")];
    let mut other_member_dep = dep("nix", "0.31.3");
    other_member_dep.members = vec![member("micromux", "crates/micromux")];

    let verified = verify_applied_targets(report, &planned, &[old_dep, other_member_dep]);

    assert_eq!(verified.applied, []);
    assert_eq!(verified.skipped.len(), 1);
    assert_eq!(verified.skipped[0].change, planned_change);
}

#[test]
fn verify_applied_targets_rejects_a_target_reached_through_a_sibling_entry() {
    // A member that declares the crate twice ([dependencies] toml = "1" beside
    // [build-dependencies] toml = "0.5") resolves the target version before the planned 0.5.x
    // move is even attempted.
    // As long as the member's old direct line survives, the change has not landed — the sibling
    // edge must not verify it as applied (it would report an upgrade the lock never took, on every
    // run, forever).
    let mut planned_change = change("toml", "0.5.11", "1.1.2");
    planned_change.members = vec![member("rawloader", "rawloader")];
    let planned = vec![planned_change.clone()];
    let report = ApplyReport {
        applied: planned.clone(),
        ..ApplyReport::default()
    };
    let mut old_line = dep("toml", "0.5.11");
    old_line.members = vec![member("rawloader", "rawloader")];
    let mut new_line = dep("toml", "1.1.2");
    new_line.members = vec![member("rawloader", "rawloader")];

    let verified = verify_applied_targets(report, &planned, &[old_line.clone(), new_line.clone()]);

    assert_eq!(verified.applied, []);
    assert_eq!(verified.skipped.len(), 1);
    assert_eq!(verified.skipped[0].change, planned_change);
    assert_eq!(
        verified.skipped[0].detail.as_deref(),
        Some(
            "toml 0.5.11 did not move to 1.1.2 in every member that declares it; there the \
             resolved graph shows 0.5.11, 1.1.2"
        )
    );

    // Once the old line is gone — or survives only transitively (another crate's requirement,
    // not the member's own entry) — the member's move has landed.
    let report = ApplyReport {
        applied: planned.clone(),
        ..ApplyReport::default()
    };
    old_line.direct = false;
    let verified = verify_applied_targets(report, &planned, &[old_line, new_line]);
    assert_eq!(verified.applied.len(), 1);
    assert!(verified.skipped.is_empty());
}

#[test]
fn verify_applied_targets_keeps_each_held_member_when_targets_collide() {
    // Two members bump the same crate to the same target from different current versions, so the
    // changes share (name, registry, to) and differ only by member.
    // Both are held; neither may be dropped by a member-blind key collapsing them into a single
    // skip.
    let mut held_a = change("nix", "0.28.0", "0.31.3");
    held_a.members = vec![member("app-a", "crates/app-a")];
    let mut held_b = change("nix", "0.30.0", "0.31.3");
    held_b.members = vec![member("app-b", "crates/app-b")];
    let planned = vec![held_a.clone(), held_b.clone()];
    let report = ApplyReport {
        applied: planned.clone(),
        ..ApplyReport::default()
    };
    let mut a_dep = dep("nix", "0.28.0");
    a_dep.members = vec![member("app-a", "crates/app-a")];
    let mut b_dep = dep("nix", "0.30.0");
    b_dep.members = vec![member("app-b", "crates/app-b")];

    let verified = verify_applied_targets(report, &planned, &[a_dep, b_dep]);

    assert_eq!(verified.applied, []);
    assert_eq!(verified.skipped.len(), 2);
    let held: Vec<&Change> = verified.skipped.iter().map(|skip| &skip.change).collect();
    assert!(held.contains(&&held_a));
    assert!(held.contains(&&held_b));
}

/// Transitive members only attribute a copy, so two rows for one copy's move that differ only in
/// the members reaching it are one change and get one skip.
#[test]
fn verify_applied_targets_does_not_split_transitive_attribution_by_member() {
    let mut held_a = change("shared", "1.0.0", "1.2.0");
    held_a.direct = false;
    held_a.members = vec![member("app-a", "crates/app-a")];
    let mut held_b = change("shared", "1.0.0", "1.2.0");
    held_b.direct = false;
    held_b.members = vec![member("app-b", "crates/app-b")];
    let planned = vec![held_a.clone(), held_b];
    let report = ApplyReport {
        applied: planned.clone(),
        ..ApplyReport::default()
    };

    let verified = verify_applied_targets(report, &planned, &[dep("shared", "1.0.0")]);

    assert_eq!(verified.applied, []);
    assert_eq!(verified.skipped.len(), 1);
    assert_eq!(verified.skipped[0].change, held_a);
}

/// Two copies of one transitive converging on one target are two changes, so when neither
/// reaches it, each keeps its own hold instead of collapsing into the first one's.
#[test]
fn verify_applied_targets_keeps_each_held_copy_when_targets_collide() {
    let mut older = change("shared", "1.0.0", "1.2.0");
    older.direct = false;
    let mut newer = change("shared", "1.1.0", "1.2.0");
    newer.direct = false;
    let planned = vec![older.clone(), newer.clone()];
    let report = ApplyReport {
        applied: planned.clone(),
        ..ApplyReport::default()
    };

    let verified = verify_applied_targets(
        report,
        &planned,
        &[dep("shared", "1.0.0"), dep("shared", "1.1.0")],
    );

    assert_eq!(verified.applied, []);
    let held: Vec<&Change> = verified.skipped.iter().map(|skip| &skip.change).collect();
    assert_eq!(held, vec![&older, &newer]);
}

#[test]
fn verify_applied_targets_keeps_lock_diff_collateral_outside_dependency_graph() {
    let planned_change = change("serde", "1.0.0", "1.0.1");
    let collateral = change("itoa", "1.0.0", "1.0.1");
    let report = ApplyReport {
        applied: vec![planned_change.clone(), collateral.clone()],
        ..ApplyReport::default()
    };

    let verified = verify_applied_targets(
        report,
        std::slice::from_ref(&planned_change),
        &[dep("serde", "1.0.1")],
    );

    assert_eq!(verified.applied, vec![planned_change, collateral]);
    assert!(verified.skipped.is_empty());
}

#[test]
fn planned_changes_landed_rejects_collateral_only_results() {
    let planned = change("serde", "1.0.0", "1.0.1");
    let collateral = change("itoa", "1.0.0", "1.0.1");
    let applied = HashSet::from([ChangeKey::of(&collateral)]);

    assert!(!planned_changes_landed(&[planned], &applied));
}

/// Another copy's move onto a planned copy's target lands nothing of the plan, so a batch whose
/// only applied row is that move is not committed as the planned copy's landing.
#[test]
fn planned_changes_landed_rejects_a_sibling_copy_move_to_the_target() {
    let mut planned = change("shared", "1.0.0", "1.2.0");
    planned.direct = false;
    let mut sibling = change("shared", "1.1.0", "1.2.0");
    sibling.direct = false;
    let applied = HashSet::from([ChangeKey::of(&sibling)]);

    assert!(!planned_changes_landed(&[planned], &applied));
}

fn applied_item(name: &str, from: &str, to: &str, downgrade: bool) -> UpgradeItem {
    UpgradeItem {
        name: name.to_string(),
        tool: "cargo".to_string(),
        project: ".".to_string(),
        direct: false,
        downgrade,
        members: Vec::new(),
        registry: Some("crates.io".to_string()),
        from: from.to_string(),
        to: to.to_string(),
        kind: UpdateKind::Minor,
        applied: true,
        skipped: None,
        error: None,
        edge: None,
        security: None,
    }
}

fn edge_item(dependent: &str, from: &str, to: &str) -> UpgradeItem {
    let mut item = applied_item("dep", from, to, false);
    item.edge = Some(crate::app::UpgradeEdgeInfo {
        dependent: dependent.to_string(),
        dependent_version: "1.0.0".to_string(),
        dependent_source: None,
        action: EdgeBindingAction::Rebound,
        detail: None,
    });
    item
}

fn no_prior() -> HashSet<BaselineViolation> {
    HashSet::new()
}

fn violations(items: &[(&str, &str)]) -> HashSet<BaselineViolation> {
    items
        .iter()
        .map(|(name, version)| violation(name, version, Some("crates.io")))
        .collect()
}

fn violation(name: &str, version: &str, registry: Option<&str>) -> BaselineViolation {
    violation_for(ToolId("cargo"), name, version, registry)
}

fn violation_for(
    tool: ToolId,
    name: &str,
    version: &str,
    registry: Option<&str>,
) -> BaselineViolation {
    BaselineViolation {
        package: PackageId::new(tool, name, registry.map(ToString::to_string)),
        version: Version::new(version),
    }
}

/// One batch per row — the chronological shape (each leg from its own batch merge) the collapse
/// exists for; tests that need same-batch siblings pass their own ordinals.
fn per_row_batches(idx: usize) -> usize {
    idx
}

fn no_kind(_: &str, _: &str) -> Option<UpdateKind> {
    None
}

fn none_introduced(_: &UpgradeItem) -> bool {
    false
}

/// #189: a crate an upgrade pulls in arrives at its newest version, and the reconcile matures it.
/// The only leg the report sees starts at a version the user never had, so it gets no row.
#[test]
fn collapse_drops_a_leg_from_a_version_the_pass_introduced() {
    let mut items = vec![
        applied_item("regex-automata", "0.4.19", "0.4.14", true),
        applied_item("regex", "1.7.0", "1.12.4", false),
    ];
    let removed = collapse_applied_legs(
        &mut items,
        ".",
        "cargo",
        &no_prior(),
        per_row_batches,
        no_kind,
        |item| item.name == "regex-automata" && item.from == "0.4.19",
    );
    assert_eq!(items.len(), 1, "only the planned move remains: {items:?}");
    assert_eq!(items[0].name, "regex");
    assert_eq!(
        removed,
        [0],
        "the caller shifts its batch boundaries by the removed rows"
    );
}

/// A build-backend floor raise is a manifest move no graph read sees: a lock copy of the same name
/// arriving at the old floor's version must not take the floor's row with it, while a move from
/// that lock copy is still one the user never saw.
#[test]
fn a_floor_raise_is_not_mistaken_for_a_lock_copy_the_pass_introduced() {
    let package = PackageId::new(ToolId("uv"), "hatchling", Some("pypi".to_string()));
    let introduced = HashSet::from([(package.clone(), Version::new("1.0.0"))]);
    let floor_moves = HashSet::from([(package, Version::new("1.0.0"), Version::new("1.1.0"))]);
    let row = |from: &str, to: &str| {
        let mut item = applied_item("hatchling", from, to, false);
        item.registry = Some("pypi".to_string());
        item
    };
    assert!(!starts_at_introduced_pin(
        &row("1.0.0", "1.1.0"),
        ToolId("uv"),
        &introduced,
        &floor_moves
    ));
    assert!(starts_at_introduced_pin(
        &row("1.0.0", "0.9.0"),
        ToolId("uv"),
        &introduced,
        &floor_moves
    ));
    assert!(!starts_at_introduced_pin(
        &row("0.8.0", "0.9.0"),
        ToolId("uv"),
        &introduced,
        &floor_moves
    ));
}

/// A version the pass passed through is not the start of a chain that began at a version the
/// user had: the net row still runs from the user's version.
#[test]
fn collapse_keeps_a_chain_through_an_introduced_version() {
    let mut items = vec![
        applied_item("quote", "1.0.44", "1.0.46", false),
        applied_item("quote", "1.0.46", "1.0.45", true),
    ];
    collapse_applied_legs(
        &mut items,
        ".",
        "cargo",
        &no_prior(),
        per_row_batches,
        no_kind,
        |item| item.from == "1.0.46",
    );
    assert_eq!(items.len(), 1);
    assert_eq!(
        (items[0].from.as_str(), items[0].to.as_str()),
        ("1.0.44", "1.0.45")
    );
}

#[test]
fn restore_conflict_does_not_claim_rows_from_an_earlier_committed_batch() {
    let mut committed = BatchOutcome::default();
    committed
        .items
        .push(applied_item("kept", "1.0.0", "1.1.0", false));
    committed
        .edge_items
        .push(edge_item("consumer", "1.0.0", "1.1.0"));
    committed.mark_committed(CommittedBatch {
        violations_after: HashSet::new(),
        crossings_after: HashSet::new(),
        admitted_crossings: HashSet::new(),
        reconcile_needed: false,
        native_edit: None,
    });
    let mut failed = BatchOutcome::default();
    failed.errors.push(Diagnostic::new(
        DiagnosticKind::LockConflict,
        "later batch could not restore",
    ));

    let conflict = indeterminate_trial(vec![committed, failed]);

    assert!(conflict.has_restore_conflict());
    assert_eq!(conflict.items, []);
    assert_eq!(conflict.edge_items, []);
    assert_eq!(conflict.errors.len(), 1);
}

#[test]
fn residual_gate_flags_a_replacement_violating_version() {
    let before = violations(&[("t", "0.5.0")]);
    let after = violations(&[("t", "0.6.0")]);

    assert_eq!(
        newly_introduced_violations(&before, &after),
        vec![violation("t", "0.6.0", Some("crates.io"))]
    );
}

#[test]
fn residual_gate_allows_an_unchanged_pre_existing_violation() {
    let before = violations(&[("t", "0.5.0")]);
    assert_eq!(newly_introduced_violations(&before, &before), []);
}

#[test]
fn residual_gate_flags_an_added_version_line_for_a_dirty_package() {
    let before = violations(&[("t", "0.5.0")]);
    let after = violations(&[("t", "0.5.0"), ("t", "1.0.0")]);

    assert_eq!(
        newly_introduced_violations(&before, &after),
        vec![violation("t", "1.0.0", Some("crates.io"))]
    );
}

#[test]
fn residual_gate_flags_a_new_dirty_package() {
    let before = violations(&[("t", "0.5.0")]);
    let after = violations(&[("other", "2.0.0"), ("t", "0.5.0")]);

    assert_eq!(
        newly_introduced_violations(&before, &after),
        vec![violation("other", "2.0.0", Some("crates.io"))]
    );
}

#[test]
fn residual_gate_distinguishes_same_version_from_two_sources() {
    let from_registry_a = violation("foo", "1.0.0", Some("registry-a"));
    let from_registry_b = violation("foo", "1.0.0", Some("registry-b"));
    let before = HashSet::from([from_registry_a.clone()]);
    let after = HashSet::from([from_registry_a, from_registry_b.clone()]);

    assert_eq!(
        newly_introduced_violations(&before, &after),
        vec![from_registry_b]
    );
}

#[test]
fn graph_violation_state_remains_distinct_for_source_twins() {
    let mut registry_a = dep("foo", "1.0.0");
    registry_a.package.registry = Some("registry-a".to_string());
    registry_a.graph_floor = Some(Version::new("0.9.0"));
    let mut registry_b = dep("foo", "1.0.0");
    registry_b.package.registry = Some("registry-b".to_string());
    registry_b.graph_floor = Some(Version::new("1.0.0"));
    let mut violations = std::collections::HashMap::new();

    insert_graph_violation(&mut violations, &registry_a);
    insert_graph_violation(&mut violations, &registry_b);

    assert_eq!(violations.len(), 2);
    assert_eq!(
        violations.get(&violation_for(
            ToolId("mock"),
            "foo",
            "1.0.0",
            Some("registry-a")
        )),
        Some(&true)
    );
    assert_eq!(
        violations.get(&violation_for(
            ToolId("mock"),
            "foo",
            "1.0.0",
            Some("registry-b")
        )),
        Some(&false)
    );
}

#[test]
fn residual_gate_flags_replacement_by_a_source_distinct_package() {
    let before = HashSet::from([violation("foo", "1.0.0", Some("registry-a"))]);
    let replacement = violation("foo", "1.0.0", Some("registry-b"));
    let after = HashSet::from([replacement.clone()]);

    assert_eq!(
        newly_introduced_violations(&before, &after),
        vec![replacement]
    );
}

fn crossing(name: &str, version: &str) -> BaselineViolation {
    violation_for(ToolId("mock"), name, version, None)
}

/// Versions the starting graph already held outside the ceiling stay authorized; any other
/// version outside it is a crossing, including one that rises beside an authorized copy.
#[test]
fn only_authorized_versions_may_stay_outside_a_ceiling() {
    let allowed = HashSet::from([crossing("foo", "2.0.0")]);

    // Unchanged
    assert_eq!(unauthorized_crossings(&allowed, &allowed), []);
    // A second copy beside the authorized one, and a version that replaced it
    let after = HashSet::from([crossing("foo", "2.0.0"), crossing("foo", "3.0.0")]);
    assert_eq!(
        unauthorized_crossings(&after, &allowed),
        vec![crossing("foo", "3.0.0")]
    );
    let after = HashSet::from([crossing("foo", "2.1.0")]);
    assert_eq!(
        unauthorized_crossings(&after, &allowed),
        vec![crossing("foo", "2.1.0")]
    );
    // The same version from another source is another package.
    let twin = violation_for(ToolId("mock"), "foo", "2.0.0", Some("mirror"));
    assert_eq!(
        unauthorized_crossings(&HashSet::from([twin.clone()]), &allowed),
        vec![twin]
    );
}

/// Only a planned move of an authorized version that landed authorizes its target.
#[test]
fn a_planned_move_authorizes_only_a_continuation_of_an_authorized_version() {
    let allowed = HashSet::from([crossing("foo", "2.0.0")]);
    let admitted = |planned: Change, applied: &[Change]| {
        let applied = applied.iter().map(ChangeKey::of).collect();
        admitted_crossings(&[planned], &applied, &allowed)
    };

    // Continuing the authorized copy
    let continued = change("foo", "2.0.0", "2.1.0");
    assert_eq!(
        admitted(continued.clone(), std::slice::from_ref(&continued)),
        HashSet::from([crossing("foo", "2.1.0")])
    );
    // The same move held, while another copy lands on its target as collateral
    assert_eq!(
        admitted(continued, &[change("foo", "1.9.0", "2.1.0")]),
        HashSet::new()
    );
    // Maturing down a version only the trial put above the ceiling
    let matured = change("foo", "2.2.0", "2.1.0");
    assert_eq!(
        admitted(matured.clone(), std::slice::from_ref(&matured)),
        HashSet::new()
    );
    // A move retargeted onto another package identity, such as a Go path major
    let mut retargeted = change("foo/v3", "2.0.0", "3.0.0");
    retargeted.package = PackageId::new(ToolId("mock"), "foo/v3", None);
    assert_eq!(
        admitted(retargeted.clone(), std::slice::from_ref(&retargeted)),
        HashSet::new()
    );
}

#[test]
fn planned_baseline_violations_preserve_source_identity() {
    let registry_a = violation("foo", "1.0.0", Some("registry-a"));
    let registry_b = violation("foo", "1.0.0", Some("registry-b"));

    let planned = plan_baseline_violations(&HashSet::from([registry_b, registry_a]));

    assert_eq!(planned.len(), 2);
    assert_eq!(planned[0].package.registry.as_deref(), Some("registry-a"));
    assert_eq!(planned[1].package.registry.as_deref(), Some("registry-b"));
}

#[test]
fn policy_violation_labels_include_a_redacted_source() {
    let violation = violation(
        "foo",
        "1.0.0",
        Some("git+https://token@example.com/private/repo.git?access_token=secret"),
    );

    assert_eq!(
        package_label(&violation.package),
        "foo from git:example.com/private/repo"
    );
    assert_eq!(
        violation_identity(&violation),
        "foo@1.0.0 from git:example.com/private/repo"
    );
}

#[test]
fn package_labels_omit_default_registry_noise() {
    for (tool, registry) in [
        (ToolId("cargo"), "crates.io"),
        (ToolId("npm"), "npm"),
        (ToolId("pnpm"), "npm"),
        (ToolId("yarn"), "npm"),
        (ToolId("bun"), "npm"),
    ] {
        let package = PackageId::new(tool, "package", Some(registry.to_string()));
        assert_eq!(package_label(&package), "package");
    }

    let alternate = PackageId::new(
        ToolId("npm"),
        "package",
        Some("registry.example".to_string()),
    );
    assert_eq!(package_label(&alternate), "package from registry.example");
}

/// Two coexisting copies moved simultaneously in ONE batch merely happen to touch versions
/// (`4.17.19 → 4.17.20` beside `4.17.20 → 4.17.21`); chaining them would fabricate a single net
/// row and hide that a `4.17.20` copy still exists. One report emits one row per copy, so
/// chronology requires distinct batches.
#[test]
fn collapse_keeps_same_batch_sibling_moves_apart() {
    let mut items = vec![
        applied_item("lodash", "4.17.19", "4.17.20", false),
        applied_item("lodash", "4.17.20", "4.17.21", false),
    ];
    collapse_applied_legs(
        &mut items,
        ".",
        "cargo",
        &no_prior(),
        |_| 0,
        no_kind,
        none_introduced,
    );
    assert_eq!(items.len(), 2, "sibling copies keep their own rows");
    assert_eq!(
        (items[0].from.as_str(), items[0].to.as_str()),
        ("4.17.19", "4.17.20")
    );
    assert_eq!(
        (items[1].from.as_str(), items[1].to.as_str()),
        ("4.17.20", "4.17.21")
    );
}

#[test]
fn collapse_merges_float_then_reconcile_into_a_net_forward_row() {
    // The forward batch floats `quote` up (collateral); the reconcile pass matures it back down.
    let mut items = vec![
        applied_item("quote", "1.0.44", "1.0.46", false),
        applied_item("quote", "1.0.46", "1.0.45", true),
    ];
    collapse_applied_legs(
        &mut items,
        ".",
        "cargo",
        &no_prior(),
        per_row_batches,
        no_kind,
        none_introduced,
    );
    assert_eq!(items.len(), 1, "the two legs collapse to one net row");
    assert_eq!(items[0].from, "1.0.44");
    assert_eq!(items[0].to, "1.0.45");
    assert!(
        !items[0].downgrade,
        "the net move (1.0.44 → 1.0.45) is forward"
    );
}

/// The security block describes the row's *target*, so the collapsed row must carry the final
/// leg's — the first leg's names a version the row no longer reports.
#[test]
fn collapse_carries_the_final_legs_security_block() {
    let security = |id: &str, version: &str| {
        Some(crate::app::SecurityInfo {
            version: version.to_string(),
            fixes: vec![id.to_string()],
            severity: cooldown_core::AdvisorySeverity::High,
            source: cooldown_core::AdvisorySourceId("osv"),
            applied: true,
        })
    };
    let mut items = vec![
        applied_item("quote", "1.0.44", "1.0.46", false),
        applied_item("quote", "1.0.46", "1.0.45", true),
    ];
    items[0].security = security("GHSA-first", "1.0.46");
    items[1].security = security("GHSA-net", "1.0.45");
    collapse_applied_legs(
        &mut items,
        ".",
        "cargo",
        &no_prior(),
        per_row_batches,
        no_kind,
        none_introduced,
    );
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].to, "1.0.45");
    assert_eq!(
        items[0].security.as_ref().map(|security| &security.version),
        Some(&"1.0.45".to_string()),
        "the block must describe the net target"
    );
}

#[test]
fn collapse_reclassifies_kind_against_the_net_target_when_available() {
    // The first leg is a minor float-up, but the committed net row is only a patch move.
    // The report kind should describe the collapsed row, not the phantom intermediate.
    let mut items = vec![
        applied_item("quote", "1.0.0", "1.1.0", false),
        applied_item("quote", "1.1.0", "1.0.1", true),
    ];
    collapse_applied_legs(
        &mut items,
        ".",
        "cargo",
        &no_prior(),
        per_row_batches,
        |from, to| {
            if from == "1.0.0" && to == "1.0.1" {
                Some(UpdateKind::Patch)
            } else {
                None
            }
        },
        none_introduced,
    );
    assert_eq!(items.len(), 1);
    assert_eq!(
        (items[0].from.as_str(), items[0].to.as_str()),
        ("1.0.0", "1.0.1")
    );
    assert_eq!(items[0].kind, UpdateKind::Patch);
    assert!(!items[0].downgrade);
}

#[test]
fn collapse_merges_two_fix_rounds_into_one_net_downgrade_row() {
    // `fix` can move one package in consecutive rounds: a round-1 collateral leg (1.5 → 1.4)
    // followed by the round-2 downgrade the re-plan schedules (1.4 → 1.3). The fixpoint exit
    // collapses those chronological legs into the single net row, exactly as the `upgrade` exit
    // paths sharing this report vocabulary do.
    let mut items = vec![
        applied_item("b", "1.5.0", "1.4.0", true),
        applied_item("b", "1.4.0", "1.3.0", true),
    ];
    collapse_applied_legs(
        &mut items,
        ".",
        "cargo",
        &no_prior(),
        per_row_batches,
        no_kind,
        none_introduced,
    );
    assert_eq!(items.len(), 1, "two fix rounds report one net movement");
    assert_eq!(
        (items[0].from.as_str(), items[0].to.as_str()),
        ("1.5.0", "1.3.0")
    );
    assert!(items[0].downgrade, "the net move stays a downgrade");
}

#[test]
fn collapse_drops_a_package_that_floats_up_then_fully_back() {
    let mut items = vec![
        applied_item("quote", "1.0.44", "1.0.46", false),
        applied_item("quote", "1.0.46", "1.0.44", true),
    ];
    collapse_applied_legs(
        &mut items,
        ".",
        "cargo",
        &no_prior(),
        per_row_batches,
        no_kind,
        none_introduced,
    );
    assert!(
        items.is_empty(),
        "no net move: the package is dropped from the report"
    );
}

#[test]
fn collapse_keeps_single_leg_rows_including_a_genuine_downgrade() {
    // A direct forward bump and a pre-existing too-fresh transitive matured down in one leg each
    // stay as they are — only multi-leg float-then-reconcile chains merge.
    let mut a = applied_item("a", "1.0.0", "1.1.0", false);
    a.direct = true;
    let mut items = vec![a, applied_item("referencing", "0.46.6", "0.46.5", true)];
    collapse_applied_legs(
        &mut items,
        ".",
        "cargo",
        &no_prior(),
        per_row_batches,
        no_kind,
        none_introduced,
    );
    assert_eq!(items.len(), 2);
    let refr = items
        .iter()
        .find(|item| item.name == "referencing")
        .expect("referencing row");
    assert_eq!((refr.from.as_str(), refr.to.as_str()), ("0.46.6", "0.46.5"));
    assert!(refr.downgrade, "a single-leg downgrade is preserved");
}

#[test]
fn collapse_does_not_merge_across_projects() {
    let mut first = applied_item("quote", "1.0.44", "1.0.46", false);
    first.project = "a".to_string();
    let mut second = applied_item("quote", "1.0.46", "1.0.45", true);
    second.project = "b".to_string();
    let mut items = vec![first, second];
    collapse_applied_legs(
        &mut items,
        "a",
        "cargo",
        &no_prior(),
        per_row_batches,
        no_kind,
        none_introduced,
    );
    // Only project `a` is in scope, and it has a single leg there, so nothing merges.
    assert_eq!(items.len(), 2);
}

#[test]
fn collapse_marks_a_net_downgrade_when_the_start_was_a_prior_violation() {
    // A pre-existing too-fresh `quote 1.0.5` floats up to 1.0.7, then the reconcile pass matures
    // its line down past the start to 1.0.4 — a genuine net downgrade, not a forward move.
    let mut items = vec![
        applied_item("quote", "1.0.5", "1.0.7", false),
        applied_item("quote", "1.0.7", "1.0.4", true),
    ];
    let prior: HashSet<BaselineViolation> = HashSet::from([BaselineViolation {
        package: PackageId::new(ToolId("cargo"), "quote", Some("crates.io".to_string())),
        version: Version::new("1.0.5"),
    }]);
    collapse_applied_legs(
        &mut items,
        ".",
        "cargo",
        &prior,
        per_row_batches,
        no_kind,
        none_introduced,
    );
    assert_eq!(items.len(), 1);
    assert_eq!(
        (items[0].from.as_str(), items[0].to.as_str()),
        ("1.0.5", "1.0.4")
    );
    assert!(
        items[0].downgrade,
        "a net move below a too-fresh start is a downgrade, not an upgrade"
    );
}

#[test]
fn collapse_does_not_merge_two_coexisting_majors_of_one_crate() {
    // Cargo keeps two majors of `serde` in the lock; both bump in one run.
    // They share the (name, registry) key but their versions do not chain, so neither row is merged
    // or dropped.
    let mut items = vec![
        applied_item("serde", "0.9.1", "0.9.3", false),
        applied_item("serde", "1.0.0", "1.0.5", false),
    ];
    collapse_applied_legs(
        &mut items,
        ".",
        "cargo",
        &no_prior(),
        per_row_batches,
        no_kind,
        none_introduced,
    );
    assert_eq!(items.len(), 2, "independent version lines stay distinct");
    let lines: HashSet<(String, String)> = items
        .iter()
        .map(|item| (item.from.clone(), item.to.clone()))
        .collect();
    assert!(lines.contains(&("0.9.1".to_string(), "0.9.3".to_string())));
    assert!(lines.contains(&("1.0.0".to_string(), "1.0.5".to_string())));
}

#[test]
fn collapse_leaves_reciprocal_edge_rows_independent() {
    let mut items = vec![
        edge_item("consumer-a", "1.0.0", "2.0.0"),
        edge_item("consumer-b", "2.0.0", "1.0.0"),
    ];

    collapse_applied_legs(
        &mut items,
        ".",
        "cargo",
        &no_prior(),
        per_row_batches,
        no_kind,
        none_introduced,
    );

    assert_eq!(items.len(), 2, "edge relationships are not version legs");
    assert_eq!(
        items
            .iter()
            .filter_map(|item| item.edge.as_ref().map(|edge| edge.dependent.as_str()))
            .collect::<HashSet<_>>(),
        HashSet::from(["consumer-a", "consumer-b"])
    );
}

#[test]
fn collapse_does_not_chain_an_edge_row_with_a_version_row() {
    let mut items = vec![
        applied_item("dep", "1.0.0", "2.0.0", false),
        edge_item("consumer", "2.0.0", "3.0.0"),
    ];

    collapse_applied_legs(
        &mut items,
        ".",
        "cargo",
        &no_prior(),
        per_row_batches,
        no_kind,
        none_introduced,
    );

    assert_eq!(items.len(), 2);
    assert_eq!(
        (items[0].from.as_str(), items[0].to.as_str()),
        ("1.0.0", "2.0.0")
    );
    let edge = items[1].edge.as_ref().expect("edge row");
    assert_eq!(edge.dependent, "consumer");
    assert_eq!(
        (items[1].from.as_str(), items[1].to.as_str()),
        ("2.0.0", "3.0.0")
    );
}

#[test]
fn lock_status_aggregation_keeps_unknown_distinct_from_verified_current() {
    let current_then_unknown = combine_lock_status(Some(LockStatus::Current), LockStatus::Unknown);
    assert_eq!(current_then_unknown, LockStatus::Unknown);

    let unknown_then_stale = combine_lock_status(Some(LockStatus::Unknown), LockStatus::Stale);
    assert_eq!(unknown_then_stale, LockStatus::Stale);
}

#[test]
fn is_downgrade_compares_release_order() {
    let releases = [rel("1.0.0", 0), rel("1.0.1", 1), rel("1.0.2", 2)];
    // Rolling a too-fresh pin back to an older release is a downgrade.
    assert!(is_downgrade(
        &releases,
        &Version::new("1.0.2"),
        &Version::new("1.0.1")
    ));
    // A forward move is not.
    assert!(!is_downgrade(
        &releases,
        &Version::new("1.0.0"),
        &Version::new("1.0.2")
    ));
    // A version not in the set is treated as not-a-downgrade.
    assert!(!is_downgrade(
        &releases,
        &Version::new("1.0.0"),
        &Version::new("9.9.9")
    ));
}

fn go(name: &str) -> PackageId {
    PackageId::new(ToolId("go"), name, None)
}

fn major(key: &str) -> MajorKey {
    MajorKey(key.to_string())
}

#[test]
fn target_package_rewrites_a_go_path_major_in_both_directions() {
    // Upgrade base → /v2 and /v2 → /v3.
    assert_eq!(
        target_package(&go("example.com/foo"), &major(""), &major("/v2")).name,
        "example.com/foo/v2"
    );
    assert_eq!(
        target_package(&go("example.com/foo/v2"), &major("/v2"), &major("/v3")).name,
        "example.com/foo/v3"
    );
    // Downgrade /v3 → /v2 and /v2 → the v1 base path — the moves `fix --major` now makes.
    assert_eq!(
        target_package(&go("example.com/foo/v3"), &major("/v3"), &major("/v2")).name,
        "example.com/foo/v2"
    );
    assert_eq!(
        target_package(&go("example.com/foo/v2"), &major("/v2"), &major("")).name,
        "example.com/foo"
    );
}

#[test]
fn target_package_keeps_the_name_when_the_major_is_version_derived() {
    // A registry tool's `MajorKey` is a bare version axis (`0.23` → `0.25`), not a path suffix,
    // so the package name is stable across majors.
    let cargo = PackageId::new(ToolId("cargo"), "toml_edit", Some("crates.io".to_string()));
    assert_eq!(
        target_package(&cargo, &major("0.23"), &major("0.25")).name,
        "toml_edit"
    );
    // A same-major move keeps the name too.
    assert_eq!(
        target_package(&go("example.com/foo/v2"), &major("/v2"), &major("/v2")).name,
        "example.com/foo/v2"
    );
}

#[test]
fn landed_targets_require_committed_evidence_for_each_original_copy() {
    let held = change("shared", "1.0.0", "1.2.0");
    let accepted = change("safe", "1.0.0", "1.2.0");
    let graph = vec![
        dep("shared", "1.0.0"),
        dep("shared", "1.2.0"),
        dep("safe", "1.2.0"),
    ];
    let mut outcome = BatchOutcome::default();
    let mut applied = applied_item("safe", "1.0.0", "1.2.0", false);
    applied.registry = None;
    applied.direct = true;
    outcome.items.push(applied);
    // The target copy predates the trial; upgrading another copy does not land the held original.
    let mut other_copy = applied_item("shared", "1.1.0", "1.2.0", false);
    other_copy.registry = None;
    other_copy.direct = true;
    outcome.items.push(other_copy);
    outcome.mark_committed(CommittedBatch {
        violations_after: HashSet::new(),
        crossings_after: HashSet::new(),
        admitted_crossings: HashSet::new(),
        reconcile_needed: false,
        native_edit: None,
    });
    let landed = landed_upgrade_changes(&[held, accepted], &[outcome], &graph);
    assert_eq!(landed.len(), 1);
    assert_eq!(
        landed.first().map(|change| change.package.name.as_str()),
        Some("safe")
    );
}

#[test]
fn restored_applied_rows_are_not_landed_evidence() {
    let candidate = change("safe", "1.0.0", "1.2.0");
    let mut restored = BatchOutcome::default();
    let mut applied = applied_item("safe", "1.0.0", "1.2.0", false);
    applied.registry = None;
    applied.direct = true;
    restored.items.push(applied);
    restored.mark_restored();
    let mut committed = BatchOutcome::default();
    committed.mark_committed(CommittedBatch {
        violations_after: HashSet::new(),
        crossings_after: HashSet::new(),
        admitted_crossings: HashSet::new(),
        reconcile_needed: false,
        native_edit: None,
    });
    assert_eq!(
        landed_upgrade_changes(
            &[candidate],
            &[restored, committed],
            &[dep("safe", "1.2.0")]
        ),
        []
    );
}

/// An attested hold covers only the exact change it was made for.
///
/// Another change to the same target from another source version, such as a member's second
/// declaration of the crate, can be held for another reason, so its retry is not left out.
#[test]
fn an_attested_hold_does_not_cover_a_change_from_another_version() {
    let held = change("foo", "1.0.0", "3.0.0");
    let sibling = change("foo", "2.0.0", "3.0.0");
    let mut outcome = BatchOutcome::default();
    outcome.attestation = Some(Box::new(HoldAttestation {
        applied: HashSet::new(),
        holds: HashSet::from([ChangeKey::of(&held)]),
    }));
    let required = HashSet::new();
    let mut attested = AttestedHolds::default();

    attested.record(0, &required, &[], &[outcome]);

    assert!(attested.covers(0, &required, &held));
    assert!(!attested.covers(0, &required, &sibling));
}
