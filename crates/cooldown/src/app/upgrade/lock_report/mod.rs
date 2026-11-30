//! The applied rows of a lock the run wrote, from the lock before the run's first write to it to
//! the lock the run leaves.
//!
//! A run moves a lock in steps: the refresh of a lock another project staled, a pass's batches
//! and trials, an edge normalization, a rerun.
//! The passes' rows record those steps, but they cannot be chained into the moves the run made:
//! `web` moving 1 → 2 and `api` moving 2 → 3 is no move from 1 to 3, a later step can undo an
//! earlier one, and a package that left the lock leaves no row.
//! So every step reports the lock it found and the lock it left, each continuing the one before
//! ([`LockTrail`]), and once every pass and rerun is over, the writer compares the two ends
//! ([`ToolWrite::compare_lock`](cooldown_core::ToolWrite::compare_lock)).
//! Its moves replace the passes' applied rows, each carrying the identity of every requirement
//! it moved, so who moved and why come from those requirements rather than from a pass row that
//! happens to name the same versions ([`move_rows`]).
//!
//! Ownership follows the mutation-state model: a write cooldown checked is its own, and so is a
//! native command's change to its declared outputs, an edit someone makes to them while the
//! command runs included (see
//! [`ProjectMutationState::run_native`](cooldown_core::ProjectMutationState::run_native)).
//! A change between two of cooldown's steps, or after its last one, breaks the chain, and the
//! lock's moves are then reported as uncomparable rather than credited to the run.
//!
//! A writer that cannot pair its lock yet keeps only the planned changes it verified, and the run
//! says once per lock it changed that the lock's collateral moves are unavailable.

use super::UpgradeAccum;
use crate::app::{ProjectCtx, RunOpts, SecurityInfo, UpgradeItem, Workspace};
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{
    Diagnostic, DiagnosticKind, EdgeBindingAction, FileImages, LockComparison, LockMove,
    LockReporting, MemberRef, Project, ProjectMutationFile, RequirementId, ToolId, ToolWrite,
    Version,
};
use std::collections::HashMap;

/// The images of a lock and of the files a step captured beside it, such as the manifests its
/// declarations are read from.
pub(super) type LockImage = FileImages;

/// The images of `files`, when they carry the lock at `lock`.
pub(super) fn lock_image(files: &[ProjectMutationFile], lock: &str) -> Option<LockImage> {
    files.iter().any(|file| file.path() == lock).then(|| {
        files
            .iter()
            .map(|file| (file.path().to_owned(), file.contents().map(<[u8]>::to_vec)))
            .collect()
    })
}

/// Reads the file at `path` under `root`, an absent file as `None`.
fn read_image(root: &Utf8Path, path: &Utf8Path) -> cooldown_core::Result<Option<Vec<u8>>> {
    match std::fs::read(root.join(path)) {
        Ok(contents) => Ok(Some(contents)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Reads the lock at `lock` under `root`, an absent file as `None`.
///
/// Only confirms or refutes an expectation: bytes read here are never credited to the run.
pub(super) fn read_lock_image(root: &Utf8Path, lock: &str) -> cooldown_core::Result<LockImage> {
    let path = Utf8PathBuf::from(lock);
    let contents = read_image(root, &path)?;
    Ok(LockImage::from([(path, contents)]))
}

/// What a run owns of one lock.
///
/// The lock decides the trail: a step that finds it other than the run left it breaks the trail.
/// A file captured beside it, such as a manifest, is evidence for reading the lock only while it
/// holds for the trail's whole interval: one first captured after the lock changed, or found
/// other than the run left it, is left out of `first`, so only `last` holds it.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum LockTrail {
    /// Every step of the run started from the lock the previous one left, from the files before
    /// the run's first write, `first`, to the files the run last left, `last`.
    Owned { first: LockImage, last: LockImage },
    /// A step found the lock other than the run left it, or left it in a state the run cannot
    /// name, so the run's moves cannot be told apart from someone else's.
    Broken {
        kind: DiagnosticKind,
        detail: String,
    },
}

impl LockTrail {
    /// The trail of a run whose first step found `image`.
    pub(super) fn starting(image: LockImage) -> Self {
        LockTrail::Owned {
            first: image.clone(),
            last: image,
        }
    }

    /// The trail of a read that confirms the lock is still `image`, a step that wrote nothing.
    pub(super) fn confirming(image: cooldown_core::Result<LockImage>) -> Self {
        match image {
            Ok(image) => LockTrail::starting(image),
            Err(error) => LockTrail::Broken {
                kind: error.diagnostic_kind(),
                detail: cooldown_core::redact::url_secrets(&error.to_string()),
            },
        }
    }

    /// Whether the trail ends at a lock other than the one it started from, or cannot say.
    pub(super) fn changed(&self, lock: &str) -> bool {
        match self {
            LockTrail::Owned { first, last } => {
                first.get(Utf8Path::new(lock)) != last.get(Utf8Path::new(lock))
            }
            LockTrail::Broken { .. } => true,
        }
    }

    /// Continues the trail with a step that found `image`, whose lock at `lock` must be the one
    /// the run last left.
    ///
    /// A file the trail has not met starts at the step's image of it only while the run has not
    /// changed the lock yet, so a later image never stands in for the start.
    pub(super) fn continue_from(&mut self, image: &LockImage, lock: &str) {
        let LockTrail::Owned { first, last } = self else {
            return;
        };
        let lock_path = Utf8Path::new(lock);
        if image.get(lock_path) != last.get(lock_path) {
            self.break_off(
                DiagnosticKind::LockConflict,
                format!("{lock} changed outside cooldown's checked writes"),
            );
            return;
        }
        let unchanged = first.get(lock_path) == last.get(lock_path);
        for (path, contents) in image {
            match last.get(path) {
                Some(previous) if previous == contents => {}
                Some(_) => {
                    first.remove(path);
                    last.insert(path.clone(), contents.clone());
                }
                None => {
                    if unchanged {
                        first.insert(path.clone(), contents.clone());
                    }
                    last.insert(path.clone(), contents.clone());
                }
            }
        }
    }

    /// Records that the run's latest step left its files as `image`.
    pub(super) fn retain(&mut self, image: LockImage) {
        if let LockTrail::Owned { last, .. } = self {
            last.extend(image);
        }
    }

    /// Breaks the trail for the reason `kind` and `detail` give; a broken trail stays broken.
    pub(super) fn break_off(&mut self, kind: DiagnosticKind, detail: String) {
        if matches!(self, LockTrail::Owned { .. }) {
            *self = LockTrail::Broken { kind, detail };
        }
    }

    /// The trail of this run's steps followed by `later`'s, which must start from the lock this
    /// one left.
    ///
    /// A file `later` does not vouch for from its start, which its `first` lacks, does not keep
    /// this trail's start either.
    pub(super) fn then(self, later: LockTrail, lock: &str) -> LockTrail {
        match (self, later) {
            (
                LockTrail::Owned { first, last },
                LockTrail::Owned {
                    first: resumed,
                    last: final_image,
                },
            ) => {
                let mut trail = LockTrail::Owned { first, last };
                trail.continue_from(&resumed, lock);
                if let LockTrail::Owned { first, .. } = &mut trail {
                    first.retain(|path, _| {
                        resumed.contains_key(path) || !final_image.contains_key(path)
                    });
                }
                trail.retain(final_image);
                trail
            }
            (broken @ LockTrail::Broken { .. }, _) | (_, broken @ LockTrail::Broken { .. }) => {
                broken
            }
        }
    }

    /// The trail once a read under `root` confirms the files the run last left there: the lock,
    /// which must still be as the run left it, and every file the comparison reads beside it,
    /// which stops being evidence where it changed.
    fn confirmed(self, root: &Utf8Path, lock: &str) -> LockTrail {
        let live = read_lock_image(root, lock);
        let trail = self.then(LockTrail::confirming(live), lock);
        let LockTrail::Owned { first, last } = trail else {
            return trail;
        };
        let first = first
            .into_iter()
            .filter(|(path, _)| {
                path.as_path() == Utf8Path::new(lock)
                    || read_image(root, path).is_ok_and(|live| last.get(path) == Some(&live))
            })
            .collect();
        LockTrail::Owned { first, last }
    }

    /// The comparison `writer` makes of the trail's first image of `lock` with its last, or the
    /// warning that the two cannot be compared.
    fn compare(
        self,
        writer: &dyn ToolWrite,
        project: &Project,
        lock: &str,
    ) -> Result<LockComparison, Box<Diagnostic>> {
        let (kind, reason) = match self {
            LockTrail::Owned { first, last }
                if first.get(Utf8Path::new(lock)) == last.get(Utf8Path::new(lock)) =>
            {
                return Ok(LockComparison::default());
            }
            LockTrail::Owned { first, last } => match writer.compare_lock(project, &first, &last) {
                Ok(comparison) => return Ok(comparison),
                // The parser's own message can quote the lock, credentials in a source included.
                Err(err) => {
                    tracing::debug!(
                        err = %cooldown_core::redact::url_secrets(&err.to_string()),
                        "the lock images could not be compared"
                    );
                    (
                        err.diagnostic_kind(),
                        "one of its images did not parse".to_owned(),
                    )
                }
            },
            LockTrail::Broken { kind, detail } => (kind, detail),
        };
        Err(Box::new(Diagnostic::new(
            kind,
            format!(
                "the changes to {lock} could not be compared ({reason}), so no row reports them"
            ),
        )))
    }
}

/// A requirement a committed batch moved through a planned change with security provenance, the
/// only evidence a final move may take that provenance from.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct SecuredBinding {
    pub(super) requirement: RequirementId,
    pub(super) from: Version,
    pub(super) to: Version,
    pub(super) security: SecurityInfo,
}

/// One project's evidence for its lock, keyed by the project as its rows name it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ProjectLock {
    pub(super) tool: ToolId,
    pub(super) project: String,
    /// The lock file, relative to the project root.
    pub(super) lock: &'static str,
    /// What the run owns of the lock, once a step captured it.
    pub(super) trail: Option<LockTrail>,
    /// The project root the run's last image of the lock must still describe when the run ends,
    /// `None` for a preview, whose copy is gone by then.
    pub(super) root: Option<Utf8PathBuf>,
    /// The requirements committed batches moved with security provenance.
    pub(super) secured: Vec<SecuredBinding>,
}

impl ProjectLock {
    /// The `trail` of `pctx`'s `lock`, which `root` confirms at the end of the run, if any.
    pub(super) fn trail(
        pctx: &ProjectCtx,
        lock: &'static str,
        trail: LockTrail,
        root: Option<&Utf8Path>,
    ) -> Self {
        ProjectLock {
            tool: pctx.tool,
            project: pctx.rel_path.to_string(),
            lock,
            trail: Some(trail),
            root: root.map(Utf8Path::to_owned),
            secured: Vec::new(),
        }
    }
}

impl UpgradeAccum {
    /// Adds a later step's evidence for a project's lock, after any the accumulator holds for it.
    pub(super) fn record_lock(&mut self, later: ProjectLock) {
        let Some(index) = self
            .locks
            .iter()
            .position(|earlier| earlier.tool == later.tool && earlier.project == later.project)
        else {
            self.locks.push(later);
            return;
        };
        let mut earlier = self.locks.swap_remove(index);
        earlier.trail = match (earlier.trail, later.trail) {
            (Some(earlier), Some(trail)) => Some(earlier.then(trail, later.lock)),
            (earlier, later) => later.or(earlier),
        };
        earlier.root = later.root.or(earlier.root);
        earlier.secured.extend(later.secured);
        self.locks.push(earlier);
    }
}

/// Whether `item` reports a version change the run applied, as opposed to a held or failed
/// change or an edge outcome.
fn is_applied_version_row(item: &UpgradeItem) -> bool {
    item.edge.is_none() && item.applied && item.skipped.is_none() && item.error.is_none()
}

/// Whether `item` is a row of `project`'s `tool`.
fn of_project(item: &UpgradeItem, tool: ToolId, project: &str) -> bool {
    item.tool == tool.as_str() && item.project == project
}

/// An edge row, with the requirement whose binding it reports.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EdgeRow {
    pub(crate) requirement: RequirementId,
    pub(crate) item: UpgradeItem,
}

impl Workspace {
    /// Replaces the passes' applied rows of every lock the run wrote with what the lock evidence
    /// proves, once every pass and rerun is over.
    ///
    /// The rows of a lock whose writer pairs its moves are the moves from the lock before the
    /// run's first write to the lock it leaves ([`move_rows`]), or none, with a warning, when the
    /// two cannot be compared, such as when no step captured the lock its rows were applied to
    /// or the lock changed after the run's last write.
    /// Its edge rows keep only what the comparison bears out ([`reconcile_edges`]).
    /// A lock whose writer cannot pair its moves keeps the rows its passes verified, and gets the
    /// warning that its collateral moves are unavailable when the run changed it.
    pub(super) fn report_lock_moves(&self, opts: &RunOpts, acc: &mut UpgradeAccum) {
        let mut locks = std::mem::take(&mut acc.locks);
        for ProjectCtx {
            tool,
            project: source,
            rel_path,
            ..
        } in self.scoped_projects(opts)
        {
            let (tool, project) = (*tool, rel_path.as_str());
            let Some(writer) = self.mutator(tool) else {
                continue;
            };
            let evidence = locks
                .iter()
                .position(|lock| lock.tool == tool && lock.project == project)
                .map(|index| locks.swap_remove(index));
            let diagnostic = |diagnostic: Diagnostic, lock: &str| {
                diagnostic
                    .with_tool(tool.as_str())
                    .with_project(project)
                    .with_path(lock)
            };
            let (lock, paired) = match writer.lock_reporting() {
                LockReporting::Paired { lock } => (lock, true),
                LockReporting::Unpaired { lock } => (lock, false),
                LockReporting::NoLock => continue,
            };
            let (trail, secured) = match evidence {
                Some(ProjectLock {
                    trail: Some(trail),
                    root,
                    secured,
                    ..
                }) => match root {
                    Some(root) => (Some(trail.confirmed(&root, lock)), secured),
                    None => (Some(trail), secured),
                },
                Some(ProjectLock { secured, .. }) => (None, secured),
                None => (None, Vec::new()),
            };
            if !paired {
                if trail.is_some_and(|trail| trail.changed(lock)) {
                    acc.warnings
                        .push(diagnostic(unavailable_collateral(lock), lock));
                }
                continue;
            }
            let (pass_rows, kept): (Vec<UpgradeItem>, Vec<UpgradeItem>) =
                std::mem::take(&mut acc.items)
                    .into_iter()
                    .partition(|item| {
                        of_project(item, tool, project) && is_applied_version_row(item)
                    });
            acc.items = kept;
            let touched = !pass_rows.is_empty()
                || acc
                    .edge_items
                    .iter()
                    .any(|row| of_project(&row.item, tool, project));
            let trail = match trail {
                Some(trail) => trail,
                None if touched => missing_trail(lock),
                None => continue,
            };
            let compared = trail.compare(writer, source, lock);
            reconcile_edges(&mut acc.edge_items, (tool, project), compared.as_ref().ok());
            match compared {
                Ok(comparison) => {
                    let MoveRows { rows, warnings } = move_rows(
                        &comparison,
                        &RowEvidence {
                            tool,
                            project,
                            items: &acc.items,
                            edge_rows: &acc.edge_items,
                            secured: &secured,
                        },
                    );
                    acc.items.extend(rows);
                    acc.warnings.extend(
                        warnings
                            .into_iter()
                            .map(|warning| diagnostic(warning, lock)),
                    );
                    if comparison.unpaired {
                        acc.warnings.push(diagnostic(unpaired_changes(lock), lock));
                    }
                }
                Err(uncompared) => acc.warnings.push(diagnostic(*uncompared, lock)),
            }
        }
    }
}

/// The trail of a lock no step captured, which a run that reports rows on it cannot compare.
fn missing_trail(lock: &str) -> LockTrail {
    LockTrail::Broken {
        kind: DiagnosticKind::LockConflict,
        detail: format!("cooldown captured no state of {lock}"),
    }
}

/// The warning that a lock the run changed, whose writer cannot pair it, has unavailable
/// collateral moves.
fn unavailable_collateral(lock: &str) -> Diagnostic {
    Diagnostic::new(
        DiagnosticKind::UnpairedMove,
        format!(
            "the collateral changes to {lock} are unavailable, since cooldown cannot pair its entries yet; only the planned changes cooldown verified are reported"
        ),
    )
}

/// The warning that a lock's comparison left changed versions it could not pair.
fn unpaired_changes(lock: &str) -> Diagnostic {
    Diagnostic::new(
        DiagnosticKind::UnpairedMove,
        format!(
            "some versions in {lock} changed with no surviving requirement to tell which version replaced which, so no row reports them"
        ),
    )
}

/// Keeps `project`'s edge rows only where `comparison`, the run's comparison of its lock, bears
/// them out: none of its observations survive a comparison that failed.
///
/// A `rebound` or `unaddressable` row is an observation, kept only when its requirement moved
/// between exactly its versions over the whole run, so a rebind a later pass undid leaves
/// nothing.
/// A `restored`, `canonicalized` or `held` row is a policy outcome, kept unless its requirement
/// ended somewhere other than the binding the row says the lock keeps.
pub(super) fn reconcile_edges(
    edge_rows: &mut Vec<EdgeRow>,
    (tool, project): (ToolId, &str),
    comparison: Option<&LockComparison>,
) {
    let mut ends: HashMap<&RequirementId, (&str, &str)> = HashMap::new();
    for moved in comparison
        .map(|comparison| comparison.moves.as_slice())
        .unwrap_or_default()
    {
        for binding in &moved.bindings {
            ends.insert(
                &binding.requirement,
                (moved.from.as_str(), moved.to.as_str()),
            );
        }
    }
    edge_rows.retain(|row| {
        let Some(edge) = row
            .item
            .edge
            .as_ref()
            .filter(|_| of_project(&row.item, tool, project))
        else {
            return true;
        };
        let end = ends.get(&row.requirement);
        let kept = |binding: &str| end.is_none_or(|(_, to)| *to == binding);
        match edge.action {
            EdgeBindingAction::Rebound | EdgeBindingAction::Unaddressable => {
                end == Some(&(row.item.from.as_str(), row.item.to.as_str()))
            }
            EdgeBindingAction::Restored | EdgeBindingAction::Canonicalized => {
                kept(row.item.to.as_str())
            }
            EdgeBindingAction::Held => kept(row.item.from.as_str()),
        }
    });
}

/// What a project's rows and steps say beside its lock's moves.
pub(super) struct RowEvidence<'a> {
    pub(super) tool: ToolId,
    pub(super) project: &'a str,
    /// Every other row of the run, the project's held rows among them.
    pub(super) items: &'a [UpgradeItem],
    /// The run's edge rows, already reconciled with the comparison.
    pub(super) edge_rows: &'a [EdgeRow],
    /// The requirements the project's batches moved with security provenance.
    pub(super) secured: &'a [SecuredBinding],
}

/// The rows and warnings a lock's moves report.
pub(super) struct MoveRows {
    pub(super) rows: Vec<UpgradeItem>,
    pub(super) warnings: Vec<Diagnostic>,
}

/// The applied rows of a lock's moves, one per move, and the warnings for the moves no row may
/// report.
///
/// A move's direction and kind are the writer's, from its endpoints alone, and its members are
/// those whose declarations it moved.
/// It carries a security block only when every batch that moved one of its requirements between
/// exactly its endpoints through a security-admitted change agrees on one: a step `2 → 3` does
/// not explain a move `1 → 3`.
/// A move whose every requirement an edge row reports, between its versions, is those rows
/// alone.
/// A move that left some requirement of its source version elsewhere, of a package whose own
/// move the run held, would read as that held candidate landing, so a warning names it instead.
pub(super) fn move_rows(comparison: &LockComparison, evidence: &RowEvidence<'_>) -> MoveRows {
    let RowEvidence {
        tool,
        project,
        items,
        edge_rows,
        secured,
    } = *evidence;
    let mut rows = Vec::new();
    let mut warnings = Vec::new();
    for moved in &comparison.moves {
        if edge_reported(edge_rows, (tool, project), moved) {
            continue;
        }
        let LockMove {
            package, from, to, ..
        } = moved;
        let name = &package.name;
        let held = items.iter().any(|item| {
            of_project(item, tool, project)
                && item.skipped.is_some()
                && item.name == *name
                && item.registry == package.registry
                && item.from == from.as_str()
                && item.to == to.as_str()
        });
        if held && !moved.whole {
            warnings.push(
                Diagnostic::new(
                    DiagnosticKind::UnpairedMove,
                    format!(
                        "{name} moved from {from} to {to} for only some of its dependents; no row reports this move, which would read as the held {name} {from} → {to} candidate landing"
                    ),
                )
                .with_package(name.clone()),
            );
            continue;
        }
        rows.push(UpgradeItem {
            name: name.clone(),
            tool: tool.as_str().to_string(),
            project: project.to_string(),
            direct: moved.direct(),
            downgrade: moved.downgrade,
            members: members(moved),
            registry: package.registry.clone(),
            from: from.to_string(),
            to: to.to_string(),
            kind: moved.kind,
            applied: true,
            skipped: None,
            error: None,
            edge: None,
            security: security(moved, secured),
        });
    }
    MoveRows { rows, warnings }
}

/// The authored members whose declarations `moved` moved, each once.
fn members(moved: &LockMove) -> Vec<MemberRef> {
    let mut members: Vec<MemberRef> = Vec::new();
    for member in moved
        .bindings
        .iter()
        .filter_map(|binding| binding.member.as_ref())
    {
        if !members.contains(member) {
            members.push(member.clone());
        }
    }
    members
}

/// The security block of `moved`: the one the `secured` requirements it moved between exactly
/// its endpoints agree on, if any.
fn security(moved: &LockMove, secured: &[SecuredBinding]) -> Option<SecurityInfo> {
    let mut blocks = secured.iter().filter(|record| {
        record.from == moved.from
            && record.to == moved.to
            && moved
                .bindings
                .iter()
                .any(|binding| binding.requirement == record.requirement)
    });
    let first = blocks.next()?;
    blocks
        .all(|other| other.security == first.security)
        .then(|| first.security.clone())
}

/// Whether `edge_rows` of `project`'s `tool` report every requirement `moved` moved, each between
/// exactly its versions, so the move is those rows alone.
fn edge_reported(edge_rows: &[EdgeRow], (tool, project): (ToolId, &str), moved: &LockMove) -> bool {
    !moved.bindings.is_empty()
        && moved.bindings.iter().all(|binding| {
            edge_rows.iter().any(|row| {
                of_project(&row.item, tool, project)
                    && row.requirement == binding.requirement
                    && row.item.from == moved.from.as_str()
                    && row.item.to == moved.to.as_str()
            })
        })
}

#[cfg(test)]
mod tests;
