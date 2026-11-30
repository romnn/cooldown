use super::{
    EdgeRow, LockImage, LockTrail, MoveRows, ProjectLock, RowEvidence, SecuredBinding, move_rows,
    reconcile_edges,
};
use crate::app::upgrade::UpgradeAccum;
use crate::app::{SecurityInfo, SkippedInfo, UpgradeEdgeInfo, UpgradeItem};
use camino::Utf8PathBuf;
use cooldown_core::{
    AdvisorySeverity, AdvisorySourceId, DiagnosticKind, EdgeBindingAction, LockBinding,
    LockComparison, LockMove, MemberRef, PackageId, RequirementId, SkipReason, ToolId, UpdateKind,
    Version,
};

const CARGO: ToolId = ToolId("cargo");

/// The image of a `Cargo.lock` holding `text`, or of an absent one for an empty `text`.
fn image(text: &str) -> LockImage {
    LockImage::from([(
        Utf8PathBuf::from("Cargo.lock"),
        (!text.is_empty()).then(|| text.as_bytes().to_vec()),
    )])
}

/// [`image`] of the lock `lock` beside a `Cargo.toml` holding `manifest`.
fn with_manifest(lock: &str, manifest: &str) -> LockImage {
    let mut images = image(lock);
    images.insert(
        Utf8PathBuf::from("Cargo.toml"),
        Some(manifest.as_bytes().to_vec()),
    );
    images
}

fn owned(first: LockImage, last: LockImage) -> LockTrail {
    LockTrail::Owned { first, last }
}

/// Steps that each start where the previous one left keep the first step's start and the last
/// step's end, whatever lay between; a step that starts elsewhere breaks the trail for good.
#[test]
fn a_trail_keeps_its_ends_only_while_each_step_continues_the_last() {
    let mut trail = LockTrail::starting(image("a"));
    trail.retain(image("b"));
    trail.continue_from(&image("b"), "Cargo.lock");
    trail.retain(image("c"));
    let trail = trail.then(owned(image("c"), image("d")), "Cargo.lock");
    assert_eq!(trail, owned(image("a"), image("d")));

    // Someone else's edit between two steps
    let mut edited = trail.clone();
    edited.continue_from(&image("x"), "Cargo.lock");
    assert!(matches!(
        edited,
        LockTrail::Broken {
            kind: DiagnosticKind::LockConflict,
            ..
        }
    ));
    edited.retain(image("d"));
    edited.continue_from(&image("d"), "Cargo.lock");
    assert!(
        matches!(edited, LockTrail::Broken { .. }),
        "a later step that happens to match cannot repair the gap"
    );

    // A confirmation after the last write
    let confirmed = trail
        .clone()
        .then(LockTrail::confirming(Ok(image("d"))), "Cargo.lock");
    assert_eq!(confirmed, owned(image("a"), image("d")));
    let rewritten = trail.then(LockTrail::confirming(Ok(image("e"))), "Cargo.lock");
    assert!(matches!(rewritten, LockTrail::Broken { .. }));
}

/// An absent file is an image of its own, unlike a file that could not be read, which breaks the
/// trail with the read's own kind.
#[test]
fn an_absent_lock_is_an_image_and_an_unreadable_one_breaks_the_trail() {
    let created =
        LockTrail::confirming(Ok(image(""))).then(owned(image(""), image("a")), "Cargo.lock");
    assert_eq!(created, owned(image(""), image("a")));

    let unreadable = LockTrail::confirming(Err(cooldown_core::CoreError::LockUnreadable(
        "garbled".to_owned(),
    )));
    assert!(matches!(
        unreadable,
        LockTrail::Broken {
            kind: DiagnosticKind::LockfileUnreadable,
            ..
        }
    ));
}

/// A manifest is evidence for the start only when the run captured it before changing the lock,
/// and only while every later step finds it as the run left it; a joined trail keeps no start a
/// later part could not vouch for.
#[test]
fn a_manifest_is_start_evidence_only_while_it_holds_for_the_whole_trail() {
    // First captured before the lock changed
    let mut early = LockTrail::starting(image("a"));
    early.continue_from(&with_manifest("a", "m0"), "Cargo.lock");
    early.retain(with_manifest("b", "m1"));
    assert_eq!(
        early,
        owned(with_manifest("a", "m0"), with_manifest("b", "m1"))
    );

    // First captured after the lock changed
    let mut late = LockTrail::starting(image("a"));
    late.retain(image("b"));
    late.continue_from(&with_manifest("b", "m1"), "Cargo.lock");
    assert_eq!(late, owned(image("a"), with_manifest("b", "m1")));

    // Found other than the run left it
    let mut drifted = early.clone();
    drifted.continue_from(&with_manifest("b", "edited"), "Cargo.lock");
    assert_eq!(drifted, owned(image("a"), with_manifest("b", "edited")));

    // A later part that dropped the manifest from its own start
    let later = owned(image("b"), with_manifest("c", "m2"));
    let joined = early.then(later, "Cargo.lock");
    assert_eq!(joined, owned(image("a"), with_manifest("c", "m2")));
}

/// A project's later evidence continues its earlier evidence, as a rerun's steps continue the
/// first pass's: a pass undone by its rerun leaves a trail whose ends meet.
#[test]
fn recorded_evidence_chains_each_projects_steps() {
    let step = |project: &str, first: &str, last: &str| ProjectLock {
        tool: CARGO,
        project: project.to_owned(),
        lock: "Cargo.lock",
        trail: Some(owned(image(first), image(last))),
        root: None,
        secured: Vec::new(),
    };
    let mut acc = UpgradeAccum::default();
    acc.record_lock(step("fuzz", "a", "b"));
    acc.record_lock(step("other", "x", "y"));
    acc.record_lock(step("fuzz", "b", "a"));

    let mut trails: Vec<(&str, Option<&LockTrail>)> = acc
        .locks
        .iter()
        .map(|lock| (lock.project.as_str(), lock.trail.as_ref()))
        .collect();
    trails.sort_by_key(|(project, _)| *project);
    assert_eq!(
        trails,
        [
            ("fuzz", Some(&owned(image("a"), image("a")))),
            ("other", Some(&owned(image("x"), image("y"))))
        ]
    );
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

/// The requirement `holder` holds on `slot`.
fn requirement(holder: &str, slot: &str) -> RequirementId {
    RequirementId {
        holder: holder.to_owned(),
        slot: slot.to_owned(),
    }
}

/// A requirement of the member `holder` on `foo`.
fn declared(holder: &str) -> LockBinding {
    LockBinding {
        requirement: requirement(holder, "foo"),
        member: Some(member(holder)),
    }
}

/// A proven whole move of `foo` from `from` to `to` through `bindings`.
fn proven(from: &str, to: &str, bindings: Vec<LockBinding>) -> LockMove {
    LockMove {
        package: package("foo"),
        from: Version::new(from),
        to: Version::new(to),
        kind: UpdateKind::Major,
        downgrade: false,
        whole: true,
        label_shared: false,
        bindings,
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

/// A batch's record that `holder`'s requirement moved from `from` to `to` through a change the
/// security window admitted.
fn secured(holder: &str, from: &str, to: &str) -> SecuredBinding {
    SecuredBinding {
        requirement: requirement(holder, "foo"),
        from: Version::new(from),
        to: Version::new(to),
        security: security("GHSA-0000-0000-0000", to),
    }
}

/// A held pass row of `foo` from `from` to `to`.
fn held(from: &str, to: &str) -> UpgradeItem {
    UpgradeItem {
        name: "foo".to_owned(),
        tool: CARGO.as_str().to_owned(),
        project: ".".to_owned(),
        direct: true,
        downgrade: false,
        members: Vec::new(),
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
    }
}

/// An edge row reporting `action` on `holder`'s requirement between `from` and `to`.
fn edge_row(holder: &str, action: EdgeBindingAction, from: &str, to: &str) -> EdgeRow {
    EdgeRow {
        requirement: requirement(holder, "foo"),
        item: UpgradeItem {
            applied: action.is_applied(),
            skipped: None,
            edge: Some(UpgradeEdgeInfo {
                dependent: holder.to_owned(),
                dependent_version: "1.0.0".to_owned(),
                dependent_source: None,
                action,
                detail: None,
            }),
            ..held(from, to)
        },
    }
}

fn rows(
    moves: Vec<LockMove>,
    (items, edge_rows, secured): (&[UpgradeItem], &[EdgeRow], &[SecuredBinding]),
) -> MoveRows {
    move_rows(
        &LockComparison {
            moves,
            unpaired: false,
        },
        &RowEvidence {
            tool: CARGO,
            project: ".",
            items,
            edge_rows,
            secured,
        },
    )
}

/// A move's members are those whose declarations it moved, and its security block comes only
/// from a batch that moved one of its own requirements between exactly its ends: `api`'s
/// security-admitted `1 → 3` lends nothing to `web`'s, nor does `web`'s own step `2 → 3` to its
/// move `1 → 3`.
#[test]
fn a_move_is_attributed_only_through_its_own_requirements() {
    let moves = vec![
        proven("1.0.0", "3.0.0", vec![declared("web")]),
        proven("2.0.0", "3.0.0", vec![declared("api")]),
    ];

    let MoveRows {
        rows: crossed,
        warnings,
    } = rows(
        moves.clone(),
        (
            &[],
            &[],
            &[
                secured("api", "1.0.0", "3.0.0"),
                secured("web", "2.0.0", "3.0.0"),
            ],
        ),
    );
    assert!(warnings.is_empty(), "{warnings:?}");
    let attributed: Vec<(&str, Vec<MemberRef>, bool)> = crossed
        .iter()
        .map(|row| {
            (
                row.from.as_str(),
                row.members.clone(),
                row.security.is_some(),
            )
        })
        .collect();
    assert_eq!(
        attributed,
        [
            ("1.0.0", vec![member("web")], false),
            ("2.0.0", vec![member("api")], false)
        ]
    );

    let MoveRows { rows: exact, .. } = rows(moves, (&[], &[], &[secured("web", "1.0.0", "3.0.0")]));
    let secured: Vec<bool> = exact.iter().map(|row| row.security.is_some()).collect();
    assert_eq!(secured, [true, false]);
}

/// A rebind its edge row reports, through the same requirement and between the same versions, is
/// that row alone; an edge row of another requirement, or between other versions, covers nothing.
#[test]
fn only_an_edge_row_of_the_same_requirement_covers_a_move() {
    let rebind = || {
        proven(
            "1.0.0",
            "2.0.0",
            vec![LockBinding {
                requirement: requirement("diesel", "foo"),
                member: None,
            }],
        )
    };
    let reported = |holder: &str, to: &str| {
        let MoveRows { rows, .. } = rows(
            vec![rebind()],
            (
                &[],
                &[edge_row(holder, EdgeBindingAction::Rebound, "1.0.0", to)],
                &[],
            ),
        );
        rows.len()
    };

    assert_eq!(reported("diesel", "2.0.0"), 0);
    assert_eq!(reported("other", "2.0.0"), 1);
    assert_eq!(reported("diesel", "3.0.0"), 1);
}

/// A move that took only some requirements of its source version, of a candidate the run held,
/// would read as that candidate landing, so a warning names it instead of a row; a whole move, or
/// one no hold matches, is a row.
#[test]
fn a_partial_landing_of_a_held_candidate_is_a_warning() {
    let partial = LockMove {
        whole: false,
        ..proven("1.0.0", "2.0.0", vec![declared("web")])
    };
    let hold = [held("1.0.0", "2.0.0")];

    let MoveRows {
        rows: none,
        warnings,
    } = rows(vec![partial.clone()], (&hold, &[], &[]));
    assert_eq!(none, []);
    let kinds: Vec<DiagnosticKind> = warnings.iter().map(|warning| warning.kind).collect();
    assert_eq!(kinds, [DiagnosticKind::UnpairedMove]);

    let MoveRows { rows: unheld, .. } = rows(vec![partial], (&[], &[], &[]));
    assert_eq!(unheld.len(), 1);
    let MoveRows { rows: whole, .. } = rows(
        vec![proven("1.0.0", "2.0.0", vec![declared("web")])],
        (&hold, &[], &[]),
    );
    assert_eq!(whole.len(), 1);
}

/// Edge observations survive only where the run's comparison moved their requirement between
/// exactly their versions, so a rebind a later pass undid leaves nothing, and none survives a
/// comparison that failed; a policy outcome survives unless its requirement ended elsewhere than
/// the binding it says the lock keeps.
#[test]
fn edge_rows_keep_only_what_the_comparison_bears_out() {
    let rows = || {
        vec![
            edge_row("moved", EdgeBindingAction::Rebound, "1.0.0", "2.0.0"),
            edge_row("undone", EdgeBindingAction::Rebound, "1.0.0", "2.0.0"),
            edge_row("kept", EdgeBindingAction::Restored, "2.0.0", "1.0.0"),
            edge_row("overridden", EdgeBindingAction::Restored, "2.0.0", "1.0.0"),
            edge_row("held", EdgeBindingAction::Held, "1.0.0", "2.0.0"),
        ]
    };
    let comparison = LockComparison {
        moves: vec![
            proven(
                "1.0.0",
                "2.0.0",
                vec![LockBinding {
                    requirement: requirement("moved", "foo"),
                    member: None,
                }],
            ),
            proven(
                "1.0.0",
                "3.0.0",
                vec![LockBinding {
                    requirement: requirement("overridden", "foo"),
                    member: None,
                }],
            ),
        ],
        unpaired: false,
    };
    let survivors = |comparison: Option<&LockComparison>| {
        let mut rows = rows();
        reconcile_edges(&mut rows, (CARGO, "."), comparison);
        rows.into_iter()
            .map(|row| row.requirement.holder)
            .collect::<Vec<_>>()
    };

    assert_eq!(survivors(Some(&comparison)), ["moved", "kept", "held"]);
    assert_eq!(survivors(None), ["kept", "overridden", "held"]);
}
