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
//!
//! Every claim the report makes about a lock is one of three kinds:
//!
//! - computed by the writer from the trail's two images once the run is over: the moves, their
//!   members, and whether a change went unpaired;
//! - a fact that does not depend on the lock's history: the planner's security verdict on a
//!   move's exact endpoints, or the gate's on the version it lands on ([`SecurityFacts`]), and the
//!   run's own holds;
//! - a step's claim stored with the two locks it was made about, kept only when those are the
//!   lock before the run's first step and the lock the run leaves: the last edge audit
//!   ([`EdgeAudit`]), and the planned changes the one lock-changing batch of a writer that cannot
//!   pair its lock verified ([`VerifiedBatch`]).
//!
//! Ownership follows the mutation-state model: a write cooldown checked is its own, and so is a
//! native command's change to its declared outputs, an edit someone makes to them while the
//! command runs included (see
//! [`ProjectMutationState::run_native`](cooldown_core::ProjectMutationState::run_native)).
//! A change between two of cooldown's steps, or after its last one, breaks the trail, and the
//! lock's moves are then reported as uncomparable rather than credited to the run.

use super::UpgradeAccum;
use crate::app::change_key::ChangeKey;
use crate::app::{ProjectCtx, RunOpts, SecurityInfo, UpgradeEdgeInfo, UpgradeItem, Workspace};
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::redact::SourceLabels;
use cooldown_core::{
    Diagnostic, DiagnosticKind, EdgePolicy, EdgeRebind, FileImages, LockComparison, LockReporting,
    PackageId, ProjectMutationFile, ToolId, ToolRead, ToolWrite, UpdateKind, Version,
};
use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};

/// The contents of a lock, `None` for an absent one.
type LockBytes = Option<Vec<u8>>;

/// The SHA-256 of a lock's contents, `None` for an absent one: all a batch keeps of the locks it
/// found and left, since a run may try many batches it later discards.
type LockDigest = Option<String>;

fn digest(lock: Option<&[u8]>) -> LockDigest {
    lock.map(cooldown_core::fs::hex_sha256)
}

/// The lock at `lock` among `files`, or `None` when they did not capture it.
fn captured_lock<'files>(
    files: &'files [ProjectMutationFile],
    lock: &str,
) -> Option<&'files ProjectMutationFile> {
    files.iter().find(|file| file.path() == lock)
}

/// Reads the file at `path` under `root`, an absent file as `None`.
pub(super) fn read_image(root: &Utf8Path, path: &Utf8Path) -> std::io::Result<LockBytes> {
    match std::fs::read(root.join(path)) {
        Ok(contents) => Ok(Some(contents)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Why a trail's two ends cannot be compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TrailBreak {
    /// A step, or the read that closed the trail, found the lock other than the run left it.
    Changed,
    /// A step left the lock in a state the run cannot name, such as a rollback that conflicted.
    Unnamed,
    /// The read that would close the trail failed.
    Unreadable,
    /// No step captured the lock the run's rows were applied to.
    Uncaptured,
    /// No read confirmed the lock the run left.
    Unconfirmed,
}

impl TrailBreak {
    /// The warning that the changes to `lock` could not be compared for this reason.
    ///
    /// The reason is a fixed phrase: an error's own text can quote the lock, credentials in a
    /// source included.
    fn diagnostic(self, lock: &str) -> Diagnostic {
        let (kind, reason) = match self {
            TrailBreak::Changed => (
                DiagnosticKind::LockConflict,
                "it changed outside cooldown's checked writes",
            ),
            TrailBreak::Unnamed => (
                DiagnosticKind::LockConflict,
                "a step left it in a state cooldown cannot name",
            ),
            TrailBreak::Unreadable => (DiagnosticKind::Filesystem, "it could not be read"),
            TrailBreak::Uncaptured => (
                DiagnosticKind::LockConflict,
                "cooldown captured no state of it",
            ),
            TrailBreak::Unconfirmed => (
                DiagnosticKind::LockConflict,
                "no read confirmed the state cooldown left it in",
            ),
        };
        uncompared(kind, lock, reason)
    }
}

/// The warning that the changes to `lock` could not be compared for `reason`.
fn uncompared(kind: DiagnosticKind, lock: &str, reason: &str) -> Diagnostic {
    Diagnostic::new(
        kind,
        format!("the changes to {lock} could not be compared ({reason}), so no row reports them"),
    )
}

/// What a run owns of one lock: the files the run's first step found, and whether every later
/// step started from the lock the one before left.
///
/// Only the lock decides the trail.
/// A file captured beside it, such as a manifest, is evidence for reading the lock, read twice:
/// as the first step found it, and as the read that closes the trail finds it.
/// A file the first step did not capture never enters `first`, so a later image never stands in
/// for the start.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum LockTrail {
    /// Every step of the run so far started from the lock the previous one left.
    Owned {
        /// The files the run's first step found, the lock among them.
        first: FileImages,
        /// The lock the run's latest step left.
        last: LockBytes,
        /// Every other file a step captured, which the read that closes the trail reads too.
        seen: BTreeSet<Utf8PathBuf>,
    },
    /// The trail's end, confirmed by a read: `last` holds the lock and every file a step
    /// captured beside it, as the read found them.
    Closed { first: FileImages, last: FileImages },
    /// The run's moves cannot be told apart from someone else's.
    Broken(TrailBreak),
}

impl LockTrail {
    /// The trail of a run whose first step found `first`, or `None` when it did not capture the
    /// lock at `lock`.
    pub(super) fn start(first: FileImages, lock: &str) -> Option<Self> {
        let last = first.get(Utf8Path::new(lock))?.clone();
        let seen = first
            .keys()
            .filter(|path| path.as_path() != lock)
            .cloned()
            .collect();
        Some(LockTrail::Owned { first, last, seen })
    }

    /// Continues the trail with a step that found `files`, whose lock must be the one the run
    /// last left.
    fn found(&mut self, files: &[ProjectMutationFile], lock: &str) {
        let Some(found) = captured_lock(files, lock) else {
            return;
        };
        let LockTrail::Owned { last, seen, .. } = self else {
            return;
        };
        if found.contents() != last.as_deref() {
            *self = LockTrail::Broken(TrailBreak::Changed);
            return;
        }
        seen.extend(
            files
                .iter()
                .map(ProjectMutationFile::path)
                .filter(|path| *path != lock)
                .map(Utf8Path::to_owned),
        );
    }

    /// Records that the run's latest step left the lock as `left`, `None` for an absent one.
    pub(super) fn left(&mut self, left: Option<&[u8]>) {
        if let LockTrail::Owned { last, .. } = self {
            *last = left.map(<[u8]>::to_vec);
        }
    }

    /// The trail of this run's steps followed by `later`'s, which must start from the lock this
    /// one left.
    fn then(self, later: LockTrail, lock: &str) -> LockTrail {
        match (self, later) {
            (
                LockTrail::Owned {
                    first,
                    last,
                    mut seen,
                },
                LockTrail::Owned {
                    first: resumed,
                    last: final_lock,
                    seen: later_seen,
                },
            ) => {
                if resumed.get(Utf8Path::new(lock)) != Some(&last) {
                    return LockTrail::Broken(TrailBreak::Changed);
                }
                seen.extend(later_seen);
                LockTrail::Owned {
                    first,
                    last: final_lock,
                    seen,
                }
            }
            (LockTrail::Broken(reason), _) | (_, LockTrail::Broken(reason)) => {
                LockTrail::Broken(reason)
            }
            (LockTrail::Closed { .. }, _) | (_, LockTrail::Closed { .. }) => {
                LockTrail::Broken(TrailBreak::Unconfirmed)
            }
        }
    }

    /// The trail once a read under `root` confirms that the lock at `lock` is still as the run
    /// left it, with every file a step captured beside it as the read finds it.
    pub(super) fn close(self, root: &Utf8Path, lock: &str) -> LockTrail {
        let LockTrail::Owned { first, last, seen } = self else {
            return self;
        };
        let lock = Utf8Path::new(lock);
        let Ok(live) = read_image(root, lock) else {
            return LockTrail::Broken(TrailBreak::Unreadable);
        };
        if live != last {
            return LockTrail::Broken(TrailBreak::Changed);
        }
        let mut end = FileImages::from([(lock.to_owned(), live)]);
        // A file that cannot be read is evidence for neither image.
        for path in seen {
            if let Ok(contents) = read_image(root, &path) {
                end.insert(path, contents);
            }
        }
        LockTrail::Closed { first, last: end }
    }

    /// The trail's two images, once a read closed it.
    fn ends(&self) -> Result<(&FileImages, &FileImages), TrailBreak> {
        match self {
            LockTrail::Closed { first, last } => Ok((first, last)),
            LockTrail::Broken(reason) => Err(*reason),
            LockTrail::Owned { .. } => Err(TrailBreak::Unconfirmed),
        }
    }

    /// The lock at `lock` in the trail's two images, once a read closed it.
    fn lock_ends(&self, lock: &str) -> Option<(&LockBytes, &LockBytes)> {
        let (first, last) = self.ends().ok()?;
        let lock = Utf8Path::new(lock);
        Some((first.get(lock)?, last.get(lock)?))
    }

    /// Whether the trail ends at a lock other than the one it started from, or cannot say.
    fn changed(&self, lock: &str) -> bool {
        self.lock_ends(lock)
            .is_none_or(|(first, last)| first != last)
    }
}

/// The last edge audit of a lock: the rebinds an edge normalization reported between the lock
/// it measured from and the lock it left, and whether its corrective policy could not verify a
/// binding change no rebind reports.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct EdgeAudit {
    /// The lock the audit measured from.
    pub(super) from: LockBytes,
    /// The lock the normalization left.
    pub(super) to: LockBytes,
    pub(super) rebinds: Vec<EdgeRebind>,
    pub(super) incomplete: bool,
}

/// The applied rows of the planned changes one committed batch of a writer that cannot pair its
/// lock verified, with the lock the batch found and the lock it left.
///
/// The batch's outcome carries it until the run accepts the batch, so a trial the run restores
/// discards it with the outcome.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct VerifiedBatch {
    pub(super) from: LockDigest,
    pub(super) to: LockDigest,
    /// The rows of planned changes the lock bears on.
    pub(super) rows: Vec<UpgradeItem>,
    /// The rows of planned changes that raised a manifest-only floor, which stand on the manifest
    /// alone.
    pub(super) floors: Vec<UpgradeItem>,
}

impl VerifiedBatch {
    /// The evidence of a batch that found its files as `found` holds them and left them as
    /// `left` does, its lock at `lock`.
    pub(super) fn new(
        lock: &str,
        found: &[ProjectMutationFile],
        left: &[ProjectMutationFile],
        rows: Vec<UpgradeItem>,
        floors: Vec<UpgradeItem>,
    ) -> Self {
        let lock_digest =
            |files| digest(captured_lock(files, lock).and_then(ProjectMutationFile::contents));
        VerifiedBatch {
            from: lock_digest(found),
            to: lock_digest(left),
            rows,
            floors,
        }
    }
}

/// One security verdict on a pair of endpoints or a version, or the note that two disagree.
#[derive(Debug, Clone, PartialEq)]
enum Verdict {
    Agreed(SecurityInfo),
    Disputed,
}

/// What the run's planner and gate said about the security of version endpoints, each fact
/// about exactly the endpoints it names, never about which batch or requirement moved.
///
/// A security block is about the window, not about any mutation (see [`SecurityInfo`]), so it
/// holds for a move between the same versions whatever steps produced it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct SecurityFacts {
    /// The planner's verdicts, by the member-blind key of the change each judged.
    verdicts: HashMap<ChangeKey, Verdict>,
    /// The gate's facts about locked versions.
    pins: HashMap<(PackageId, Version), Verdict>,
}

impl SecurityFacts {
    /// Notes the planner's verdict `security` on the change `key`.
    pub(super) fn note_verdict(&mut self, key: ChangeKey, security: SecurityInfo) {
        note(&mut self.verdicts, key.member_blind(), security);
    }

    /// Notes the gate's fact `security` about `package` locked at `version`.
    pub(super) fn note_pin(
        &mut self,
        package: PackageId,
        version: Version,
        security: SecurityInfo,
    ) {
        note(&mut self.pins, (package, version), security);
    }

    /// Adds every fact of `later`, a disagreement with a fact already noted disputing both.
    fn extend(&mut self, later: SecurityFacts) {
        for (key, verdict) in later.verdicts {
            merge(&mut self.verdicts, key, verdict);
        }
        for (key, verdict) in later.pins {
            merge(&mut self.pins, key, verdict);
        }
    }

    /// The security block of a move `row` reports: the planner's verdict for exactly its
    /// endpoints, else the gate's fact about the version it lands on, unless two disagree.
    fn of(&self, row: &UpgradeItem, package: &PackageId, to: &Version) -> Option<SecurityInfo> {
        let verdict = match self.verdicts.get(&ChangeKey::of_item(row).member_blind()) {
            Some(verdict) => verdict,
            None => self.pins.get(&(package.clone(), to.clone()))?,
        };
        match verdict {
            Verdict::Agreed(security) => Some(security.clone()),
            Verdict::Disputed => None,
        }
    }
}

/// Notes `security` under `key`, disputing a different verdict already there.
fn note<K: std::hash::Hash + Eq>(facts: &mut HashMap<K, Verdict>, key: K, security: SecurityInfo) {
    merge(facts, key, Verdict::Agreed(security));
}

/// Merges `verdict` into `facts` under `key`, disputing a different verdict already there.
fn merge<K: std::hash::Hash + Eq>(facts: &mut HashMap<K, Verdict>, key: K, verdict: Verdict) {
    match facts.entry(key) {
        Entry::Vacant(entry) => {
            entry.insert(verdict);
        }
        Entry::Occupied(mut entry) => {
            if *entry.get() != verdict {
                entry.insert(Verdict::Disputed);
            }
        }
    }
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
    /// The project root whose lock the run's last step left, read when the run ends to close the
    /// trail; `None` for a preview, whose trail its pass closed while its copy existed, and for an
    /// isolated trial's pass, whose publication reports the trail.
    pub(super) root: Option<Utf8PathBuf>,
    /// The last edge audit of the lock, if an edge normalization ran.
    pub(super) edges: Option<EdgeAudit>,
    /// The committed batches of a writer that cannot pair its lock that verified planned changes.
    pub(super) verified: Vec<VerifiedBatch>,
    pub(super) security: SecurityFacts,
}

impl ProjectLock {
    /// The evidence of `pctx`'s `lock`, which `root` holds when the run ends, before any step.
    pub(super) fn new(pctx: &ProjectCtx, lock: &'static str, root: Option<&Utf8Path>) -> Self {
        ProjectLock {
            tool: pctx.tool,
            project: pctx.rel_path.to_string(),
            lock,
            trail: None,
            root: root.map(Utf8Path::to_owned),
            edges: None,
            verified: Vec::new(),
            security: SecurityFacts::default(),
        }
    }

    /// The evidence of a step outside any pass, such as a refresh or a publication, that holds
    /// only its `trail` of `pctx`'s `lock`.
    pub(super) fn of_trail(
        pctx: &ProjectCtx,
        lock: &'static str,
        trail: LockTrail,
        root: Option<&Utf8Path>,
    ) -> Self {
        ProjectLock {
            trail: Some(trail),
            ..ProjectLock::new(pctx, lock, root)
        }
    }

    /// The lock the run's first step found and the lock the run leaves, whoever wrote it between:
    /// read under `root`, or for a preview as the read that closed its trail found it.
    fn run_ends(&self) -> Option<(LockBytes, LockBytes)> {
        let lock = Utf8Path::new(self.lock);
        match (self.trail.as_ref()?, &self.root) {
            (LockTrail::Owned { first, .. }, Some(root)) => {
                Some((first.get(lock)?.clone(), read_image(root, lock).ok()?))
            }
            (LockTrail::Closed { first, last }, _) => {
                Some((first.get(lock)?.clone(), last.get(lock)?.clone()))
            }
            _ => None,
        }
    }

    /// Whether this is the evidence of `pctx`'s lock.
    pub(super) fn is_of(&self, pctx: &ProjectCtx) -> bool {
        self.tool == pctx.tool && self.project == pctx.rel_path.as_str()
    }

    /// Continues the trail with a step that found `files`, or starts it there.
    pub(super) fn found(&mut self, files: &[ProjectMutationFile]) {
        if let Some(trail) = &mut self.trail {
            trail.found(files, self.lock);
        } else {
            let first = files
                .iter()
                .map(|file| (file.path().to_owned(), file.contents().map(<[u8]>::to_vec)))
                .collect();
            self.trail = LockTrail::start(first, self.lock);
        }
    }

    /// Records that the run's latest step left the lock as `files` hold it.
    pub(super) fn left(&mut self, files: &[ProjectMutationFile]) {
        if let (Some(trail), Some(left)) = (&mut self.trail, captured_lock(files, self.lock)) {
            trail.left(left.contents());
        }
    }

    /// Breaks the trail for `reason`; a broken trail stays broken.
    pub(super) fn break_off(&mut self, reason: TrailBreak) {
        if let Some(trail @ LockTrail::Owned { .. }) = &mut self.trail {
            *trail = LockTrail::Broken(reason);
        }
    }

    /// Records the edge audit `rebinds`, `incomplete` where its corrective policy could not verify
    /// a binding change, of a normalization that measured from the lock `from` and left the lock
    /// as `left` holds it, replacing any earlier audit.
    pub(super) fn audit_edges(
        &mut self,
        from: LockBytes,
        left: &[ProjectMutationFile],
        rebinds: Vec<EdgeRebind>,
        incomplete: bool,
    ) {
        self.edges = Some(EdgeAudit {
            from,
            to: captured_lock(left, self.lock)
                .and_then(ProjectMutationFile::contents)
                .map(<[u8]>::to_vec),
            rebinds,
            incomplete,
        });
    }

    /// Starts the trail at the lock as a read under `root` finds it, before a step outside
    /// cooldown's checked writes that may change it, such as a build, when no step captured the
    /// lock yet.
    ///
    /// The trail's end is then the lock the last checked step left, so such a step's change counts
    /// as the run's change to the lock without any row crediting its moves.
    pub(super) fn found_on_disk(&mut self, root: &Utf8Path) {
        if self.trail.is_some() {
            return;
        }
        if let Ok(contents) = read_image(root, Utf8Path::new(self.lock)) {
            let first = FileImages::from([(Utf8PathBuf::from(self.lock), contents)]);
            self.trail = LockTrail::start(first, self.lock);
        }
    }

    /// Ends a preview's trail while its copy under `root` still exists: for a writer that pairs
    /// its lock, by a read confirming the copy's lock is as the pass left it, and otherwise at
    /// whatever lock the copy holds, the same ends [`run_ends`](Self::run_ends) reads of a source
    /// lock.
    pub(super) fn end_preview(&mut self, root: &Utf8Path, paired: bool) {
        self.trail = self.trail.take().map(|trail| match trail {
            LockTrail::Owned { first, .. } if !paired => {
                let lock = Utf8Path::new(self.lock);
                match read_image(root, lock) {
                    Ok(live) => LockTrail::Closed {
                        first,
                        last: FileImages::from([(lock.to_owned(), live)]),
                    },
                    Err(_) => LockTrail::Broken(TrailBreak::Unreadable),
                }
            }
            trail => trail.close(root, self.lock),
        });
    }

    /// What a later pass's edge normalization measures from: the lock before the run's first
    /// step, and the last audit's rebinds as committed evidence.
    ///
    /// So `preserve` restores a binding to the one the user had before the run, a refresh of a
    /// lock the run staled included.
    pub(super) fn edge_baseline(&self) -> Option<EdgeBaseline> {
        let lock = Utf8Path::new(self.lock);
        let (first, last) = match self.trail.as_ref()? {
            LockTrail::Owned { first, last, .. } => (first, last),
            LockTrail::Closed { first, last } => (first, last.get(lock)?),
            LockTrail::Broken(_) => return None,
        };
        Some(EdgeBaseline {
            before: first.get(lock)?.clone()?,
            last: last.clone(),
            committed: self
                .edges
                .as_ref()
                .map(|audit| audit.rebinds.clone())
                .unwrap_or_default(),
        })
    }

    /// Whether the pass this is the evidence of started from `last`: its first step found it, or,
    /// for a pass whose steps no trail follows, `snapshot`, the lock it read when it began, is it.
    fn starts_from(&self, last: &LockBytes, snapshot: &[u8]) -> bool {
        match &self.trail {
            Some(LockTrail::Owned { first, .. }) => {
                first.get(Utf8Path::new(self.lock)) == Some(last)
            }
            Some(LockTrail::Closed { .. } | LockTrail::Broken(_)) => false,
            None => last.as_deref() == Some(snapshot),
        }
    }
}

/// The lock an edge normalization measures from and the committed edge evidence it reconciles,
/// carried from a project's earlier steps (see [`ProjectLock::edge_baseline`]).
pub(super) struct EdgeBaseline {
    pub(super) before: Vec<u8>,
    /// The lock the earlier steps left, which a pass must start from for the baseline to hold.
    pub(super) last: LockBytes,
    pub(super) committed: Vec<EdgeRebind>,
}

impl EdgeBaseline {
    /// The baseline for the pass `pass` is the evidence of, which read the lock `snapshot` when it
    /// began, when that pass continued the earlier steps.
    ///
    /// A pass that started from another lock, such as one the user edited between two of the
    /// run's steps, gets none: the pre-run bindings no longer describe the lock it changes, and
    /// restoring them would overwrite the user's edit.
    pub(super) fn continued_by(self, pass: Option<&ProjectLock>, snapshot: &[u8]) -> Option<Self> {
        let continues = match pass {
            Some(pass) => pass.starts_from(&self.last, snapshot),
            None => self.last.as_deref() == Some(snapshot),
        };
        continues.then_some(self)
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
        earlier.edges = later.edges.or(earlier.edges);
        earlier.verified.extend(later.verified);
        earlier.security.extend(later.security);
        self.locks.push(earlier);
    }

    /// The edge baseline of `pctx`'s lock from the steps the accumulator holds.
    pub(super) fn edge_baseline(&self, pctx: &ProjectCtx) -> Option<EdgeBaseline> {
        self.locks
            .iter()
            .find(|lock| lock.is_of(pctx))
            .and_then(ProjectLock::edge_baseline)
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

impl Workspace {
    /// Replaces the passes' applied rows of every lock the run wrote with what the lock evidence
    /// proves, once every pass and rerun is over.
    ///
    /// A lock whose writer pairs its moves reports them once a read closed its trail, confirming
    /// the lock is still as the run's last step left it ([`report_paired`]).
    /// One whose writer cannot keeps only the planned changes of a batch that spans the run's
    /// first lock and the lock it leaves ([`report_unpaired`]).
    /// The run counts as having applied something once a lock it owned changed, whatever rows
    /// report it.
    /// Edge rows name sources by labels drawn over every edge row of the run, so one source keeps
    /// one label across projects ([`SourceLabels`]).
    pub(super) fn report_lock_moves(&self, opts: &RunOpts, acc: &mut UpgradeAccum) {
        let mut locks = std::mem::take(&mut acc.locks);
        let mut edges = Vec::new();
        for pctx in self.scoped_projects(opts) {
            let (Some(reader), Some(writer)) = (self.adapter(pctx.tool), self.mutator(pctx.tool))
            else {
                continue;
            };
            let (lock, paired) = match writer.lock_reporting() {
                LockReporting::Paired { lock } => (lock, true),
                LockReporting::Unpaired { lock } => (lock, false),
                LockReporting::NoLock => continue,
            };
            let evidence = locks
                .iter()
                .position(|evidence| evidence.is_of(pctx))
                .map(|index| locks.swap_remove(index));
            let diagnostics = if paired {
                let evidence = evidence.map(|mut evidence| {
                    if let Some(root) = &evidence.root {
                        evidence.trail = evidence.trail.map(|trail| trail.close(root, lock));
                    }
                    evidence
                });
                acc.lock_written |= evidence
                    .as_ref()
                    .and_then(|evidence| evidence.trail.as_ref())
                    .is_some_and(|trail| trail.changed(lock));
                let report = LockReport {
                    pctx,
                    lock,
                    evidence,
                };
                report_paired(&report, writer, reader, acc, &mut edges)
            } else {
                report_unpaired(pctx, lock, evidence.as_ref(), acc)
            };
            acc.warnings
                .extend(diagnostics.into_iter().map(|diagnostic| {
                    diagnostic
                        .with_tool(pctx.tool.as_str())
                        .with_project(pctx.rel_path.as_str())
                        .with_path(lock)
                }));
        }
        let labels = SourceLabels::new(edges.iter().flat_map(|edge| edge.rebind.sources()));
        acc.items
            .extend(edges.iter().map(|edge| edge_item(edge, &labels)));
    }
}

/// One project's lock and the run's evidence for it, its trail closed.
struct LockReport<'a> {
    pctx: &'a ProjectCtx,
    lock: &'static str,
    evidence: Option<ProjectLock>,
}

impl LockReport<'_> {
    fn trail(&self) -> Option<&LockTrail> {
        self.evidence.as_ref()?.trail.as_ref()
    }
}

/// Replaces the applied rows of a lock whose writer pairs its moves with the moves from the
/// trail's first image to its last ([`move_rows`]), and adds its edge rebinds to `edges`
/// ([`edge_rows`]), returning the warnings for what no row may report.
///
/// No rows report the moves of a trail that cannot be compared, such as one no step captured
/// although the passes reported rows on the lock, or one whose lock changed after the run's last
/// step.
fn report_paired<'a>(
    report: &LockReport<'a>,
    writer: &dyn ToolWrite,
    reader: &dyn ToolRead,
    acc: &mut UpgradeAccum,
    edges: &mut Vec<EdgeRow<'a>>,
) -> Vec<Diagnostic> {
    let LockReport { pctx, lock, .. } = *report;
    let (tool, project) = (pctx.tool, pctx.rel_path.as_str());
    let (pass_rows, kept): (Vec<UpgradeItem>, Vec<UpgradeItem>) = std::mem::take(&mut acc.items)
        .into_iter()
        .partition(|item| of_project(item, tool, project) && is_applied_version_row(item));
    acc.items = kept;
    let audit = report
        .evidence
        .as_ref()
        .and_then(|evidence| evidence.edges.as_ref());
    let trail = match report.trail() {
        Some(trail) => trail,
        None if !pass_rows.is_empty() || audit.is_some() => {
            return vec![TrailBreak::Uncaptured.diagnostic(lock)];
        }
        None => return Vec::new(),
    };
    let mut warnings = Vec::new();
    let ends = trail.ends();
    if let Some(audit) = audit {
        if let Some(rows) = edge_rows(audit, trail, report, reader) {
            edges.extend(rows);
            if audit.incomplete {
                acc.strict_incomplete = true;
                warnings.push(Diagnostic::new(
                    DiagnosticKind::LockConflict,
                    format!(
                        "the edge policy could not verify every binding change in {lock}, so no edge row reports those it could not"
                    ),
                ));
            }
        } else {
            acc.strict_incomplete |= matches!(
                pctx.edge_policy,
                EdgePolicy::Preserve | EdgePolicy::Canonicalize
            );
            // A trail that cannot be compared gets its own warning below.
            if ends.is_ok() {
                warnings.push(Diagnostic::new(
                    DiagnosticKind::LockConflict,
                    format!(
                        "the edge bindings of {lock} could not be audited, since the lock changed after cooldown last checked them, so no edge row reports them"
                    ),
                ));
            }
        }
    }
    let comparison = match ends {
        Err(reason) => Err(reason.diagnostic(lock)),
        // Equal images hold equal locks and equal evidence, so they prove no move.
        Ok((first, last)) if first == last => Ok(LockComparison::default()),
        Ok((first, last)) => writer
            .compare_lock(&pctx.project, first, last)
            .map_err(|err| {
                uncompared(
                    err.diagnostic_kind(),
                    lock,
                    "one of its images did not parse",
                )
            }),
    };
    match comparison {
        Ok(comparison) => {
            let security = report.evidence.as_ref().map(|evidence| &evidence.security);
            let MoveRows {
                rows,
                warnings: held,
            } = move_rows(
                &comparison,
                &RowEvidence {
                    tool,
                    project,
                    items: &acc.items,
                    security,
                },
            );
            acc.items.extend(rows);
            warnings.extend(held);
            if comparison.unpaired {
                warnings.push(Diagnostic::new(
                    DiagnosticKind::UnpairedMove,
                    format!(
                        "some versions in {lock} changed with no surviving requirement to tell which version replaced which, so no row reports them"
                    ),
                ));
            }
        }
        Err(uncompared) => warnings.push(uncompared),
    }
    warnings
}

/// The edge rows of a lock's last edge audit, or `None` when the audit did not measure from the
/// trail's first lock to its last, so it describes another lock.
///
/// The audit is the writer's own reconciliation of every earlier pass's corrections with the lock
/// it left, so a rebind a later pass undid, or a correction a later pass overrode, is already
/// gone from it.
/// A corrective policy whose audit no longer describes the lock is incomplete.
fn edge_rows<'a>(
    audit: &EdgeAudit,
    trail: &LockTrail,
    report: &LockReport<'a>,
    reader: &dyn ToolRead,
) -> Option<Vec<EdgeRow<'a>>> {
    let (first, last) = trail.lock_ends(report.lock)?;
    (*first == audit.from && *last == audit.to).then(|| {
        audit
            .rebinds
            .iter()
            .map(|rebind| EdgeRow {
                pctx: report.pctx,
                // Informational: the kind of the binding jump, when classifiable.
                kind: reader
                    .classify_update_kind(rebind.from.as_str(), rebind.to.as_str())
                    .unwrap_or(UpdateKind::Minor),
                rebind: rebind.clone(),
            })
            .collect()
    })
}

/// One lock-edge rebind in `pctx`'s project that the report shows, before its sources are labelled.
struct EdgeRow<'a> {
    pctx: &'a ProjectCtx,
    kind: UpdateKind,
    rebind: EdgeRebind,
}

/// The report row for one lock-edge rebind: the package column names the dependency whose binding
/// moved, From/To carry the binding versions, and the `edge` block names the dependent and the
/// policy outcome.
/// Version summary counts exclude edge rows explicitly.
///
/// Every source the row shows is its label in `labels`, never the source itself, which may carry
/// a credential in its path.
fn edge_item(row: &EdgeRow<'_>, labels: &SourceLabels) -> UpgradeItem {
    let EdgeRow { pctx, kind, rebind } = row;
    let label = |source: Option<&str>| source.map(|source| labels.label(source));
    UpgradeItem {
        name: rebind.dependency.name.clone(),
        tool: pctx.tool.as_str().to_string(),
        project: pctx.rel_path.to_string(),
        direct: false,
        downgrade: false,
        members: Vec::new(),
        registry: label(rebind.dependency.registry.as_deref()),
        from: rebind.from.to_string(),
        to: rebind.to.to_string(),
        kind: *kind,
        applied: rebind.action.is_applied(),
        skipped: None,
        error: None,
        edge: Some(UpgradeEdgeInfo {
            dependent: rebind.dependent.clone(),
            dependent_version: rebind.dependent_version.to_string(),
            dependent_source: label(rebind.dependent_source.as_deref()),
            action: rebind.action,
            detail: edge_detail(rebind, labels),
        }),
        security: None,
    }
}

/// The detail of an edge row: the policy's reason, then the move between the sources of the two
/// blocks the edge bound, each block spelled as its lock entry with its source's label.
fn edge_detail(rebind: &EdgeRebind, labels: &SourceLabels) -> Option<String> {
    // A reason names no source, but scrubbing it keeps an adapter's slip from showing user
    // information.
    let reason = rebind
        .detail
        .as_deref()
        .map(cooldown_core::redact::url_secrets);
    let moved = rebind.source_move.as_ref().map(|moved| {
        let name = &rebind.dependency.name;
        let block = |version: &Version, source: Option<&str>| match source {
            Some(source) => format!("{name} {version} ({})", labels.label(source)),
            None => format!("{name} {version}"),
        };
        format!(
            r#"the binding target changed: "{}" → "{}""#,
            block(&rebind.from, moved.from.as_deref()),
            block(&rebind.to, moved.to.as_deref())
        )
    });
    match (reason, moved) {
        (Some(reason), Some(moved)) => Some(format!("{reason}; {moved}")),
        (reason, moved) => reason.or(moved),
    }
}

/// Replaces a lock's applied rows, for a writer that cannot pair it, with the planned rows of a
/// committed batch that found the lock the run's first step found and left the lock the run
/// leaves, and returns the warning that the lock's collateral moves are unavailable when the run
/// changed it.
///
/// Once two committed batches changed the lock, none keeps its rows, whatever the ends show: the
/// run reports no applied row there, only the warning.
/// A build that put the first lock back leaves neither.
/// A lock that cannot be read when the run ends keeps no row and counts as changed.
/// A row raising a manifest-only floor stands on the manifest alone.
fn report_unpaired(
    pctx: &ProjectCtx,
    lock: &str,
    evidence: Option<&ProjectLock>,
    acc: &mut UpgradeAccum,
) -> Vec<Diagnostic> {
    let ends = evidence.and_then(ProjectLock::run_ends);
    let verified = evidence.map_or(&[][..], |evidence| evidence.verified.as_slice());
    let lock_batches = verified
        .iter()
        .filter(|batch| batch.from != batch.to)
        .count();
    let run_digests = ends
        .as_ref()
        .map(|(first, last)| (digest(first.as_deref()), digest(last.as_deref())));
    let spans = |batch: &VerifiedBatch| {
        lock_batches < 2
            && run_digests
                .as_ref()
                .is_some_and(|(first, last)| *first == batch.from && *last == batch.to)
    };
    acc.items.retain(|item| {
        !of_project(item, pctx.tool, pctx.rel_path.as_str()) || !is_applied_version_row(item)
    });
    for batch in verified {
        if spans(batch) {
            acc.items.extend(batch.rows.iter().cloned());
        }
        acc.items.extend(batch.floors.iter().cloned());
    }
    let owned = evidence.is_some_and(|evidence| evidence.trail.is_some());
    let changed = owned && ends.is_none_or(|(first, last)| first != last);
    acc.lock_written |= changed;
    if !changed {
        return Vec::new();
    }
    vec![Diagnostic::new(
        DiagnosticKind::UnpairedMove,
        format!(
            "the collateral changes to {lock} are unavailable, since cooldown cannot pair its entries yet; only the planned changes of a batch that spans the whole run are reported"
        ),
    )]
}

/// What a project's rows and passes say beside its lock's moves.
pub(super) struct RowEvidence<'a> {
    pub(super) tool: ToolId,
    pub(super) project: &'a str,
    /// Every other row of the run, the project's held rows among them.
    pub(super) items: &'a [UpgradeItem],
    /// The security facts of the project's passes.
    pub(super) security: Option<&'a SecurityFacts>,
}

/// The rows of a lock's moves, and the warnings for the moves no row may report.
pub(super) struct MoveRows {
    pub(super) rows: Vec<UpgradeItem>,
    pub(super) warnings: Vec<Diagnostic>,
}

/// The applied rows of a lock's moves, one per move, and the warnings for the moves no row may
/// report.
///
/// A move's direction, kind and members are the writer's, from the two images alone.
/// It carries a security block only from the facts about its exact endpoints
/// ([`SecurityFacts`]), and none when another source shares its registry label.
/// A move whose package and versions are those of a change the run held would read as that
/// candidate landing, so a warning names it instead: a hold already means the change did not
/// fully land.
pub(super) fn move_rows(comparison: &LockComparison, evidence: &RowEvidence<'_>) -> MoveRows {
    let RowEvidence {
        tool,
        project,
        items,
        security,
    } = *evidence;
    let held: HashSet<ChangeKey> = items
        .iter()
        .filter(|item| of_project(item, tool, project) && item.skipped.is_some())
        .map(|item| ChangeKey::of_item(item).member_blind())
        .collect();
    let mut rows = Vec::new();
    let mut warnings = Vec::new();
    for moved in &comparison.moves {
        let name = &moved.package.name;
        let (from, to) = (&moved.from, &moved.to);
        let mut row = UpgradeItem {
            name: name.clone(),
            tool: tool.as_str().to_string(),
            project: project.to_string(),
            direct: !moved.members.is_empty(),
            downgrade: moved.downgrade,
            members: moved.members.clone(),
            registry: moved.package.registry.clone(),
            from: from.to_string(),
            to: to.to_string(),
            kind: moved.kind,
            applied: true,
            skipped: None,
            error: None,
            edge: None,
            security: None,
        };
        if held.contains(&ChangeKey::of_item(&row).member_blind()) {
            warnings.push(
                Diagnostic::new(
                    DiagnosticKind::UnpairedMove,
                    format!(
                        "{name} moved from {from} to {to} although cooldown held that change; no row reports this move, which would read as the held {name} {from} → {to} candidate landing"
                    ),
                )
                .with_package(name.clone()),
            );
            continue;
        }
        if !moved.label_shared {
            row.security = security.and_then(|facts| facts.of(&row, &moved.package, to));
        }
        rows.push(row);
    }
    MoveRows { rows, warnings }
}

#[cfg(test)]
mod tests;
