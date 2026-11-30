//! What one project's pass knows of the lock its writer writes.
//!
//! A writer that pairs its lock's moves gets a [`LockTrail`] from the first step that captured
//! the lock, and every committed batch's own comparison names the requirements a
//! security-admitted change moved ([`SecuredBinding`]).
//! A writer that cannot pair its lock only needs to know whether a later step changed the lock
//! after a batch verified its rows, and whether the pass changed the lock at all.

use super::super::ProjectExecution;
use super::super::lock_report::{LockImage, LockTrail, ProjectLock, SecuredBinding, lock_image};
use crate::app::change_key::ChangeKey;
use crate::app::{ProjectCtx, SecurityInfo};
use camino::Utf8Path;
use cooldown_core::{
    Change, DiagnosticKind, LockReporting, Project, ProjectMutationFile, ToolWrite,
};
use std::collections::HashMap;

/// What a pass knows of its project's lock (see the module documentation).
pub(super) struct LockWatch {
    lock: &'static str,
    paired: bool,
    /// Whether the pass reports its trail; an isolated pass's publication reports its own.
    reports_trail: bool,
    /// The lock the pass found before any step, for a writer that cannot pair it.
    start: Option<cooldown_core::Result<LockImage>>,
    trail: Option<LockTrail>,
    /// The files the latest batch found, the start of its own comparison.
    batch_start: Option<LockImage>,
    secured: Vec<SecuredBinding>,
    /// The image of the lock alone the latest step found or left.
    last_lock: Option<LockImage>,
    /// How many times the lock changed between the steps that captured it.
    generation: usize,
}

impl LockWatch {
    /// The watch of `writer`'s lock in a pass with `access`, or `None` for a writer without one.
    pub(super) fn new(writer: &dyn ToolWrite, access: &ProjectExecution) -> Option<Self> {
        let (lock, paired) = match writer.lock_reporting() {
            LockReporting::Paired { lock } => (lock, true),
            LockReporting::Unpaired { lock } => (lock, false),
            LockReporting::NoLock => return None,
        };
        Some(LockWatch {
            lock,
            paired,
            reports_trail: !matches!(access, ProjectExecution::Isolated(_)),
            start: None,
            trail: None,
            batch_start: None,
            secured: Vec::new(),
            last_lock: None,
            generation: 0,
        })
    }

    /// Whether the writer pairs its lock's moves.
    pub(super) fn paired(&self) -> bool {
        self.paired
    }

    /// How many times a step changed the lock so far.
    pub(super) fn generation(&self) -> usize {
        self.generation
    }

    /// Notes the lock the pass found under `root` before any step, which only a writer that
    /// cannot pair its lock compares with the lock the pass leaves.
    pub(super) fn found(&mut self, root: &Utf8Path) {
        if !self.paired && self.start.is_none() {
            self.start = Some(super::super::lock_report::read_lock_image(root, self.lock));
        }
    }

    /// Notes the files a step's journal captured: the first the pass met, or ones that must hold
    /// the lock the pass last left.
    pub(super) fn observe(&mut self, files: &[ProjectMutationFile]) {
        let Some(image) = lock_image(files, self.lock) else {
            return;
        };
        self.note_lock(&image);
        match &mut self.trail {
            Some(trail) => trail.continue_from(&image, self.lock),
            None => self.trail = Some(LockTrail::starting(image.clone())),
        }
        self.batch_start = Some(image);
    }

    /// Notes that the pass's latest step left its files as `files` hold them.
    pub(super) fn retain(&mut self, files: &[ProjectMutationFile]) {
        let Some(image) = lock_image(files, self.lock) else {
            return;
        };
        self.note_lock(&image);
        if let Some(trail) = &mut self.trail {
            trail.retain(image);
        }
    }

    /// Counts a change of the lock since the latest step that captured it.
    fn note_lock(&mut self, image: &LockImage) {
        let lock: LockImage = image
            .iter()
            .filter(|(path, _)| path.as_path() == Utf8Path::new(self.lock))
            .map(|(path, contents)| (path.clone(), contents.clone()))
            .collect();
        if self.last_lock.as_ref().is_some_and(|last| *last != lock) {
            self.generation += 1;
        }
        self.last_lock = Some(lock);
    }

    /// Breaks the trail: a step left the lock in a state the pass cannot name.
    pub(super) fn break_off(&mut self, detail: String) {
        self.generation += 1;
        if let Some(trail) = &mut self.trail {
            trail.break_off(DiagnosticKind::LockConflict, detail);
        }
    }

    /// Continues the trail with a read of the lock under `root`, for a step whose own effects
    /// are unknown: the trail stands only while the lock is still as the pass left it.
    pub(super) fn confirm(&mut self, root: &Utf8Path) {
        if let Some(trail) = self.trail.take() {
            let live = super::super::lock_report::read_lock_image(root, self.lock);
            let confirmed = trail.then(LockTrail::confirming(live), self.lock);
            if matches!(confirmed, LockTrail::Broken { .. }) {
                self.generation += 1;
            }
            self.trail = Some(confirmed);
        }
    }

    /// Records the requirements the batch that started at the latest observed step and left the
    /// lock as `files` hold it moved with security provenance: the batch's own comparison, each
    /// move matched on package and exact endpoints to a planned change in `changes` the security
    /// window admitted, or else to the gate's own evidence, `pinned`, that the window admitted the
    /// version it landed on.
    pub(super) fn secure_batch(
        &mut self,
        (writer, project): (&dyn ToolWrite, &Project),
        changes: &[Change],
        security: &HashMap<ChangeKey, SecurityInfo>,
        pinned: impl Fn(&cooldown_core::PackageId, &cooldown_core::Version) -> Option<SecurityInfo>,
        files: &[ProjectMutationFile],
    ) {
        if !self.paired {
            return;
        }
        let (Some(start), Some(end)) = (&self.batch_start, lock_image(files, self.lock)) else {
            return;
        };
        let comparison = match writer.compare_lock(project, start, &end) {
            Ok(comparison) => comparison,
            Err(err) => {
                tracing::debug!(
                    err = %cooldown_core::redact::url_secrets(&err.to_string()),
                    "a batch's lock images could not be compared"
                );
                return;
            }
        };
        for moved in comparison.moves.iter().filter(|moved| !moved.label_shared) {
            let planned = changes.iter().find(|change| {
                change.package.name == moved.package.name
                    && change.package.registry == moved.package.registry
                    && change.from == moved.from
                    && change.to == moved.to
            });
            let admitted = match planned {
                Some(change) => security.get(&ChangeKey::of(change)).cloned(),
                None => pinned(&moved.package, &moved.to),
            };
            let Some(admitted) = admitted else {
                continue;
            };
            self.secured
                .extend(moved.bindings.iter().map(|binding| SecuredBinding {
                    requirement: binding.requirement.clone(),
                    from: moved.from.clone(),
                    to: moved.to.clone(),
                    security: admitted.clone(),
                }));
        }
    }

    /// The pass's evidence for `pctx`'s lock, once a read of the lock under `live_root`, where
    /// the pass ran, confirms the trail's end; `root` is the project root the run confirms again
    /// when it ends, if any.
    pub(super) fn finish(
        self,
        pctx: &ProjectCtx,
        live_root: &Utf8Path,
        root: Option<&Utf8Path>,
    ) -> ProjectLock {
        let live = || super::super::lock_report::read_lock_image(live_root, self.lock);
        let trail = if !self.paired {
            self.start.map(|start| {
                LockTrail::confirming(start).then(LockTrail::confirming(live()), self.lock)
            })
        } else if self.reports_trail {
            self.trail
                .map(|trail| trail.then(LockTrail::confirming(live()), self.lock))
        } else {
            None
        };
        ProjectLock {
            tool: pctx.tool,
            project: pctx.rel_path.to_string(),
            lock: self.lock,
            trail,
            root: root.map(Utf8Path::to_owned),
            secured: self.secured,
        }
    }
}
