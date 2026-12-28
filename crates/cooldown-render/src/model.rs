//! The serializable view model — the stable `--json` contract. One common envelope, with
//! command-specific `summary`, `items[]`, and a flattened command-specific top-level `meta`.
//!
//! [`SCHEMA_VERSION`] identifies the exact closed JSON Schema contract.
//! Any output field or enum change bumps it because schema objects reject unknown properties.

use cooldown_core::{
    AdvisoryMode, AdvisorySeverity, AdvisorySourceId, AdvisorySourceKind, Diagnostic,
    EdgeBindingAction, HeldReason, LockStatus, MemberRef, SkipReason, Status, UpdateKind,
};
use serde::{Serialize, Serializer};

/// The JSON schema version.
pub const SCHEMA_VERSION: u32 = 11;

/// The one common envelope, identical in shape across tools and commands.
///
/// Every `--json` document is an `Envelope`. The three type parameters carry the
/// command-specific parts: `M` the flattened top-level [`meta`](Envelope::meta),
/// `S` the [`summary`](Envelope::summary) counts, and `I` the
/// [`items`](Envelope::items) element. The remaining fields are common to all
/// commands. Serialize one with [`to_json`](crate::to_json).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Envelope<M: Serialize, S: Serialize, I: Serialize> {
    /// The contract version, always [`SCHEMA_VERSION`]. Serialized as `schemaVersion`.
    pub schema_version: u32,
    /// The command that produced this envelope, e.g. `"outdated"` or `"check"`.
    pub command: &'static str,
    /// Whether the run succeeded; mirrors the process exit code (`true` iff `0`).
    pub ok: bool,
    /// RFC3339 UTC timestamp marking when the envelope was generated.
    pub generated_at: String,
    /// Command-specific top-level fields (flattened): `scope`/`artifactScope` for check, etc.
    #[serde(flatten)]
    pub meta: M,
    /// The command-specific aggregate counts (e.g. [`OutdatedSummary`], [`CheckSummary`]).
    pub summary: S,
    /// The per-dependency rows (e.g. [`OutdatedItem`], [`CheckItem`]).
    pub items: Vec<I>,
    /// Non-fatal [`Diagnostic`]s that did not affect the exit code.
    pub warnings: Vec<Diagnostic>,
    /// Fatal or per-item [`Diagnostic`]s encountered during the run.
    pub errors: Vec<Diagnostic>,
}

impl<M: Serialize, S: Serialize, I: Serialize> Envelope<M, S, I> {
    /// Builds an envelope with empty `warnings`/`errors` and the current [`SCHEMA_VERSION`].
    ///
    /// Push diagnostics onto [`warnings`](Envelope::warnings) and
    /// [`errors`](Envelope::errors) afterwards if any were collected.
    pub fn new(
        command: &'static str,
        ok: bool,
        generated_at: String,
        meta: M,
        summary: S,
        items: Vec<I>,
    ) -> Self {
        Envelope {
            schema_version: SCHEMA_VERSION,
            command,
            ok,
            generated_at,
            meta,
            summary,
            items,
            warnings: Vec::new(),
            errors: Vec::new(),
        }
    }
}

/// The resolved window block on an item: `{ minAgeDays, source, clampedBy?, shortenedBy? }`.
///
/// Days are display-only float days; the boundary comparison is on the underlying instant.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Window {
    /// The resolved minimum age in (fractional) days the dependency must reach.
    pub min_age_days: f64,
    /// Which config layer decided the window: its origin token, followed by `:<selector>` when a
    /// rule decided it, such as `"default"` or `"repo:cooldown.toml:package=left-pad"`.
    ///
    /// [`Origin::token`](cooldown_core::Origin::token) defines the token, including how it names
    /// a file inside and outside the repository.
    pub source: String,
    /// The origin token of the layer whose `floor` tightened the window, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clamped_by: Option<String>,
    /// The advisory whose security window replaced the ordinary one (`[advisories]` shorten
    /// mode), if any.
    ///
    /// A sibling of [`clamped_by`](Window::clamped_by), kept separate on purpose: a clamp
    /// tightens, a shorten loosens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shortened_by: Option<String>,
}

/// The advisory block on a security-relevant row: which advisories [`version`](Self::version)
/// fixes and whether the security window was actually applied to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SecurityInfo {
    /// The version this block describes.
    ///
    /// On a `check` row it is the locked pin (the row's `current`); on an `outdated` row it is
    /// the security-relevant candidate, which need not be the candidate whose cooldown the row
    /// displays — an applied fix wins over a newer, merely-annotated candidate.
    pub version: String,
    /// The advisory ids the version fixes (`GHSA-…`, `GO-…`, …).
    pub fixes: Vec<String>,
    /// The highest normalized severity among [`fixes`](SecurityInfo::fixes):
    /// `low|moderate|high|critical|unknown`.
    pub severity: AdvisorySeverity,
    /// The advisory source the ids came from (e.g. `"osv"`).
    pub source: AdvisorySourceId,
    /// Whether the security window replaced the ordinary one for this row (`false` under the
    /// annotate-only flag mode, or when the security window would not have been shorter).
    ///
    /// This is about the *window*, not about any mutation: on an `upgrade` row it says the
    /// shorter window is what made the target eligible, which a later gate may still reject —
    /// [`UpgradeItem::applied`] is what says the change landed.
    pub applied: bool,
}

/// The `latest` block on an [`OutdatedItem`]: the newest existing version and its age.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LatestInfo {
    /// The newest existing version string, adoptable or not.
    pub version: String,
    /// The RFC3339 publish timestamp of [`version`](LatestInfo::version), if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    /// The age of [`version`](LatestInfo::version) in (fractional) days, if its publish time is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age_days: Option<f64>,
}

/// The status of an `outdated` item.
///
/// Serialized in `snake_case`. This is the render-side mirror of
/// [`cooldown_core::Status`], plus an [`Error`](OutdatedStatus::Error) variant
/// for items whose evaluation failed. Convert from a core status with the
/// [`From<Status>`](OutdatedStatus::from) impl.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutdatedStatus {
    /// No newer adoptable version exists.
    UpToDate,
    /// A newer version exists and has matured past its window.
    Adoptable,
    /// A newer version has matured past its window, but `upgrade` does not land it.
    ///
    /// Either the whole-graph upgrade resolve holds it out of the graph, or `upgrade` does not move
    /// the dependency on its own.
    /// The matured version still appears as [`adoptable_target`](OutdatedItem::adoptable_target),
    /// the blocker (when one can be named) as [`blocked_by`](OutdatedItem::blocked_by), and why as
    /// [`blocked_reason`](OutdatedItem::blocked_reason).
    /// `upgrade` reports the same dependency as held or leaves it alone, so the two commands agree.
    Blocked,
    /// A newer version exists but is younger than its window.
    InCooldown,
    /// Exempted by an `allow` rule (or a pseudo/commit pin).
    Exempt,
    /// Pinned, so it will not move on its own: a commit pin or an exact manifest pin.
    Held,
    /// The currently-locked version is itself younger than its window.
    CurrentInCooldown,
    /// The relevant release has no known publish time.
    UnknownAge,
    /// Evaluation of this item failed; see the item's [`error`](OutdatedItem::error).
    Error,
}

impl From<Status> for OutdatedStatus {
    fn from(s: Status) -> Self {
        match s {
            Status::UpToDate => OutdatedStatus::UpToDate,
            Status::Adoptable => OutdatedStatus::Adoptable,
            Status::InCooldown => OutdatedStatus::InCooldown,
            Status::Exempt => OutdatedStatus::Exempt,
            Status::Held => OutdatedStatus::Held,
            Status::CurrentInCooldown => OutdatedStatus::CurrentInCooldown,
            Status::UnknownAge => OutdatedStatus::UnknownAge,
        }
    }
}

impl OutdatedStatus {
    /// Ordering key for the report: things needing attention first, the ready-to-adopt updates
    /// last (so the actionable "what's still cooling / stuck" rows lead).
    #[must_use]
    pub fn sort_rank(self) -> u8 {
        match self {
            OutdatedStatus::Error => 0,
            OutdatedStatus::UnknownAge => 1,
            OutdatedStatus::Held => 2,
            OutdatedStatus::Blocked => 3,
            OutdatedStatus::CurrentInCooldown => 4,
            OutdatedStatus::InCooldown => 5,
            OutdatedStatus::Exempt => 6,
            OutdatedStatus::UpToDate => 7,
            OutdatedStatus::Adoptable => 8,
        }
    }
}

/// One row in an `outdated` report: a dependency and its newest adoptable/latest versions.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutdatedItem {
    /// The package name (tool-native identifier).
    pub name: String,
    /// The tool the package belongs to, e.g. `"go"`, `"cargo"`, or `"uv"`.
    pub tool: String,
    /// The project (manifest/workspace member) the dependency was found in.
    pub project: String,
    /// The registry the version data came from, omitted when not applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registry: Option<String>,
    /// Whether this is a direct dependency (as opposed to transitive).
    pub direct: bool,
    /// The currently-locked version.
    pub current: String,
    /// The workspace member package(s) that declare this dependency at this version (e.g. cargo
    /// member crates, pnpm/npm workspace packages). Empty when the source cannot be attributed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<MemberRef>,
    /// The resolved cooldown [`Window`] applied to this dependency.
    pub window: Window,
    /// Age in (fractional) days of the shown upgrade candidate — the version whose
    /// [`window`](OutdatedItem::window) is shown. Omitted when there is no newer candidate (up to
    /// date, a commit pin) or its publish time is unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_age_days: Option<f64>,
    /// The version the cooldown countdown refers to, when it is *not* the
    /// [`latest`](OutdatedItem::latest) version — e.g. under `--countdown soonest`, where an
    /// intermediate version matures before the newest one. Omitted when the countdown tracks the
    /// latest version (the default).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_version: Option<String>,
    /// The verdict for this dependency.
    pub status: OutdatedStatus,
    /// The matured version the row offers, if any.
    ///
    /// For an `adoptable` or `exempt` row it is the version `upgrade --dry-run` lands, and for a
    /// `blocked` row the version it tried and held; either can differ from the newest matured
    /// version, which every other row offers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adoptable_target: Option<String>,
    /// When `status` is [`OutdatedStatus::Blocked`], the package whose requirement holds the matured
    /// [`adoptable_target`](OutdatedItem::adoptable_target) out of the resolved graph, when one can be
    /// named. Omitted for every other status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_by: Option<String>,
    /// When `status` is [`OutdatedStatus::Blocked`], why `upgrade` does not land the target: the
    /// message the upgrade resolve's skip row carries (a partial landing and its remedy, a
    /// workspace split and the flag that converges it, a refused duplicate copy), or that `upgrade`
    /// does not move the dependency on its own.
    /// The row explains itself without a full `upgrade --dry-run`.
    /// Omitted for every other status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    /// Why a held dependency cannot move automatically.
    ///
    /// JSON serializes this as the human-readable `heldBy` string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held_by: Option<HeldBy>,
    /// The newest existing version and its age, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest: Option<LatestInfo>,
    /// Present iff the row is security-relevant: a candidate fixes an advisory affecting the
    /// current pin (see [`SecurityInfo`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security: Option<SecurityInfo>,
    /// The error that prevented evaluation, present iff `status` is [`OutdatedStatus::Error`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Diagnostic>,
}

pub(crate) fn held_reason_label(reason: &HeldReason) -> String {
    match reason {
        HeldReason::ExactPin => "pinned".to_string(),
        HeldReason::CommitPin => "commit pin".to_string(),
        HeldReason::GraphCeiling => "graph ceiling".to_string(),
        HeldReason::DeclaredBound(requirement) => format!("bound {requirement}"),
        HeldReason::MaxMajor(limit) => format!("max-major {limit}"),
        HeldReason::DistTag(version) => format!("dist-tag latest {version}"),
        HeldReason::RustVersion(version) => format!("needs Rust {version}"),
    }
}

/// A typed held reason that serializes to the stable human-readable `heldBy` string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldBy(HeldReason);

impl HeldBy {
    /// Returns the underlying domain reason for filtering or terminal rendering.
    #[must_use]
    pub fn reason(&self) -> &HeldReason {
        &self.0
    }
}

impl From<HeldReason> for HeldBy {
    fn from(reason: HeldReason) -> Self {
        Self(reason)
    }
}

impl Serialize for HeldBy {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&held_reason_label(&self.0))
    }
}

/// The aggregate counts for an `outdated` report, keyed by [`OutdatedStatus`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutdatedSummary {
    /// The total number of dependencies evaluated.
    pub total: usize,
    /// Projects skipped because their stale lock was allowed but could not be evaluated safely.
    pub skipped_stale_projects: usize,
    /// The number with status [`OutdatedStatus::Adoptable`].
    pub adoptable: usize,
    /// The number with status [`OutdatedStatus::Blocked`] — matured, but `upgrade` does not land
    /// it.
    pub blocked: usize,
    /// The number with status [`OutdatedStatus::InCooldown`].
    pub in_cooldown: usize,
    /// The number with status [`OutdatedStatus::UpToDate`].
    pub up_to_date: usize,
    /// The number with status [`OutdatedStatus::Exempt`].
    pub exempt: usize,
    /// The number with status [`OutdatedStatus::Held`].
    pub held: usize,
    /// The number with status [`OutdatedStatus::UnknownAge`].
    pub unknown_age: usize,
    /// The number whose evaluation failed (status [`OutdatedStatus::Error`]).
    pub errors: usize,
}

/// The flattened top-level `meta` for `outdated`. The command has no extra top-level fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OutdatedMeta {}

/// The status of a `check` finding. Passing (mature/exempt) deps are not findings; they are counted
/// in `summary` instead.
///
/// Serialized in `snake_case`. Derived from a core [`cooldown_core::Status`] by
/// [`check_status_of`](crate::tty::check_status_of), which returns `None` for
/// passing dependencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    /// The locked version is younger than its window — the gate failed for this dependency.
    Violation,
    /// A violation that has been acknowledged (baselined) and so does not fail the gate.
    Acknowledged,
    /// A too-fresh transitive dependency permitted by `check --transitive allow`: reported but
    /// non-fatal, and distinct from a baselined acknowledgment so the two stay auditable apart.
    Allowed,
    /// The relevant release has no known publish time, so maturity could not be decided.
    UnknownAge,
    /// Evaluation of this dependency failed; see the item's [`error`](CheckItem::error).
    Error,
}

impl CheckStatus {
    /// Maps a core pin status to the `check` finding row status. Passing statuses return `None`.
    #[must_use]
    pub fn from_pin_status(status: Status, acknowledged: bool) -> Option<Self> {
        if acknowledged {
            return Some(CheckStatus::Acknowledged);
        }
        match status {
            Status::CurrentInCooldown => Some(CheckStatus::Violation),
            Status::UnknownAge => Some(CheckStatus::UnknownAge),
            Status::UpToDate
            | Status::Exempt
            | Status::Adoptable
            | Status::InCooldown
            | Status::Held => None,
        }
    }

    /// Ordering key for the report: gate failures first, the acknowledged rows last.
    #[must_use]
    pub fn sort_rank(self) -> u8 {
        match self {
            CheckStatus::Violation => 0,
            CheckStatus::Error => 1,
            CheckStatus::UnknownAge => 2,
            CheckStatus::Acknowledged => 3,
            CheckStatus::Allowed => 4,
        }
    }
}

/// One finding in a `check` report: a dependency that did not pass the cooldown gate cleanly.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckItem {
    /// The package name (tool-native identifier).
    pub name: String,
    /// The tool the package belongs to, e.g. `"go"`, `"cargo"`, or `"uv"`.
    pub tool: String,
    /// The project (manifest/workspace member) the dependency was found in.
    pub project: String,
    /// The workspace member package(s) that declare this dependency. Empty when not attributable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<MemberRef>,
    /// The registry the version data came from, omitted when not applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registry: Option<String>,
    /// Whether this is a direct dependency (as opposed to transitive).
    pub direct: bool,
    /// The currently-locked version that was checked.
    pub current: String,
    /// The RFC3339 publish timestamp of [`current`](CheckItem::current), if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    /// The age of [`current`](CheckItem::current) in (fractional) days, if its publish time is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age_days: Option<f64>,
    /// The resolved cooldown [`Window`] applied to this dependency.
    pub window: Window,
    /// The finding's status.
    pub status: CheckStatus,
    /// Whether the resolved graph forces this (too-fresh) version (MVS floor / `=` pin).
    pub graph_held: bool,
    /// The lowest version the resolved graph permits, when [`graph_held`](CheckItem::graph_held).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph_floor: Option<String>,
    /// Present iff the pin is security-relevant: the locked version is itself an advisory's fix
    /// version (see [`SecurityInfo`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security: Option<SecurityInfo>,
    /// The error that prevented evaluation, present iff `status` is [`CheckStatus::Error`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Diagnostic>,
}

/// The aggregate counts for a `check` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckSummary {
    /// The total number of dependencies checked.
    pub checked: usize,
    /// Projects skipped because their stale lock was allowed but could not be evaluated safely.
    pub skipped_stale_projects: usize,
    /// How many of [`checked`](CheckSummary::checked) are direct dependencies.
    pub direct: usize,
    /// The number exempted by an `allow` rule or a pseudo/commit pin (passing, not findings).
    pub exempt: usize,
    /// The number of violations that were acknowledged (baselined).
    pub acknowledged: usize,
    /// The number of too-fresh transitive deps permitted by `check --transitive allow`
    /// (status [`CheckStatus::Allowed`]; reported, non-fatal).
    pub allowed: usize,
    /// The number with status [`CheckStatus::UnknownAge`].
    pub unknown_age: usize,
    /// The number whose evaluation failed (status [`CheckStatus::Error`]).
    pub errors: usize,
    /// The number of unacknowledged violations (status [`CheckStatus::Violation`]).
    pub violations: usize,
    /// How many evaluated pins are security-relevant (the locked version is an advisory's fix).
    pub security_relevant: usize,
}

/// The flattened top-level `meta` for `check`: the scope of the run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckMeta {
    /// The graph scope: `"lockfile-graph"` (the full resolved graph) or `"direct-only"`.
    pub scope: String,
    /// The artifact scope: `"environment"` (relevant artifacts only) or `"all"`.
    pub artifact_scope: String,
    /// The locked packages the gate says nothing about.
    pub unjudged: Vec<UnjudgedItem>,
}

/// A locked package that `check` does not judge, since no registry cooldown reads knows its age.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnjudgedItem {
    /// The package's name in the lock.
    pub name: String,
    /// The tool token.
    pub tool: String,
    /// The project path relative to the repo root.
    pub project: String,
    /// The locked version, omitted when the lock records none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Where the lock says the package comes from, such as a Git URL, without credentials.
    pub source: String,
}

/// Why a planned mutation was not applied. Mirrors a [`cooldown_core::SkipReason`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkippedInfo {
    /// The structured reason the change was skipped.
    pub reason: SkipReason,
    /// A human-readable explanation of the skip.
    pub message: String,
    /// The offending dependency that forced the skip (e.g. a too-fresh transitive), if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offending: Option<String>,
}

/// The lock-edge block on an [`UpgradeItem`]: which dependent's edge was rebound between two
/// coexisting versions of the row's package, and what the edge policy did about it.
/// Present iff the row reports an edge *binding* move rather than a package version change (cargo
/// only; see [`cooldown_core::EdgePolicy`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeEdgeInfo {
    /// The dependent package whose edge moved (e.g. `diesel`).
    pub dependent: String,
    /// The dependent's resolved version.
    pub dependent_version: String,
    /// The label of the dependent's package source, absent for path and workspace packages.
    ///
    /// The label is the source's kind and host, such as `sparse:index.example.com`, or
    /// `crates.io`, numbered as `#1`, `#2` where two sources the report names share one.
    /// The row's `registry` names the dependency's source the same way.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dependent_source: Option<String>,
    /// What the edge policy did or observed.
    pub action: EdgeBindingAction,
    /// The reason a correction was withheld or unaddressable, and the move between two sources,
    /// named by their labels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// One row in an `upgrade` or `fix` report: either a package version change or a lock-edge binding
/// outcome, distinguished by [`edge`](UpgradeItem::edge).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeItem {
    /// Distinguishes copies that share the same public registry label in report provenance.
    #[serde(skip)]
    pub index: Option<String>,
    /// The package name (tool-native identifier).
    pub name: String,
    /// The tool the package belongs to, e.g. `"go"`, `"cargo"`, or `"uv"`.
    pub tool: String,
    /// The project (manifest/workspace member) the dependency was found in.
    pub project: String,
    /// Whether the dependency is declared directly by a workspace member; `false` means transitive
    /// (the report attributes it as "via …").
    pub direct: bool,
    /// Whether the change lowers the version (a cooldown rollback) rather than raising it; drives the
    /// "downgraded" vs "upgraded" status word.
    #[serde(default)]
    pub downgrade: bool,
    /// The workspace member package(s) that declare this dependency (direct) or reach it through the
    /// graph (transitive). Empty when not attributable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<MemberRef>,
    /// The registry the version data came from, omitted when not applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registry: Option<String>,
    /// The version being changed from (the current pin).
    pub from: String,
    /// The version being changed to (the planned target).
    pub to: String,
    /// The update kind of the change relative to the current pin.
    pub kind: UpdateKind,
    /// Whether this row's version or edge-binding change is present in the committed result —
    /// or, under `--dry-run`, would have been (the run resolves for real against a throwaway
    /// copy, so its rows carry the outcome the real run would produce).
    /// [`UpgradeMeta::lock_status`] is what distinguishes the two.
    pub applied: bool,
    /// Why a package version change was not applied.
    /// Edge outcomes carry their explanation in [`UpgradeEdgeInfo::detail`] instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<SkippedInfo>,
    /// The error that prevented the change, if one occurred.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Diagnostic>,
    /// The lock-edge block, present iff this row reports an edge *binding* move between coexisting
    /// versions rather than a package version change.
    /// [`from`](UpgradeItem::from)/[`to`](UpgradeItem::to) then carry the binding versions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edge: Option<UpgradeEdgeInfo>,
    /// Why [`to`](UpgradeItem::to) is security-relevant: the advisories adopting it resolves, and
    /// whether the security window is what let it be adopted this early (see [`SecurityInfo`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security: Option<SecurityInfo>,
    /// The too-fresh package this row's move made room for: the package's requirement on it
    /// excluded every older version that has matured, so `fix` moved the package to a version
    /// that admits one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub made_room_for: Option<String>,
}

/// The [`UpgradeRow::sort_rank`] of the applied rows: applied version changes, and the releases
/// a lock gained or lost.
const APPLIED_RANK: u8 = 4;

impl UpgradeItem {
    /// Ordering key for the report: errored/skipped changes first, planned rows next, applied
    /// rows after those, and edge-binding rows last (footnotes to the version changes above them).
    #[must_use]
    pub fn sort_rank(&self) -> u8 {
        if self.edge.is_some() {
            5
        } else if let Some(skip) = &self.skipped {
            if matches!(
                skip.reason,
                SkipReason::NeedsMajor
                    | SkipReason::DeclaredBoundHeld
                    | SkipReason::MaxMajorHeld
                    | SkipReason::DistTagHeld
                    | SkipReason::RustVersionHeld
            ) {
                2
            } else {
                1
            }
        } else if self.error.is_some() {
            0
        } else if self.applied {
            APPLIED_RANK
        } else {
            3
        }
    }
}

/// One row in an `upgrade` or `fix` report: a version change or edge outcome, or a release a lock
/// gained or lost that no version change reports.
///
/// In JSON, an addition and a removal carry the fields they share with a version change: the end
/// they lack and their `kind` are `null`, `applied` is always `true`, and `downgrade` always
/// `false`.
#[derive(Debug, Clone, PartialEq)]
pub enum UpgradeRow {
    /// A package version change and what became of it, or a lock-edge binding outcome.
    Change(Box<UpgradeItem>),
    /// A release the run added to a lock: JSON `from` is `null`.
    Added(LockEntry),
    /// A release the run removed from a lock: JSON `to` is `null`.
    Removed(LockEntry),
}

/// A release an [`UpgradeRow::Added`] or [`UpgradeRow::Removed`] row names.
///
/// The lock alone proves no version direction, update kind, declaring member or security verdict
/// of such a release, so the row carries none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockEntry {
    /// The package name (tool-native identifier).
    pub name: String,
    /// The tool whose lock it is, e.g. `"cargo"`, `"pnpm"`, or `"uv"`.
    pub tool: String,
    /// The project whose lock it is.
    pub project: String,
    /// A label of the release's source that holds no credential, path, commit or hash, omitted for
    /// a local or source-less release.
    /// Two releases can share a label, such as two indexes on one host.
    pub registry: Option<String>,
    /// The release's version.
    pub version: String,
}

impl UpgradeRow {
    /// The version change or edge outcome the row reports, or `None` for an addition or removal.
    #[must_use]
    pub fn change(&self) -> Option<&UpgradeItem> {
        match self {
            UpgradeRow::Change(item) => Some(item.as_ref()),
            UpgradeRow::Added(_) | UpgradeRow::Removed(_) => None,
        }
    }

    /// The package the row names.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            UpgradeRow::Change(item) => &item.name,
            UpgradeRow::Added(entry) | UpgradeRow::Removed(entry) => &entry.name,
        }
    }

    /// The project the row belongs to.
    #[must_use]
    pub fn project(&self) -> &str {
        match self {
            UpgradeRow::Change(item) => &item.project,
            UpgradeRow::Added(entry) | UpgradeRow::Removed(entry) => &entry.project,
        }
    }

    /// Whether the row's change is present in the committed result, or would be after a dry run;
    /// an addition or removal always is.
    #[must_use]
    pub fn applied(&self) -> bool {
        match self {
            UpgradeRow::Change(item) => item.applied,
            UpgradeRow::Added(_) | UpgradeRow::Removed(_) => true,
        }
    }

    /// Ordering key for the report ([`UpgradeItem::sort_rank`]), an addition or removal among
    /// the applied rows.
    #[must_use]
    pub fn sort_rank(&self) -> u8 {
        match self {
            UpgradeRow::Change(item) => item.sort_rank(),
            UpgradeRow::Added(_) | UpgradeRow::Removed(_) => APPLIED_RANK,
        }
    }
}

impl Serialize for UpgradeRow {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            UpgradeRow::Change(item) => item.serialize(serializer),
            UpgradeRow::Added(entry) => MembershipJson {
                from: None,
                to: Some(&entry.version),
                ..MembershipJson::of(entry)
            }
            .serialize(serializer),
            UpgradeRow::Removed(entry) => MembershipJson {
                from: Some(&entry.version),
                to: None,
                ..MembershipJson::of(entry)
            }
            .serialize(serializer),
        }
    }
}

/// The JSON of an addition or removal row.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MembershipJson<'a> {
    name: &'a str,
    tool: &'a str,
    project: &'a str,
    downgrade: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    registry: Option<&'a str>,
    from: Option<&'a str>,
    to: Option<&'a str>,
    kind: Option<UpdateKind>,
    applied: bool,
}

impl<'a> MembershipJson<'a> {
    /// The JSON of a row naming `entry`, both of its ends `null`.
    fn of(entry: &'a LockEntry) -> Self {
        MembershipJson {
            name: &entry.name,
            tool: &entry.tool,
            project: &entry.project,
            downgrade: false,
            registry: entry.registry.as_deref(),
            from: None,
            to: None,
            kind: None,
            applied: true,
        }
    }
}

/// The aggregate counts for an `upgrade` or `fix` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeSummary {
    /// The number of package version changes that were applied.
    /// Edge rows, additions and removals are counted separately.
    pub applied: usize,
    /// The number of releases the run added to a lock that no version change reports
    /// ([`UpgradeRow::Added`]).
    pub added: usize,
    /// The number of releases the run removed from a lock that no version change reports
    /// ([`UpgradeRow::Removed`]).
    pub removed: usize,
    /// The number of planned changes that were skipped.
    pub skipped: usize,
    /// The number of changes that errored.
    pub errors: usize,
    /// The number of lock-edge bindings a corrective edge policy wrote back (`restored` or
    /// `canonicalized` rows).
    /// Counted apart from [`applied`](UpgradeSummary::applied): an edge correction changes the lock
    /// without moving any package version.
    pub edges_corrected: usize,
    /// The number of resolver-produced lock-edge moves that remain in the committed result.
    pub edges_rebound: usize,
    /// The number of lock-edge corrections that were withheld (`held` rows).
    /// Under `--strict` a non-zero count fails the run — a requested correction could not be
    /// completed.
    pub edges_held: usize,
    /// The number of committed edge moves a corrective policy could not address safely.
    /// Under `--strict` a non-zero count fails the run.
    pub edges_unaddressable: usize,
}

/// The post-mutation build result reported in [`UpgradeMeta`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildInfo {
    /// Whether a build was requested (e.g. via `--build`).
    pub requested: bool,
    /// The build outcome: `Some(true)`/`Some(false)` once run, `None` if not run.
    pub ok: Option<bool>,
}

/// The flattened top-level `meta` for `upgrade` or `fix`: apply/lock/build outcomes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeMeta {
    /// Whether any reported package-version or lock-edge mutation is present in the committed
    /// result (a dry run reports what the real run would apply).
    pub applied: bool,
    /// Whether this was a `--dry-run`: the rows report what the real run would have done and
    /// nothing was mutated.
    ///
    /// Carried explicitly rather than inferred from an absent
    /// [`lock_status`](Self::lock_status), which a *real* run can also end with — see there.
    pub dry_run: bool,
    /// Re-lock status; `null` for `--dry-run` (which never mutates) — but also for a real run
    /// that ended before the final lock verification (for example a failed edge normalization
    /// terminated it after a batch had already committed), so `null` alone does not mean the
    /// lock is untouched.
    pub lock_status: Option<LockStatus>,
    /// The post-mutation build result.
    pub build: BuildInfo,
}

/// One step in an `explain` derivation: a config layer's contribution to the resolved window.
///
/// The steps form an ordered trace, lowest-precedence first; the last
/// [`applied`](ExplainStep::applied) step is the one that decided the effective
/// window (see [`EffectiveInfo`]).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExplainStep {
    /// The origin token of the config layer, such as `"default"` or `"repo:cooldown.toml"` (see
    /// [`Origin::token`](cooldown_core::Origin::token)).
    pub layer: String,
    /// The field within the layer that set the value, e.g. `"minAge"`.
    pub field: String,
    /// The selector (glob/rule key) that matched this dependency, if the step came from a rule.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    /// The minimum age in (fractional) days this step contributes, if it sets one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_age_days: Option<f64>,
    /// Whether this step won (contributed to the effective window) or was overridden.
    pub applied: bool,
    /// A human-readable note on what the step did or why it was/wasn't applied.
    pub note: String,
}

/// The resolved effective window in an `explain` report, after all layers are applied.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveInfo {
    /// The effective minimum age in (fractional) days.
    pub min_age_days: f64,
    /// Which layer decided the effective value, spelled like a window's
    /// [`source`](Window::source).
    pub decided_by: String,
}

/// One member's declaration of the explained package (see [`ExplainMeta::declarations`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExplainDeclaration {
    /// The declaring member.
    pub member: MemberRef,
    /// The declared range or specifier, verbatim, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<String>,
    /// The version the member's own lock entry resolves to, when the lock records it per member.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved: Option<String>,
    /// The manifest fields declaring the package at this range (`dependencies`, `peerDependencies`,
    /// …).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<String>,
    /// Whether the run's scope and exclude policy ignore this member's declaration: it is neither
    /// evaluated, moved, nor counted as workspace evidence.
    pub excluded: bool,
}

/// The flattened top-level `meta` for `explain`: the subject, its effective window, and the
/// decision the window feeds into.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExplainMeta {
    /// The project the explained dependency belongs to.
    pub project: String,
    /// The registry in effect for the dependency, omitted when not applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registry: Option<String>,
    /// The resolved effective window.
    pub effective: EffectiveInfo,
    /// The workspace members declaring the dependency that the run's scope and exclude policy
    /// ignore (`exclude-folders`/`exclude-packages`, a `-C` selection): their declarations are
    /// neither evaluated, moved, nor counted as workspace evidence.
    /// Omitted when empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub excluded_members: Vec<MemberRef>,
    /// The rows `outdated` produces for the package in this project — one per resolved version —
    /// with the status, the adoptable target, the blocker and the reason when blocked, the held
    /// reason, and the declaring members: the decision the window feeds into, from the same
    /// evaluation and upgrade-policy verification `outdated` runs. Omitted when the project does
    /// not resolve the package.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub verdicts: Vec<OutdatedItem>,
    /// Every member's declaration of the package, excluded members included and marked. Omitted
    /// when the adapter records no per-member declarations.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub declarations: Vec<ExplainDeclaration>,
}

/// The `summary` for `explain`. The command has no aggregate counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExplainSummary {}

/// One row in a `config` report: the resolved default policy for one project.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigItem {
    /// The project root relative to the repo root.
    pub project: String,
    /// The tool the project belongs to.
    pub tool: String,
    /// The resolved default cooldown window in fractional days.
    pub effective_default_min_age_days: f64,
    /// Which layer decided the resolved default window, spelled like a window's
    /// [`source`](Window::source).
    pub source: String,
    /// Whether `strict-native` is enabled for this project's policy stack.
    pub strict_native: bool,
    /// The origin tokens of the project policy layers, lowest authority first (see
    /// [`Origin::token`](cooldown_core::Origin::token)).
    pub layers: Vec<String>,
    /// The resolved `[advisories]` policy and this tool's feed coverage.
    pub advisories: AdvisoryConfigInfo,
    /// The `[tool.cargo] generated-members` declaration resolved for this project and the
    /// config file that made it, reported only for a tool that honors the declaration (so an
    /// audit sees that scope was narrowed, and by which file). Absent for other tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generated_members: Option<GeneratedMembersInfo>,
}

/// The generated-members declaration of one project, as `config` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeneratedMembersInfo {
    /// The declared member package names; empty when none is declared.
    pub names: Vec<String>,
    /// The origin token of the config layer that made the declaration (`repo:<path>`,
    /// `config:<path>`, `global`; see [`Origin::token`](cooldown_core::Origin::token)), or `None`
    /// when no config file declares the key at all — the default, under which every member is
    /// authored and a member that looks generated earns a hint.
    pub origin: Option<String>,
}

/// The resolved `[advisories]` policy for one project, plus its tool's database mapping.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdvisoryConfigInfo {
    /// Whether the feed is consulted at all.
    pub enabled: bool,
    /// The selected feed: `osv`, `github`, or `none`.
    pub source: AdvisorySourceKind,
    /// `flag` (annotate only) or `shorten` (also apply the security window).
    pub mode: AdvisoryMode,
    /// The security window in fractional days (meaningful under `shorten`).
    pub min_age_days: f64,
    /// The minimum normalized severity that earns the security window.
    pub severity: AdvisorySeverity,
    /// The advisory-database ecosystem covering this tool (`crates.io`, `PyPI`, …), or `None`
    /// when its package graph has no safe single project-wide mapping.
    pub ecosystem: Option<String>,
}

/// The aggregate counts for a `config` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigSummary {
    /// The number of projects included in the resolved config report.
    pub projects: usize,
}

/// The flattened top-level `meta` for `config`. The command has no extra top-level fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigMeta {}

/// One acknowledged baseline entry written by `cooldown baseline`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineItem {
    /// The tool token.
    pub tool: String,
    /// The project path relative to the repo root.
    pub project: String,
    /// The package name.
    pub package: String,
    /// The acknowledged version.
    pub version: String,
    /// The registry the package resolves to, omitted when not applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registry: Option<String>,
}

/// The aggregate counts for a `baseline` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineSummary {
    /// The number of acknowledged entries after the write.
    pub acknowledged: usize,
    /// The number of stale entries pruned by this run.
    pub pruned: usize,
}

/// The flattened top-level `meta` for `baseline`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineMeta {
    /// The path of the baseline file to write, relative to the repository root.
    pub path: String,
    /// Whether the command computed the would-be baseline without writing it.
    pub dry_run: bool,
}

/// The flattened top-level `meta` for `recover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecoveryMeta {}

/// Per-status counts for a recovery-only report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoverySummary {
    /// Projects whose interrupted state was settled as accepted, restored, or cleanup-only.
    pub recovered: usize,
    /// Projects without interrupted state.
    pub unchanged: usize,
    /// Projects that could not be safely recovered.
    pub errors: usize,
}

/// One project result in a recovery-only report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryItem {
    /// The package manager token.
    pub tool: String,
    /// The project path relative to the repository root.
    pub project: String,
    /// The recovery outcome.
    pub status: RecoveryStatus,
}

macro_rules! recovery_statuses {
    ($( $(#[$attr:meta])* $variant:ident = $wire:literal, )+) => {
        /// The status of one recovery target.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
        pub enum RecoveryStatus {
            $( $(#[$attr])* #[serde(rename = $wire)] $variant, )+
        }

        impl RecoveryStatus {
            /// Every variant, in declaration order.
            pub const ALL: &'static [RecoveryStatus] = &[ $( RecoveryStatus::$variant, )+ ];

            /// Returns the serialized wire token for this status.
            #[must_use]
            pub const fn wire_value(self) -> &'static str {
                match self {
                    $( RecoveryStatus::$variant => $wire, )+
                }
            }
        }
    };
}

recovery_statuses! {
    /// A completely published accepted candidate was retained.
    Accepted = "accepted",
    /// A partial or speculative mutation was restored to its preimage.
    Restored = "restored",
    /// Only recovery artifacts remained and were consumed.
    CleanupOnly = "cleanup_only",
    /// No interrupted state was present.
    Unchanged = "unchanged",
    /// Recovery could not safely complete.
    Error = "error",
}
