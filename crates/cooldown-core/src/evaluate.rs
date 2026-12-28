//! The cooldown decision — the single source of truth for every tool.
//!
//! [`evaluate`] drives `outdated`/`upgrade` over a candidate set; [`check_pin`] is the gate over
//! the currently-locked release. Both are pure: no concrete I/O, no clock (the `now` boundary is
//! passed in), and no version parsing (the tool hands back classified releases). "Unknown age
//! is never mature" is enforced here, once.

use crate::advisory::{
    Advisory, AdvisoryContext, AdvisoryMode, SecurityRelevance, apply_security_window,
};
use crate::model::{
    Candidate, Dependency, HeldReason, MajorKey, PinVerdict, Release, ReleaseOrder, ReleaseQuality,
    Status, ToolId, UpdateKind, Verdict, Version,
};
use crate::policy::{
    MaxMajorPick, PolicyLayer, ResolveKind, ResolveQuery, ResolvedWindow, resolve,
    resolve_max_major,
};
use camino::Utf8Path;
use jiff::Timestamp;

/// The context the core needs to build resolution queries and apply the candidate filter.
///
/// Threaded into both [`evaluate`] and [`check_pin`], it carries the per-invocation knobs that are
/// not properties of the [`Dependency`] itself: the tool, project, major scope, and whether an
/// upgrade may rewrite explicit declared bounds. It is `Copy`, so it is cheap to pass by value or
/// reference.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct ResolveContext<'a> {
    /// The tool being evaluated, used to build the [`ResolveQuery`]
    /// for each candidate.
    pub tool: ToolId,
    /// The project root the policy cascade resolves against (matches `project=` selectors).
    pub project: &'a Utf8Path,
    /// `--major`: allow cross-major jumps as candidates (default: within the current major).
    pub allow_major: bool,
    /// Whether explicit manifest upper bounds constrain candidates.
    ///
    /// This is `false` only for `upgrade --rewrite` with a writer that
    /// [widens declared bounds](crate::ToolWrite::widens_declared_bounds), whose contract
    /// explicitly permits rewriting and crossing such a bound.
    pub honor_declared_bounds: bool,
    /// Whether the registry's `latest` dist-tag caps candidates
    /// ([`Release::beyond_latest_tag`]).
    ///
    /// The cap applies only while the current pin sits at or below the tag. A pin already beyond
    /// it (a project deliberately riding a `next` line) deactivates the ceiling *entirely* — not
    /// merely raising it to the pin — so such a project never sees downgrade pressure or a silent
    /// "up to date", and even releases above its own line stay adoptable: once the project has
    /// knowingly passed the tag, the tag carries no guidance about where it should stop. This is
    /// `false` only when the user opts out (`respect-dist-tags = false` /
    /// `--no-respect-dist-tags`), electing to adopt releases above the registry's current `latest`
    /// tag.
    pub honor_latest_tag: bool,
}

/// Which package ceiling hid an otherwise adoptable release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CeilingReason {
    /// An explicit upper comparator in the declared manifest requirement.
    DeclaredBound,
    /// A package-scoped configured `max-major`.
    MaxMajor,
    /// The registry's `latest` dist-tag currently sits below the release — it is not what a plain
    /// install would resolve to today.
    DistTag,
    /// The release needs a newer Rust than the project builds with ([`Release::needs_rust`]).
    RustVersion,
}

/// A matured release that normal evaluation excludes because of a package ceiling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CeilingHold {
    /// The ceiling responsible for the hold.
    pub reason: CeilingReason,
    /// The newest matured release that would be adopted without package ceilings.
    pub target: Version,
    /// The target's update kind relative to the current release.
    pub update_kind: UpdateKind,
    /// Why the held target is security-relevant, when it is (see [`Candidate::security`]).
    ///
    /// Carried so a hold's report row keeps the same provenance an adoptable row would: a
    /// security fix matured only under the shortened window is precisely the target a ceiling
    /// hold must not report as a routine skip.
    pub security: Option<crate::advisory::SecurityRelevance>,
}

use crate::trace::CandidateFilters as CeilingFilters;

impl CeilingFilters {
    fn standard(ctx: &ResolveContext<'_>) -> Self {
        Self {
            declared_bound: ctx.honor_declared_bounds,
            max_major: true,
            latest_tag: ctx.honor_latest_tag,
            rust_version: true,
        }
    }

    const fn unbounded() -> Self {
        Self {
            declared_bound: false,
            max_major: false,
            latest_tag: false,
            rust_version: false,
        }
    }
}

fn query<'a>(
    dep: &'a Dependency,
    ctx: &'a ResolveContext<'a>,
    kind: ResolveKind,
) -> ResolveQuery<'a> {
    ResolveQuery {
        tool: ctx.tool,
        package: &dep.package.name,
        registry: dep.package.registry.as_deref(),
        project: ctx.project,
        kind,
    }
}

/// Whether a release is visible as of `now`: a release dated **after** the evaluation instant does
/// not exist yet from the run's point of view, so it is neither a candidate nor the `latest`. Under
/// the real system clock no release is ever future-dated, so this is a no-op there; it only bites
/// when a fixed [`Clock`](crate::Clock) is injected to evaluate the registry "as of" an earlier
/// instant, keeping [`evaluate`]'s candidate and `latest` set honest — no versions from the future,
/// hence no negative candidate ages. ([`check_pin`] judges the already-locked pin directly, not a
/// candidate set, so it does not consult this.) A release with an unknown publish time is always
/// visible — it is judged [`UnknownAge`](Status::UnknownAge).
fn visible_at(r: &Release, now: Timestamp) -> bool {
    r.published_at.is_none_or(|published| published <= now)
}

/// Whether a candidate's quality makes it eligible: prereleases are excluded unless the current
/// pin is itself a prerelease; pseudo-versions (commit pins) are never normal upgrade targets.
fn quality_eligible(r: &Release, current_quality: ReleaseQuality) -> bool {
    match r.quality {
        ReleaseQuality::Stable | ReleaseQuality::Incompatible => true,
        ReleaseQuality::Prerelease => current_quality == ReleaseQuality::Prerelease,
        ReleaseQuality::Pseudo => false,
    }
}

/// Whether a candidate's major makes it eligible: cross-major jumps are admitted only under
/// `--major` (`allow_major`); otherwise a candidate must stay within the current pin's major.
///
/// "Within the current major" requires both that the candidate shares the current pin's
/// [`MajorKey`] *and* that it is not a semver-major jump ([`UpdateKind::Major`]). The `MajorKey`
/// alone is insufficient for Go's `+incompatible` versions: they keep the base module path (so they
/// share the empty `MajorKey`) yet bump the semver major (`v0.36.1` → `v11.0.0+incompatible`).
/// `kind_from_current` is the semver-accurate guard, so `--no-major`/`--minor` never plans a major.
fn major_eligible(r: &Release, current_major: &MajorKey, allow_major: bool) -> bool {
    allow_major || (r.major == *current_major && r.kind_from_current != Some(UpdateKind::Major))
}

/// The release order of the dependency's graph ceiling — the version a requirer pins it to with `==`
/// (its [`graph_ceiling`](Dependency::graph_ceiling)) — when that version is among `releases`.
/// [`evaluate`] excludes candidates ordered above it; `None` means no ceiling (or the ceiling version
/// is not present here), so candidates are uncapped. The upgrade-direction mirror of `graph_floor`.
fn graph_ceiling_order<'a>(dep: &Dependency, releases: &'a [Release]) -> Option<&'a ReleaseOrder> {
    let ceiling = dep.graph_ceiling.as_ref()?;
    releases
        .iter()
        .find(|r| r.version == *ceiling)
        .map(|r| &r.order)
}

fn within_max_major(release: &Release, max_major: Option<&MaxMajorPick>) -> bool {
    max_major.is_none_or(|pick| {
        release
            .major_number
            .is_some_and(|major| major <= pick.limit)
    })
}

fn active_max_major(
    current: &Release,
    dep: &Dependency,
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
    enabled: bool,
) -> Option<MaxMajorPick> {
    enabled
        .then(|| resolve_max_major(layers, &query(dep, ctx, ResolveKind::CurrentPin)))
        .flatten()
        .filter(|pick| current.major_number.is_none_or(|major| major <= pick.limit))
}

fn empty_candidate_held_reason(
    dep: &Dependency,
    eligible: &[&Release],
    current_order: &ReleaseOrder,
    ceiling_order: Option<&ReleaseOrder>,
    max_major: Option<&MaxMajorPick>,
    latest_tagged: Option<&Release>,
    filters: CeilingFilters,
) -> Option<HeldReason> {
    let newer = eligible
        .iter()
        .copied()
        .filter(|release| release.order > *current_order);
    if dep.pinned && newer.clone().next().is_some() {
        return Some(HeldReason::ExactPin);
    }
    let graph_blocks =
        ceiling_order.is_some_and(|ceiling| newer.clone().any(|r| r.order > *ceiling));
    let declaration_blocks = filters.declared_bound
        && dep.declared_bound.is_some()
        && newer.clone().any(|release| release.beyond_declared_bound);
    let max_major_blocks = max_major.is_some_and(|pick| {
        newer
            .clone()
            .any(|release| !within_max_major(release, Some(pick)))
    });
    let dist_tag_blocks =
        latest_tagged.is_some() && newer.clone().any(|release| release.beyond_latest_tag);
    let rust_needed = newer
        .rev()
        .find_map(|release| release.needs_rust.clone())
        .filter(|_| filters.rust_version);

    // The dist-tag comes after the ceilings the user can act on, since the registry owns the tag, so
    // a coincident manifest bound or configured max-major names the hold.
    if graph_blocks {
        Some(HeldReason::GraphCeiling)
    } else if declaration_blocks {
        dep.declared_bound
            .as_ref()
            .map(|bound| HeldReason::DeclaredBound(bound.clone()))
    } else if max_major_blocks {
        max_major.map(|pick| HeldReason::MaxMajor(pick.limit))
    } else if dist_tag_blocks {
        latest_tagged.map(|tagged| HeldReason::DistTag(tagged.version.to_string()))
    } else {
        rust_needed.map(HeldReason::RustVersion)
    }
}

/// The release the registry's `latest` dist-tag names, recovered from the per-release markers:
/// every release ordered above the tag carries [`Release::beyond_latest_tag`], so the tagged
/// release is the greatest unflagged one. `None` when no release is flagged — no dist-tag data, or
/// the tag already sits at the newest release — in which case there is nothing to cap.
fn latest_tagged_release(releases: &[Release]) -> Option<&Release> {
    if !releases.iter().any(|release| release.beyond_latest_tag) {
        return None;
    }
    releases
        .iter()
        .filter(|release| !release.beyond_latest_tag)
        .max_by(|a, b| a.order.cmp(&b.order))
}

fn commit_pin_verdict(dep: &Dependency, releases: &[Release], now: Timestamp) -> Option<Verdict> {
    if dep.current_quality != ReleaseQuality::Pseudo {
        return None;
    }
    let latest = releases
        .iter()
        .filter(|r| r.quality.is_stable_like() && !r.yanked && visible_at(r, now))
        .max_by(|a, b| a.order.cmp(&b.order))
        .map(|r| r.version.clone());
    Some(Verdict {
        status: Status::Held,
        adoptable_target: None,
        latest,
        candidates: Vec::new(),
        held_reason: Some(HeldReason::CommitPin),
    })
}

/// The advisories adopting `candidate` would resolve: each non-withdrawn advisory that affects
/// the current pin and that the candidate escapes.
///
/// For an [`unorderable`](Advisory::unorderable) advisory, "outside the surviving ranges" is
/// not proof (the candidate could sit inside a *dropped* range), so the candidate must
/// additionally be one of its exact fix versions.
/// Positive evidence only; an uncertain advisory never flags.
fn advisories_fixed_by_candidate<'a>(
    advisories: &'a [Advisory],
    current: &Release,
    candidate: &Release,
) -> Vec<&'a Advisory> {
    advisories
        .iter()
        .filter(|advisory| {
            !advisory.withdrawn
                && advisory.affects(&current.version, Some(&current.order))
                && !advisory.affects(&candidate.version, Some(&candidate.order))
                && (!advisory.unorderable || advisory.fixed_by(&candidate.version))
        })
        .collect()
}

/// The advisories a rollback from `current` to `target` would re-enter: each non-withdrawn
/// advisory the current pin escapes and the older target does not.
///
/// The mirror of `advisories_fixed_by_candidate`, for the direction `fix` moves.
/// `fix` exists to make `check` pass and is not a vulnerability gate, so this changes no verdict
/// — but rolling a pin back *into* a known-affected version is the one thing a user would want
/// said out loud, so callers report it.
///
/// Positive evidence only, on both sides of the move: for an
/// [`unorderable`](Advisory::unorderable) advisory, "the current pin is outside the surviving
/// ranges" is not proof it escaped (it could sit inside a *dropped* range, in which case there
/// is no fix to keep), so the current pin must additionally be one of the exact fix versions.
#[must_use]
pub fn advisories_reintroduced_by<'a>(
    advisories: &'a [Advisory],
    current: &Release,
    target: &Release,
) -> Vec<&'a Advisory> {
    advisories
        .iter()
        .filter(|advisory| {
            !advisory.withdrawn
                && advisory.affects(&target.version, Some(&target.order))
                && !advisory.affects(&current.version, Some(&current.order))
                && (!advisory.unorderable || advisory.fixed_by(&current.version))
        })
        .collect()
}

/// Fold a set of advisory matches into the row's [`SecurityRelevance`], shortening `window` to
/// the security window when the policy's shorten mode applies.
///
/// Returns `None` (window untouched) when `fixed` is empty — the row is not security-relevant.
///
/// `fixed` (every advisory the row's version resolves — annotation evidence) and
/// `shorten_evidence` (the subset whose evidence is an *exact fix-version match*) are split on
/// purpose: the pin-side gate re-certifies an adopted version from the locked release alone,
/// where exact fix membership is the only decidable test — so only that evidence may earn the
/// security window, or the planner would fast-track a range-escape candidate the residual gate
/// then rolls back.
/// Both entry points exclude withdrawn advisories, so the severity threshold is the only
/// shorten eligibility left to test here.
/// `applied` reports whether the security window actually replaced the ordinary one (it never
/// *extends* — see [`apply_security_window`]).
fn security_relevance(
    fixed: &[&Advisory],
    shorten_evidence: &[&Advisory],
    advisory: &AdvisoryContext<'_>,
    window: &mut ResolvedWindow,
    now: Timestamp,
) -> Option<SecurityRelevance> {
    let severity = fixed
        .iter()
        .map(|advisory| advisory.severity)
        .max()
        .unwrap_or(crate::advisory::AdvisorySeverity::Unknown);
    let source = fixed.first().map(|advisory| advisory.source)?;
    let mut applied = false;
    if advisory.policy.mode == AdvisoryMode::Shorten {
        let eligible = shorten_evidence
            .iter()
            .filter(|advisory_ref| advisory_ref.severity >= advisory.policy.severity)
            .max_by_key(|advisory_ref| advisory_ref.severity);
        if let Some(shortened) = eligible.and_then(|advisory_ref| {
            apply_security_window(window, advisory.policy, &advisory_ref.id, now)
        }) {
            *window = shortened;
            applied = true;
        }
    }
    Some(SecurityRelevance {
        fixes: fixed.iter().map(|advisory| advisory.id.clone()).collect(),
        severity,
        source,
        applied,
    })
}

/// Classify one newer release as a [`Candidate`]: resolve its per-kind cooldown window and
/// judge its publish instant against that window's cutoff at `now` ([`Exempt`](Status::Exempt)
/// when an `allow` rule waives it, [`UnknownAge`](Status::UnknownAge) when undated).
///
/// `None` for an unclassifiable jump (no `kind_from_current`) — the adapter classifies every
/// real upgrade, so this only skips.
///
/// With an advisory context, a candidate that fixes an advisory affecting the current pin
/// carries [`Candidate::security`], and under the shorten mode is judged against the security
/// window.
fn classify_candidate(
    r: &Release,
    current: &Release,
    dep: &Dependency,
    advisory: Option<&AdvisoryContext<'_>>,
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
    now: Timestamp,
) -> Option<Candidate> {
    let kind = r.kind_from_current?;
    let mut window = resolve(layers, &query(dep, ctx, ResolveKind::Candidate(kind)), now).window;
    let security = advisory.and_then(|advisory| {
        let fixed = advisories_fixed_by_candidate(advisory.advisories, current, r);
        if fixed.is_empty() {
            return None;
        }
        // Only an exact fix version may earn the security window: the residual gate
        // re-certifies the adopted pin from the locked release alone (see
        // [`check_pin_advised`]), where a range escape is undecidable — fast-tracking one here
        // would adopt a version the gate then rolls back.
        // A range-escape candidate still annotates.
        let exact_fixes: Vec<&Advisory> = fixed
            .iter()
            .copied()
            .filter(|advisory| advisory.fixed_by(&r.version))
            .collect();
        security_relevance(&fixed, &exact_fixes, advisory, &mut window, now)
    });
    let status = if window.exempt {
        Status::Exempt
    } else {
        match r.published_at {
            None => Status::UnknownAge,
            Some(p) if p <= window.cutoff(now) => Status::Adoptable,
            Some(_) => Status::InCooldown,
        }
    };
    Some(Candidate {
        version: r.version.clone(),
        kind,
        window,
        status,
        published_at: r.published_at,
        security,
    })
}

/// Evaluates a dependency against its classified releases, producing a per-candidate [`Verdict`].
///
/// This is the engine behind the `outdated` and `upgrade` commands. Given the currently-locked
/// [`Dependency`], the full set of classified [`Release`]s for that package, the resolved policy
/// `layers`, the [`ResolveContext`], and the `now` boundary, it decides for every newer eligible
/// release whether adoption may proceed and aggregates a headline [`Status`].
///
/// # Decision
///
/// Releases are first filtered to the *eligible* set — those adoption could target: stable-like
/// quality (with the prerelease rule from [`ReleaseQuality`], honouring the current pin), within
/// the current major unless [`ResolveContext::allow_major`] is set, and not yanked. Each eligible
/// release newer than the current pin becomes a [`Candidate`]: its per-kind cooldown window is
/// [`resolve`]d, and its publish instant is judged against that window's
/// [`cutoff`](crate::ResolvedWindow::cutoff) at `now`:
///
/// - [`Status::Exempt`] — an `allow` rule waives the window.
/// - [`Status::UnknownAge`] — no publish time is known; *never* treated as mature (the core's
///   one conservative rule, enforced here).
/// - [`Status::Adoptable`] — published at or before the cutoff, i.e. matured past its window.
/// - [`Status::InCooldown`] — published after the cutoff, still too fresh.
///
/// # Returned verdict
///
/// The [`Verdict`] carries the per-candidate breakdown plus three rollups: `candidates` (ascending
/// by release order), `latest` (the newest eligible version, for context), and `adoptable_target`
/// (the newest candidate that is [`Adoptable`](Status::Adoptable) or [`Exempt`](Status::Exempt), or
/// `None`). The headline `status` is [`Status::Adoptable`] whenever any candidate has matured;
/// otherwise it is the newest candidate's status, or [`Status::UpToDate`] when no newer candidate
/// exists — except when the only newer releases lie above the dependency's
/// [`graph_ceiling`](Dependency::graph_ceiling), an explicit declared upper bound, a configured
/// `max-major`, the registry's `latest` dist-tag ([`Release::beyond_latest_tag`]), or the
/// project's Rust version ([`Release::needs_rust`]), which yields
/// [`Status::Held`] with `latest` still surfacing the newest version. Two
/// further cases override the rollup: exact manifest pins are [`Status::Held`] when there is a
/// candidate to review, and a commit pin (pseudo-version) has no tagged version to compare and
/// yields [`Status::Held`]. If the current pin is absent from `releases` the result is
/// [`Status::UnknownAge`], as it is for a package whose registry cooldown does not read.
///
/// # Examples
///
/// ```
/// use camino::Utf8Path;
/// use cooldown_core::{
///     ByKind, Dependency, ToolId, MajorKey, Origin, PackageId, PolicyLayer, Release,
///     ReleaseOrder, ReleaseQuality, ResolveContext, Rule, Selector, Status, UpdateKind, Version,
///     WindowSpec, evaluate,
/// };
/// use jiff::{SignedDuration, Timestamp};
///
/// // A package locked at 1.0.0 with a fresh 1.0.1 patch released "now".
/// let dep = Dependency {
///     package: PackageId::new(ToolId("cargo"), "widget", None),
///     advisory_identity: Some("widget".to_string()),
///     current: Version::new("1.0.0"),
///     current_quality: ReleaseQuality::Stable,
///     direct: true,
///     artifacts: Vec::new(),
///     graph_floor: None,
///     graph_ceiling: None,
///     declared_bound: None,
///     members: Vec::new(),
///     pinned: false,
///     hold_edges: Vec::new(),
/// };
/// let now: Timestamp = "2026-01-08T00:00:00Z".parse()?;
/// let mature: Timestamp = "2026-01-01T00:00:00Z".parse()?;
/// let releases = vec![
///     Release {
///         version: Version::new("1.0.0"),
///         order: ReleaseOrder(vec![0]),
///         major: MajorKey("1".into()),
///         major_number: Some(1),
///         kind_from_current: None,
///         beyond_declared_bound: false,
///         beyond_latest_tag: false,
///         needs_rust: None,
///         published_at: Some(mature),
///         yanked: false,
///         quality: ReleaseQuality::Stable,
///     },
///     Release {
///         version: Version::new("1.0.1"),
///         order: ReleaseOrder(vec![1]),
///         major: MajorKey("1".into()),
///         major_number: Some(1),
///         kind_from_current: Some(UpdateKind::Patch),
///         beyond_declared_bound: false,
///         beyond_latest_tag: false,
///         needs_rust: None,
///         published_at: Some(now), // published right now → still cooling
///         yanked: false,
///         quality: ReleaseQuality::Stable,
///     },
/// ];
///
/// // A single 7-day `min-age` policy.
/// let mut layer = PolicyLayer::new(Origin::Default);
/// let mut rule = Rule::new(Selector::Default);
/// rule.window = ByKind::scalar(WindowSpec::MinAge(SignedDuration::from_hours(24 * 7)));
/// layer.rules.push(rule);
///
/// let ctx = ResolveContext {
///     tool: ToolId("cargo"),
///     project: Utf8Path::new("/repo"),
///     allow_major: false,
///     honor_declared_bounds: true,
///     honor_latest_tag: true,
/// };
/// let verdict = evaluate(&dep, &releases, &[layer], &ctx, now);
///
/// assert_eq!(verdict.status, Status::InCooldown);
/// assert_eq!(verdict.latest, Some(Version::new("1.0.1")));
/// assert!(verdict.adoptable_target.is_none()); // 1.0.1 is still too fresh
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[must_use]
pub fn evaluate(
    dep: &Dependency,
    releases: &[Release],
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
    now: Timestamp,
) -> Verdict {
    evaluate_advised(dep, releases, None, layers, ctx, now)
}

/// The newest release `dep` could move to under `allow_major`, cooled down or not: the
/// [`Verdict::latest`] that [`evaluate`] reports for a tagged current version.
///
/// It is `None` when `releases` lacks the current version.
#[must_use]
pub fn newest_eligible(
    dep: &Dependency,
    releases: &[Release],
    allow_major: bool,
    now: Timestamp,
) -> Option<Version> {
    let current = releases
        .iter()
        .find(|release| release.version == dep.current)?;
    releases
        .iter()
        .filter(|release| {
            eligibility_rejection(release, dep, &current.major, allow_major, now).is_none()
        })
        .max_by(|a, b| a.order.cmp(&b.order))
        .map(|release| release.version.clone())
}

/// [`evaluate`] with an advisory feed: candidates that fix an advisory affecting the current
/// pin carry [`Candidate::security`], and under [`AdvisoryMode::Shorten`] are judged against
/// the security window instead of the ordinary one.
///
/// With `advisory` absent (or an empty advisory slice) this is exactly [`evaluate`] — the feed
/// is additive by construction, which is the invariant the conformance suite pins.
/// `upgrade` plans through the same call, so a shortened window adopts a security fix earlier
/// with no separate "security upgrade" mode.
#[must_use]
pub fn evaluate_advised(
    dep: &Dependency,
    releases: &[Release],
    advisory: Option<&AdvisoryContext<'_>>,
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
    now: Timestamp,
) -> Verdict {
    evaluate_with_filters(
        dep,
        releases,
        advisory,
        layers,
        ctx,
        now,
        CeilingFilters::standard(ctx),
    )
}

fn evaluate_with_filters(
    dep: &Dependency,
    releases: &[Release],
    advisory: Option<&AdvisoryContext<'_>>,
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
    now: Timestamp,
    filters: CeilingFilters,
) -> Verdict {
    let Evaluated { verdict, filtered } =
        evaluate_filtered(dep, releases, advisory, layers, ctx, now, filters);
    crate::trace::evaluation(&crate::trace::EvaluationRecord {
        project: ctx.project.as_str(),
        dependency: dep,
        releases,
        filtered: &filtered,
        context: ctx,
        evaluation_at: now,
        decision: crate::trace::Decision::Upgrade(&verdict),
        filters: Some(filters),
    });
    verdict
}

/// An upgrade verdict and the releases its candidate filters rejected.
struct Evaluated<'r> {
    verdict: Verdict,
    /// Every rejection, collected only while a recorder listens.
    filtered: Vec<crate::trace::FilteredRelease<'r>>,
}

impl From<Verdict> for Evaluated<'_> {
    fn from(verdict: Verdict) -> Self {
        Self {
            verdict,
            filtered: Vec::new(),
        }
    }
}

/// The candidate filter rejections of one evaluation of `dependency`, as its trace records them.
struct FilterLog<'r, 'e> {
    dependency: &'e Dependency,
    project: &'e str,
    detail: Option<crate::trace::Detail>,
    filtered: Vec<crate::trace::FilteredRelease<'r>>,
}

impl<'r, 'e> FilterLog<'r, 'e> {
    fn new(dependency: &'e Dependency, ctx: &'e ResolveContext<'_>) -> Self {
        Self {
            dependency,
            project: ctx.project.as_str(),
            detail: crate::trace::Detail::current(),
            filtered: Vec::new(),
        }
    }

    /// `verdict` with the rejections recorded on the way to it.
    fn evaluated(self, verdict: Verdict) -> Evaluated<'r> {
        Evaluated {
            verdict,
            filtered: self.filtered,
        }
    }

    /// Whether `release` passes the filter that yielded `reason`, recording a rejection.
    fn passes(
        &mut self,
        release: &'r Release,
        reason: Option<crate::trace::ReleaseFilter>,
    ) -> bool {
        let Some(reason) = reason else {
            return true;
        };
        if self.detail.is_some() {
            self.filtered.push(crate::trace::FilteredRelease {
                version: &release.version,
                reason,
            });
        }
        if self.detail == Some(crate::trace::Detail::Full) {
            crate::trace::Event::ReleaseFiltered {
                project: self.project,
                dependency: self.dependency,
                release,
                reason,
            }
            .emit();
        }
        false
    }
}

fn eligibility_rejection(
    release: &Release,
    dep: &Dependency,
    current_major: &MajorKey,
    allow_major: bool,
    now: Timestamp,
) -> Option<crate::trace::ReleaseFilter> {
    use crate::trace::ReleaseFilter;
    if !quality_eligible(release, dep.current_quality) {
        Some(ReleaseFilter::Quality)
    } else if !major_eligible(release, current_major, allow_major) {
        Some(ReleaseFilter::Major)
    } else if release.yanked {
        Some(ReleaseFilter::Yanked)
    } else if release.version != dep.current && !visible_at(release, now) {
        Some(ReleaseFilter::NotPublished)
    } else {
        None
    }
}

impl CeilingFilters {
    fn rejection(
        self,
        release: &Release,
        dep: &Dependency,
        max_major: Option<&MaxMajorPick>,
        latest_tagged: bool,
    ) -> Option<crate::trace::ReleaseFilter> {
        use crate::trace::ReleaseFilter;
        if !within_max_major(release, max_major) {
            Some(ReleaseFilter::MaxMajor)
        } else if self.declared_bound
            && dep.declared_bound.is_some()
            && release.beyond_declared_bound
        {
            Some(ReleaseFilter::DeclaredBound)
        } else if latest_tagged && release.beyond_latest_tag {
            Some(ReleaseFilter::DistTag)
        } else if self.rust_version && release.needs_rust.is_some() {
            Some(ReleaseFilter::RustVersion)
        } else {
            None
        }
    }
}

fn evaluate_filtered<'r>(
    dep: &Dependency,
    releases: &'r [Release],
    advisory: Option<&AdvisoryContext<'_>>,
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
    now: Timestamp,
    filters: CeilingFilters,
) -> Evaluated<'r> {
    debug_assert!(
        releases.is_sorted_by(|a, b| a.order <= b.order),
        "releases must be sorted ascending by ReleaseOrder"
    );

    // A commit pin (pseudo-version) has no tagged version to compare against, so it short-circuits to
    // Held with just the newest stable release as `latest` for context. An exact pin (`==`/`=`) is
    // also Held, but it *is* a tagged version, so it flows through normal candidate evaluation below.
    // That way its `adoptable_target` still reports the newest matured version, i.e. exactly which
    // version could be manually pinned to.
    if let Some(verdict) = commit_pin_verdict(dep, releases, now) {
        return Evaluated::from(verdict);
    }

    let Some(current) = releases.iter().find(|r| r.version == dep.current) else {
        // Without the current pin's order no release can be told newer or older, so nothing is a
        // candidate, and the pin is as unknown here as it is to `check`.
        return Evaluated::from(Verdict {
            status: Status::UnknownAge,
            adoptable_target: None,
            latest: Some(dep.current.clone()),
            candidates: Vec::new(),
            held_reason: None,
        });
    };
    // A requirer may pin this dependency exactly (`==`), capping it below newer releases; candidates
    // ordered above that ceiling are excluded (the upgrade-direction mirror of `graph_floor`). A
    // ceiling below the current version is not a real upper bound — the graph resolved past it — so
    // it is ignored, leaving a legal upgrade free rather than wrongly holding the dependency.
    let ceiling_order = graph_ceiling_order(dep, releases).filter(|order| **order >= current.order);
    let max_major = active_max_major(current, dep, layers, ctx, filters.max_major);
    // The dist-tag cap applies only while the current pin sits at or below the tag: a pin already
    // beyond it (a project deliberately riding a `next` line) deactivates the ceiling entirely, so
    // that project keeps seeing newer releases instead of a downgrade-or-silence dead end — once
    // the project has knowingly passed the tag, the tag carries no guidance about where to stop.
    let latest_tagged = if filters.latest_tag && !current.beyond_latest_tag {
        latest_tagged_release(releases)
    } else {
        None
    };

    // Eligible = the releases adoption could target (quality + major filter + not yanked, and not
    // dated after `now`), current included, so `latest` is well-defined even when up to date.
    let mut log = FilterLog::new(dep, ctx);
    let eligible: Vec<&Release> = releases
        .iter()
        .filter(|release| {
            log.passes(
                release,
                eligibility_rejection(release, dep, &current.major, ctx.allow_major, now),
            )
        })
        .collect();

    let latest = eligible
        .iter()
        .max_by(|a, b| a.order.cmp(&b.order))
        .map(|r| r.version.clone())
        .or_else(|| Some(dep.current.clone()));

    // Each newer eligible release within the ceiling becomes a candidate; the headline status and
    // adoptable target are rolled up from this set below.
    let candidates: Vec<Candidate> = eligible
        .iter()
        .copied()
        .filter(|release| {
            use crate::trace::ReleaseFilter;
            let reason = if release.order <= current.order {
                Some(ReleaseFilter::CurrentOrOlder)
            } else if ceiling_order.is_some_and(|ceiling| release.order > *ceiling) {
                Some(ReleaseFilter::GraphCeiling)
            } else {
                filters.rejection(release, dep, max_major.as_ref(), latest_tagged.is_some())
            };
            log.passes(release, reason)
        })
        .filter_map(|r| classify_candidate(r, current, dep, advisory, layers, ctx, now))
        .collect();

    // `candidates` is in ascending order (from sorted releases); the headline is the newest. An
    // empty candidate set means no newer *admissible* release — "up to date", unless a ceiling
    // excluded one. An exact pin remains the primary reason it cannot move even when a second
    // ceiling also applies; this keeps pin filtering and the human explanation consistent.
    let Some(headline) = candidates.last() else {
        let held_reason = empty_candidate_held_reason(
            dep,
            &eligible,
            &current.order,
            ceiling_order,
            max_major.as_ref(),
            latest_tagged,
            filters,
        );
        return log.evaluated(Verdict {
            status: if held_reason.is_some() {
                Status::Held
            } else if releases.iter().all(|r| r.published_at.is_none()) {
                Status::UnknownAge
            } else {
                Status::UpToDate
            },
            adoptable_target: None,
            latest,
            candidates,
            held_reason,
        });
    };
    let adoptable_target = candidates
        .iter()
        .rev()
        .find(|c| matches!(c.status, Status::Adoptable | Status::Exempt))
        .map(|c| c.version.clone());

    // The status reflects whether you can act *now*, not just the newest candidate's freshness. If
    // any candidate has matured past its window (`adoptable_target` is set), the row is `Adoptable`
    // even when the very newest version is still cooling — `upgrade` would take the matured one. So
    // `InCooldown` is reserved for "something newer exists but nothing has matured yet", the only case
    // that truly means "cannot update yet". Two overrides: an exact pin is `Held` (it won't move on
    // its own, though `adoptable_target` still shows what one could manually pin to); an `Exempt`
    // headline keeps its label (the cooldown was explicitly waived for it).
    let status = if dep.pinned {
        Status::Held
    } else if headline.status == Status::Exempt {
        Status::Exempt
    } else if adoptable_target.is_some() {
        Status::Adoptable
    } else {
        headline.status
    };

    log.evaluated(Verdict {
        status,
        adoptable_target,
        latest,
        candidates,
        held_reason: dep.pinned.then_some(HeldReason::ExactPin),
    })
}

/// Finds the newest matured target hidden by a declared bound, a configured `max-major`, the
/// registry's `latest` dist-tag, or the project's Rust version.
///
/// The ordinary graph ceiling and the context's major scope remain active; only the package-owned
/// ceilings are probed. Each ceiling is probed *individually*: the reported hold names a ceiling
/// whose removal alone exposes the reported target, so the action its reason implies (rewriting
/// the bound, raising `max-major`, opting out via `respect-dist-tags = false`) is sufficient to
/// reach that target — with two ceilings stacked, naming the outer one against the jointly hidden
/// target would promise a version the named action cannot expose. Only when no single ceiling is
/// causal does the hold fall back to the first violated ceiling in the same actionability order
/// (dist-tag last — the registry owns the tag) against the jointly exposed target: staged
/// guidance, where lifting the named ceiling is necessary and the next run names the remaining
/// one.
#[must_use]
pub fn evaluate_ceiling_hold(
    dep: &Dependency,
    releases: &[Release],
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
    now: Timestamp,
) -> Option<CeilingHold> {
    evaluate_ceiling_hold_advised(dep, releases, None, layers, ctx, now)
}

/// [`evaluate_ceiling_hold`] with an advisory feed: the probes run advised so a security fix
/// that matured only under the shortened window still surfaces as a ceiling hold.
///
/// The bounded side filters a beyond-ceiling fix release out *before* classification, so
/// advisory shortening only ever moves the unbounded probe — an unadvised probe would miss the
/// hold during exactly the days the security window covers.
/// With `advisory` absent this is exactly [`evaluate_ceiling_hold`].
#[must_use]
pub fn evaluate_ceiling_hold_advised(
    dep: &Dependency,
    releases: &[Release],
    advisory: Option<&AdvisoryContext<'_>>,
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
    now: Timestamp,
) -> Option<CeilingHold> {
    if dep.pinned || dep.current_quality == ReleaseQuality::Pseudo {
        return None;
    }

    let filters = CeilingFilters::standard(ctx);
    let bounded = evaluate_with_filters(dep, releases, advisory, layers, ctx, now, filters);
    let unbounded = evaluate_with_filters(
        dep,
        releases,
        advisory,
        layers,
        ctx,
        now,
        CeilingFilters::unbounded(),
    );
    let target = unbounded.adoptable_target?;
    if bounded.adoptable_target.as_ref() == Some(&target) {
        return None;
    }
    let current = releases
        .iter()
        .find(|release| release.version == dep.current)?;

    let singly_causal = |reason: CeilingReason, lifted: CeilingFilters| -> Option<CeilingHold> {
        let probe = evaluate_with_filters(dep, releases, advisory, layers, ctx, now, lifted);
        let target = probe.adoptable_target?;
        if bounded.adoptable_target.as_ref() == Some(&target) {
            return None;
        }
        let candidate = probe
            .candidates
            .iter()
            .find(|candidate| candidate.version == target)?;
        Some(CeilingHold {
            reason,
            update_kind: candidate.kind,
            security: candidate.security.clone(),
            target,
        })
    };
    if filters.declared_bound
        && dep.declared_bound.is_some()
        && let Some(hold) = singly_causal(
            CeilingReason::DeclaredBound,
            CeilingFilters {
                declared_bound: false,
                ..filters
            },
        )
    {
        return Some(hold);
    }
    if active_max_major(current, dep, layers, ctx, filters.max_major).is_some()
        && let Some(hold) = singly_causal(
            CeilingReason::MaxMajor,
            CeilingFilters {
                max_major: false,
                ..filters
            },
        )
    {
        return Some(hold);
    }
    if filters.latest_tag
        && !current.beyond_latest_tag
        && releases.iter().any(|release| release.beyond_latest_tag)
        && let Some(hold) = singly_causal(
            CeilingReason::DistTag,
            CeilingFilters {
                latest_tag: false,
                ..filters
            },
        )
    {
        return Some(hold);
    }

    if releases.iter().any(|release| release.needs_rust.is_some())
        && let Some(hold) = singly_causal(
            CeilingReason::RustVersion,
            CeilingFilters {
                rust_version: false,
                ..filters
            },
        )
    {
        return Some(hold);
    }

    // No single ceiling exposes anything by itself — only the stack's joint removal reaches
    // `target`. Name the first ceiling the target provably violates (staged guidance, see above).
    let target_release = releases.iter().find(|release| release.version == target)?;
    let reason = joint_ceiling_reason(dep, current, target_release, layers, ctx, filters)?;
    let candidate = unbounded
        .candidates
        .iter()
        .find(|candidate| candidate.version == target)?;

    Some(CeilingHold {
        reason,
        update_kind: candidate.kind,
        security: candidate.security.clone(),
        target,
    })
}

/// The first ceiling `target_release` provably violates, in the same actionability order the
/// individual probes use (dist-tag last — the registry owns the tag).
///
/// This is [`evaluate_ceiling_hold`]'s joint fallback when no single ceiling is causal: staged
/// guidance, where lifting the named ceiling is necessary and the next run names the remaining
/// one.
fn joint_ceiling_reason(
    dep: &Dependency,
    current: &Release,
    target_release: &Release,
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
    filters: CeilingFilters,
) -> Option<CeilingReason> {
    if filters.declared_bound
        && dep.declared_bound.is_some()
        && target_release.beyond_declared_bound
    {
        return Some(CeilingReason::DeclaredBound);
    }
    let max_major = active_max_major(current, dep, layers, ctx, filters.max_major);
    if !within_max_major(target_release, max_major.as_ref()) {
        Some(CeilingReason::MaxMajor)
    } else if filters.latest_tag && !current.beyond_latest_tag && target_release.beyond_latest_tag {
        Some(CeilingReason::DistTag)
    } else if target_release.needs_rust.is_some() {
        Some(CeilingReason::RustVersion)
    } else {
        None
    }
}

/// Judges the currently-locked release against the cooldown policy — the `check` gate.
///
/// Where [`evaluate`] reasons about *upgrade candidates*, `check_pin` reasons about the version
/// already in the lockfile: is the release the project currently depends on old enough to satisfy
/// the policy? Because a locked pin has no from→to [`UpdateKind`], it resolves the bare `min-age`
/// window (the [`ResolveKind::CurrentPin`](crate::ResolveKind) field) and judges `locked`'s
/// publish instant against that window's [`cutoff`](crate::ResolvedWindow::cutoff) at `now`.
///
/// # Decision
///
/// - [`Status::Exempt`] — an `allow` rule waives the window, or `locked` is a pseudo-version /
///   commit pin (no tagged version to quarantine against).
/// - [`Status::UnknownAge`] — the locked release has no known publish time; never mature.
/// - [`Status::UpToDate`] — published at or before the cutoff; the pin passes the gate.
/// - [`Status::CurrentInCooldown`] — published after the cutoff; the pin is too fresh, a violation.
///
/// # Returned verdict
///
/// The [`PinVerdict`] carries the `status`, the resolved [`window`](crate::ResolvedWindow), and the
/// `published_at` instant for rendering. It additionally annotates whether the resolved graph forces
/// this pin: when [`Dependency::graph_floor`] *or* [`Dependency::graph_ceiling`] equals the locked
/// version, `graph_held` is set (a ceiling comes from an exact requirer pin, which holds the version
/// from above and below alike). A graph-held but too-fresh pin is *still* a
/// [`Status::CurrentInCooldown`] violation — the flag lets it be baselined deliberately rather than
/// silently passed.
#[must_use]
pub fn check_pin(
    dep: &Dependency,
    locked: &Release,
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
    now: Timestamp,
) -> PinVerdict {
    check_pin_advised(dep, locked, None, layers, ctx, now)
}

/// Whether the locked release lies outside the package's configured `max-major`.
///
/// This is the gate-side mirror of the ceiling [`evaluate`] applies to candidates, so a release
/// without a numeric major ordinal lies outside it too.
#[must_use]
pub fn exceeds_max_major(
    dep: &Dependency,
    locked: &Release,
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
) -> bool {
    resolve_max_major(layers, &query(dep, ctx, ResolveKind::CurrentPin))
        .is_some_and(|pick| !within_max_major(locked, Some(&pick)))
}

/// [`check_pin`] with an advisory feed: a locked version that is itself an advisory's fix
/// version carries [`PinVerdict::security`], and under [`AdvisoryMode::Shorten`] resolves
/// against the security window — so merging a security bump does not fail the next gate run.
///
/// This deliberately needs no upgrade history — "you locked the release that fixes `GHSA-x`" is
/// decidable from the feed alone.
/// A fix release that also happens to be brand-new gets the shorter hold; that is the intent —
/// it is precisely the version a security bot just proposed.
/// The feed never *fails* a pin for being vulnerable: vulnerability gating stays with the
/// scanners, so exit 1 keeps exactly one meaning.
/// With `advisory` absent this is exactly [`check_pin`].
#[must_use]
pub fn check_pin_advised(
    dep: &Dependency,
    locked: &Release,
    advisory: Option<&AdvisoryContext<'_>>,
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
    now: Timestamp,
) -> PinVerdict {
    check_locked(
        dep,
        locked,
        ResolveKind::CurrentPin,
        advisory,
        layers,
        ctx,
        now,
    )
}

/// [`check_pin_advised`] against the window of the step that brought the package to `locked`:
/// the one a candidate of that `kind` has to pass.
///
/// This judges a version a resolver moved a package to, which no plan had judged as a candidate.
/// The bare window of a pin can be shorter than the one of its step.
#[must_use]
pub fn check_step_advised(
    dep: &Dependency,
    locked: &Release,
    kind: UpdateKind,
    advisory: Option<&AdvisoryContext<'_>>,
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
    now: Timestamp,
) -> PinVerdict {
    let kind = ResolveKind::Candidate(kind);
    check_locked(dep, locked, kind, advisory, layers, ctx, now)
}

/// The window that each release of one package has once it is locked.
///
/// Policy gives all of them the same one, and an advisory shortens that of a release that fixes it.
pub struct PinWindows<'a> {
    ordinary: ResolvedWindow,
    advisory: Option<&'a AdvisoryContext<'a>>,
    now: Timestamp,
}

impl<'a> PinWindows<'a> {
    /// The windows of the releases of `dep`, as [`check_pin_advised`] resolves that of a locked one.
    #[must_use]
    pub fn new(
        dep: &Dependency,
        advisory: Option<&'a AdvisoryContext<'a>>,
        layers: &[PolicyLayer],
        ctx: &ResolveContext<'_>,
        now: Timestamp,
    ) -> Self {
        Self {
            ordinary: resolve(layers, &query(dep, ctx, ResolveKind::CurrentPin), now).window,
            advisory,
            now,
        }
    }

    /// The window of `release`.
    #[must_use]
    pub fn of(&self, release: &Release) -> ResolvedWindow {
        let (window, _) = self.judge(release);
        window
    }

    /// Whether `release` passes [`check_pin_advised`] by its age, or by an `allow` rule.
    #[must_use]
    pub fn admits(&self, release: &Release) -> bool {
        let window = self.of(release);
        let cutoff = window.cutoff(self.now);
        window.exempt || release.published_at.is_some_and(|date| date <= cutoff)
    }

    fn judge(&self, release: &Release) -> (ResolvedWindow, Option<SecurityRelevance>) {
        let mut window = self.ordinary.clone();

        // The pin-side advisory test: the locked version is one of a non-withdrawn advisory's exact
        // fix versions.
        // Membership needs no ordering, so `check`'s locked-release-only fetch (no candidate list)
        // still decides it — even when that minimal release list leaves the advisory's ranges
        // unorderable.
        // The `!affects` guard rejects contradictory feed data (a version listed as both fixed and
        // affected earns nothing).
        let security = self.advisory.and_then(|advisory| {
            let fixed: Vec<&Advisory> = advisory
                .advisories
                .iter()
                .filter(|candidate| {
                    !candidate.withdrawn
                        && candidate.fixed_by(&release.version)
                        && !candidate.affects(&release.version, Some(&release.order))
                })
                .collect();
            if fixed.is_empty() {
                return None;
            }
            // Every pin-side entry is already an exact fix-version match, the strongest evidence.
            security_relevance(&fixed, &fixed, advisory, &mut window, self.now)
        });
        (window, security)
    }
}

/// Judges the `locked` release against the window of `kind`.
fn check_locked(
    dep: &Dependency,
    locked: &Release,
    kind: ResolveKind,
    advisory: Option<&AdvisoryContext<'_>>,
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
    now: Timestamp,
) -> PinVerdict {
    let windows = PinWindows {
        ordinary: resolve(layers, &query(dep, ctx, kind), now).window,
        advisory,
        now,
    };
    let (window, security) = windows.judge(locked);

    let status = if window.exempt || locked.quality == ReleaseQuality::Pseudo {
        // An `allow` exemption, or a pseudo-version/commit pin with no tagged version to
        // quarantine against → exempt.
        Status::Exempt
    } else {
        match locked.published_at {
            None => Status::UnknownAge,
            Some(p) if p <= window.cutoff(now) => Status::UpToDate, // mature: passes the gate
            Some(_) => Status::CurrentInCooldown,                   // a violation
        }
    };

    // A `graph_floor` equal to the locked version holds the pin from below; a `graph_ceiling` equal
    // to it holds it from above. Both of cooldown's ceilings come from exact (`==`/`=`) requirer pins,
    // which lock the version in *both* directions, so a ceiling at the locked version means the pin
    // cannot be downgraded either — `fix` must leave it for a human even when no floor was computed
    // (hex/rubygems/conda never compute a floor; uv skips editable/path requirers).
    let graph_held = matches!(&dep.graph_floor, Some(v) if *v == locked.version)
        || matches!(&dep.graph_ceiling, Some(v) if *v == locked.version);

    let verdict = PinVerdict {
        status,
        window,
        graph_held,
        graph_floor: dep.graph_floor.clone(),
        published_at: locked.published_at,
        security,
    };
    crate::trace::evaluation(&crate::trace::EvaluationRecord {
        project: ctx.project.as_str(),
        dependency: dep,
        releases: std::slice::from_ref(locked),
        filtered: &[],
        context: ctx,
        evaluation_at: now,
        decision: crate::trace::Decision::Pin(&verdict),
        filters: None,
    });
    verdict
}

/// The downgrade plan for one dependency under `fix`: whether its currently-locked version violates
/// the cooldown and, if so, the newest already-matured version to roll back to.
#[derive(Debug, Clone, serde::Serialize)]
pub struct FixVerdict {
    /// The current pin's [`check_pin`] verdict. Only [`Status::CurrentInCooldown`] needs fixing;
    /// [`PinVerdict::graph_held`] means the resolved graph requires the too-fresh version.
    pub current: PinVerdict,
    /// The newest matured version older than the current pin that the resolved graph admits — the
    /// downgrade target. `None` when the pin is already compliant or no such version exists.
    pub target: Option<Version>,
    /// Why a pin that needs fixing has no [`target`](Self::target); `None` otherwise.
    pub held: Option<FixHold>,
}

/// Why a too-fresh pin has no version to roll back to.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FixHold {
    /// The resolved graph's floor or ceiling excludes every older version that would do, the
    /// newest of which this carries: only moving the requirers that hold the pin reaches it.
    Graph(Version),
    /// No older release has a known publish time past its window.
    NoneMatured,
    /// Older releases have matured, but policy excludes each of them: another major or one beyond
    /// `max-major`, a prerelease, or a version past a declared upper bound.
    Ineligible,
    /// Every older release that matured and policy admits is yanked.
    Yanked,
}

/// Decide whether `dep`'s locked version is too fresh and, if so, the newest matured version older
/// than it to downgrade to — the dual of [`evaluate`].
///
/// Where [`evaluate`] searches *newer* releases for the newest one safe to adopt, this searches
/// *older* releases for the newest one already past the cooldown: the minimal downgrade that makes
/// [`check_pin`] pass for this dependency. The target stays within the current major unless
/// [`ResolveContext::allow_major`] is set, is quality-eligible and not yanked, and is judged against
/// the window [`check_pin`] gives it once it is locked, so the chosen version is one `check` will
/// accept.
#[must_use]
pub fn evaluate_fix(
    dep: &Dependency,
    releases: &[Release],
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
    now: Timestamp,
) -> FixVerdict {
    evaluate_fix_advised(dep, releases, None, layers, ctx, now)
}

/// [`evaluate_fix`] with an advisory feed: the pin is judged via [`check_pin_advised`], so a
/// locked security-fix version whose (shortened) window it satisfies is left alone rather than
/// downgraded — `fix` only ever touches what an advised `check` would reject.
///
/// With `advisory` absent this is exactly [`evaluate_fix`].
#[must_use]
pub fn evaluate_fix_advised(
    dep: &Dependency,
    releases: &[Release],
    advisory: Option<&AdvisoryContext<'_>>,
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
    now: Timestamp,
) -> FixVerdict {
    let verdict = evaluate_fix_inner(dep, releases, advisory, layers, ctx, now);
    crate::trace::evaluation(&crate::trace::EvaluationRecord {
        project: ctx.project.as_str(),
        dependency: dep,
        releases,
        filtered: &[],
        context: ctx,
        evaluation_at: now,
        decision: crate::trace::Decision::Fix(&verdict),
        filters: None,
    });
    verdict
}

fn evaluate_fix_inner(
    dep: &Dependency,
    releases: &[Release],
    advisory: Option<&AdvisoryContext<'_>>,
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
    now: Timestamp,
) -> FixVerdict {
    let Some(current) = releases.iter().find(|r| r.version == dep.current) else {
        // The adapter did not surface the locked version among the releases, so its age cannot be
        // judged here; `check` remains the real gate.
        return FixVerdict {
            current: unknown_pin_verdict(dep, layers, ctx, now),
            target: None,
            held: None,
        };
    };
    let pin = check_pin_advised(dep, current, advisory, layers, ctx, now);
    if pin.status != Status::CurrentInCooldown {
        return FixVerdict {
            current: pin,
            target: None,
            held: None,
        };
    }
    let windows = PinWindows::new(dep, advisory, layers, ctx, now);
    let max_major = active_max_major(current, dep, layers, ctx, true);
    // Never roll below the graph floor: the resolved graph requires at least that version, so a lower
    // one would not actually be selected (and would be re-bumped on the next lock). When the floor is
    // not among the fetched releases, fall back to no lower bound.
    let floor_order = dep
        .graph_floor
        .as_ref()
        .and_then(|floor| releases.iter().find(|r| r.version == *floor))
        .map(|r| r.order.clone());
    // One scan over the older releases keeps the newest target, the newest version the graph
    // excludes, and how far the others got, which says why the pin stays when no target exists.
    let (mut matured, mut eligible) = (false, false);
    let mut newest: Option<&Release> = None;
    let mut target: Option<&Release> = None;
    let newer =
        |candidate: Option<&Release>, r: &Release| candidate.is_none_or(|c| r.order > c.order);
    for r in releases.iter().filter(|r| r.order < current.order) {
        if !windows.admits(r) {
            continue;
        }
        matured = true;
        if !downgrade_eligible(r, dep, current, max_major.as_ref(), ctx) {
            continue;
        }
        eligible = true;
        if r.yanked {
            continue;
        }
        if newer(newest, r) {
            newest = Some(r);
        }
        let admitted =
            !pin.graph_held && floor_order.as_ref().is_none_or(|floor| r.order >= *floor);
        if admitted && newer(target, r) {
            target = Some(r);
        }
    }
    let held = match (target, newest) {
        (Some(_), _) => None,
        (None, Some(newest)) => Some(FixHold::Graph(newest.version.clone())),
        (None, None) if !matured => Some(FixHold::NoneMatured),
        (None, None) if !eligible => Some(FixHold::Ineligible),
        (None, None) => Some(FixHold::Yanked),
    };
    FixVerdict {
        current: pin,
        target: target.map(|r| r.version.clone()),
        held,
    }
}

/// The older versions `fix` may move `dep` to, newest first, whatever the resolved graph
/// requires: admitted by its own window in `windows`, unyanked, and eligible by quality, major,
/// `max-major` and a declared bound, as [`evaluate_fix`] judges a target.
///
/// Empty when `releases` lacks the locked version.
#[must_use]
pub fn downgrade_candidates(
    dep: &Dependency,
    releases: &[Release],
    windows: &PinWindows<'_>,
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
) -> Vec<Version> {
    let Some(current) = releases.iter().find(|r| r.version == dep.current) else {
        return Vec::new();
    };
    let max_major = active_max_major(current, dep, layers, ctx, true);
    let mut candidates: Vec<&Release> = releases
        .iter()
        .filter(|r| r.order < current.order && !r.yanked && windows.admits(r))
        .filter(|r| downgrade_eligible(r, dep, current, max_major.as_ref(), ctx))
        .collect();
    candidates.sort_by(|a, b| b.order.cmp(&a.order));
    candidates.into_iter().map(|r| r.version.clone()).collect()
}

/// Whether an older release of `dep` would make a better target than `target`, the one
/// [`evaluate_fix`] found among `releases`, if it had matured.
pub fn better_downgrade<'a>(
    dep: &'a Dependency,
    releases: &[Release],
    target: Option<&Version>,
    layers: &[PolicyLayer],
    ctx: &'a ResolveContext<'a>,
) -> impl Fn(&Release) -> bool + Send + Sync + use<'a> {
    let release = |version: &Version| releases.iter().find(|r| r.version == *version).cloned();
    let current = release(&dep.current);
    let target = target.and_then(release);
    let max_major = current
        .as_ref()
        .and_then(|current| active_max_major(current, dep, layers, ctx, true));
    move |r| {
        !r.yanked
            && target.as_ref().is_none_or(|target| r.order > target.order)
            && current.as_ref().is_some_and(|current| {
                r.order < current.order
                    && downgrade_eligible(r, dep, current, max_major.as_ref(), ctx)
            })
    }
}

/// Whether policy lets `fix` move `dep` from its `current` release to the older `r`: a quality
/// it accepts, on its major (unless majors are allowed), within `max-major`, and inside a declared
/// upper bound.
///
/// A patch step counts as staying on the major even where the ecosystem calls it breaking, as Cargo
/// does between `0.0.z` releases, each of which is a line of its own.
/// Otherwise no such release could ever be rolled back, whatever its requirers admit.
fn downgrade_eligible(
    r: &Release,
    dep: &Dependency,
    current: &Release,
    max_major: Option<&MaxMajorPick>,
    ctx: &ResolveContext<'_>,
) -> bool {
    quality_eligible(r, dep.current_quality)
        && (major_eligible(r, &current.major, ctx.allow_major)
            || r.kind_from_current == Some(UpdateKind::Patch))
        && within_max_major(r, max_major)
        && !(ctx.honor_declared_bounds && dep.declared_bound.is_some() && r.beyond_declared_bound)
}

fn unknown_pin_verdict(
    dep: &Dependency,
    layers: &[PolicyLayer],
    ctx: &ResolveContext<'_>,
    now: Timestamp,
) -> PinVerdict {
    let res = resolve(layers, &query(dep, ctx, ResolveKind::CurrentPin), now);
    PinVerdict {
        status: Status::UnknownAge,
        window: res.window,
        graph_held: matches!(&dep.graph_floor, Some(v) if *v == dep.current)
            || matches!(&dep.graph_ceiling, Some(v) if *v == dep.current),
        graph_floor: dep.graph_floor.clone(),
        published_at: None,
        security: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ReleaseOrder, Version};

    fn release(version: &str, major: &str, kind: Option<UpdateKind>) -> Release {
        Release {
            version: Version::new(version),
            order: ReleaseOrder(Vec::new()),
            major: MajorKey(major.to_string()),
            major_number: major.parse().ok(),
            kind_from_current: kind,
            beyond_declared_bound: false,
            beyond_latest_tag: false,
            needs_rust: None,
            published_at: None,
            yanked: false,
            quality: ReleaseQuality::Stable,
        }
    }

    #[test]
    fn no_major_rejects_semver_major_jump_sharing_the_base_path() {
        // v0.36.1 → v11.0.0+incompatible shares the empty base-path MajorKey, but it is a semver
        // major jump. `--no-major` must reject it; `--major` admits it. Guards against a `+incompatible`
        // major slipping past the path-only `MajorKey` check.
        let candidate = release("v11.0.0+incompatible", "", Some(UpdateKind::Major));
        let base = MajorKey(String::new());
        assert!(!major_eligible(&candidate, &base, false));
        assert!(major_eligible(&candidate, &base, true));
    }

    #[test]
    fn no_major_admits_same_major_minor_and_patch() {
        let base = MajorKey(String::new());
        let minor = release("v0.37.0", "", Some(UpdateKind::Minor));
        let patch = release("v0.36.2", "", Some(UpdateKind::Patch));
        assert!(major_eligible(&minor, &base, false));
        assert!(major_eligible(&patch, &base, false));
    }

    fn dated(version: &str, order: u8, published: &str) -> Release {
        Release {
            version: Version::new(version),
            order: ReleaseOrder(vec![order]),
            major: MajorKey("1".into()),
            major_number: Some(1),
            kind_from_current: Some(UpdateKind::Patch),
            beyond_declared_bound: false,
            beyond_latest_tag: false,
            needs_rust: None,
            published_at: Some(published.parse().expect("timestamp")),
            yanked: false,
            quality: ReleaseQuality::Stable,
        }
    }

    fn classified(
        version: &str,
        order: u8,
        major: Option<u64>,
        kind: Option<UpdateKind>,
    ) -> Release {
        Release {
            version: Version::new(version),
            order: ReleaseOrder(vec![order]),
            major: MajorKey(major.map_or_else(String::new, |major| major.to_string())),
            major_number: major,
            kind_from_current: kind,
            beyond_declared_bound: false,
            beyond_latest_tag: false,
            needs_rust: None,
            published_at: Some("2025-12-01T00:00:00Z".parse().expect("timestamp")),
            yanked: false,
            quality: ReleaseQuality::Stable,
        }
    }

    fn max_major_layer(limit: u64) -> PolicyLayer {
        let mut layer = PolicyLayer::new(crate::Origin::Repo("cooldown.toml".into()));
        let mut rule = crate::Rule::new(crate::Selector::Package {
            glob: crate::PatternGlob::new("widget").expect("glob"),
            tool: Some(ToolId("cargo")),
        });
        rule.max_major = Some(limit);
        layer.rules.push(rule);
        layer
    }

    fn fix_dep(current: &str) -> Dependency {
        Dependency {
            package: crate::PackageId::new(ToolId("cargo"), "widget", None),
            advisory_identity: Some("widget".to_string()),
            current: Version::new(current),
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

    fn seven_day_layer() -> PolicyLayer {
        let mut layer = PolicyLayer::new(crate::Origin::Default);
        let mut rule = crate::Rule::new(crate::Selector::Default);
        rule.window = crate::ByKind::scalar(crate::WindowSpec::MinAge(
            jiff::SignedDuration::from_hours(24 * 7),
        ));
        layer.rules.push(rule);
        layer
    }

    fn ctx() -> ResolveContext<'static> {
        ResolveContext {
            tool: ToolId("cargo"),
            project: Utf8Path::new("/repo"),
            allow_major: false,
            honor_declared_bounds: true,
            honor_latest_tag: true,
        }
    }

    #[test]
    fn graph_ceiling_holds_a_transitive_pinned_at_its_current_version() {
        // A requirer pins this dependency `==1.0.0`, so the graph forbids moving up even though 1.0.1
        // has matured — the upgrade-direction mirror of `graph_floor`. The dep is `Held`, with
        // `latest` still surfacing the newer version for context and no adoptable target.
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let releases = vec![
            dated("1.0.0", 0, "2025-12-01T00:00:00Z"), // current, matured
            dated("1.0.1", 1, "2025-12-15T00:00:00Z"), // newer, matured — but above the ceiling
        ];
        let mut dep = fix_dep("1.0.0");
        dep.graph_ceiling = Some(Version::new("1.0.0"));
        let verdict = evaluate(&dep, &releases, &[seven_day_layer()], &ctx(), now);
        assert_eq!(verdict.status, Status::Held);
        assert_eq!(verdict.held_reason, Some(HeldReason::GraphCeiling));
        assert_eq!(verdict.latest, Some(Version::new("1.0.1")));
        assert_eq!(verdict.adoptable_target, None);
        assert!(verdict.candidates.is_empty());

        // Without the ceiling the same matured 1.0.1 is freely adoptable — the ceiling is the only
        // thing holding it.
        dep.graph_ceiling = None;
        let verdict = evaluate(&dep, &releases, &[seven_day_layer()], &ctx(), now);
        assert_eq!(verdict.status, Status::Adoptable);
        assert_eq!(verdict.adoptable_target, Some(Version::new("1.0.1")));
    }

    #[test]
    fn max_major_holds_cross_major_and_keeps_latest_context() {
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let releases = vec![
            classified("5.9.0", 0, Some(5), None),
            classified("6.0.0", 1, Some(6), Some(UpdateKind::Major)),
        ];
        let mut context = ctx();
        context.allow_major = true;
        let verdict = evaluate(
            &fix_dep("5.9.0"),
            &releases,
            &[seven_day_layer(), max_major_layer(5)],
            &context,
            now,
        );
        assert_eq!(verdict.status, Status::Held);
        assert_eq!(verdict.held_reason, Some(HeldReason::MaxMajor(5)));
        assert_eq!(verdict.latest, Some(Version::new("6.0.0")));
        assert!(verdict.candidates.is_empty());
    }

    #[test]
    fn ceilings_admit_matured_candidates_within_the_allowed_line() {
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let mut beyond = classified("7.0.2", 2, Some(7), Some(UpdateKind::Major));
        beyond.beyond_declared_bound = true;
        let releases = vec![
            classified("5.9.3", 0, Some(5), None),
            classified("5.9.4", 1, Some(5), Some(UpdateKind::Patch)),
            beyond,
        ];
        let mut dependency = fix_dep("5.9.3");
        dependency.declared_bound = Some("<6".to_string());
        let mut context = ctx();
        context.allow_major = true;
        let verdict = evaluate(
            &dependency,
            &releases,
            &[seven_day_layer(), max_major_layer(5)],
            &context,
            now,
        );
        assert_eq!(verdict.status, Status::Adoptable);
        assert_eq!(verdict.adoptable_target, Some(Version::new("5.9.4")));
        assert_eq!(verdict.latest, Some(Version::new("7.0.2")));
        assert_eq!(verdict.held_reason, None);
    }

    #[test]
    fn max_major_is_inert_when_the_current_release_already_exceeds_it() {
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let releases = vec![
            classified("6.0.0", 0, Some(6), None),
            classified("6.1.0", 1, Some(6), Some(UpdateKind::Minor)),
        ];
        let verdict = evaluate(
            &fix_dep("6.0.0"),
            &releases,
            &[seven_day_layer(), max_major_layer(5)],
            &ctx(),
            now,
        );
        assert_eq!(verdict.status, Status::Adoptable);
        assert_eq!(verdict.adoptable_target, Some(Version::new("6.1.0")));
    }

    #[test]
    fn max_major_conservatively_excludes_an_unknown_numeric_major() {
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let releases = vec![
            classified("5.9.0", 0, Some(5), None),
            classified("next", 1, None, Some(UpdateKind::Major)),
        ];
        let mut context = ctx();
        context.allow_major = true;
        let verdict = evaluate(
            &fix_dep("5.9.0"),
            &releases,
            &[seven_day_layer(), max_major_layer(5)],
            &context,
            now,
        );
        assert_eq!(verdict.held_reason, Some(HeldReason::MaxMajor(5)));
    }

    /// The gate judges a locked release against the ceiling exactly as planning judges a
    /// candidate: above the limit or without a numeric major is outside it.
    #[test]
    fn exceeds_max_major_mirrors_the_candidate_ceiling() {
        let layers = [seven_day_layer(), max_major_layer(5)];
        let dep = fix_dep("5.9.0");

        // Within, above, and unclassifiable
        assert!(!exceeds_max_major(
            &dep,
            &classified("5.9.0", 0, Some(5), None),
            &layers,
            &ctx()
        ));
        assert!(exceeds_max_major(
            &dep,
            &classified("6.0.0", 1, Some(6), None),
            &layers,
            &ctx()
        ));
        assert!(exceeds_max_major(
            &dep,
            &classified("next", 2, None, None),
            &layers,
            &ctx()
        ));

        // No configured ceiling bounds nothing.
        assert!(!exceeds_max_major(
            &dep,
            &classified("6.0.0", 1, Some(6), None),
            &[seven_day_layer()],
            &ctx()
        ));
    }

    #[test]
    fn declared_bound_holds_unless_the_context_allows_rewriting_it() {
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let mut newer = classified("6.0.0", 1, Some(6), Some(UpdateKind::Major));
        newer.beyond_declared_bound = true;
        let releases = vec![classified("5.9.0", 0, Some(5), None), newer];
        let mut dependency = fix_dep("5.9.0");
        dependency.declared_bound = Some(">=5, <6".to_string());
        let mut context = ctx();
        context.allow_major = true;

        let held = evaluate(&dependency, &releases, &[seven_day_layer()], &context, now);
        assert_eq!(
            held.held_reason,
            Some(HeldReason::DeclaredBound(">=5, <6".to_string()))
        );

        context.honor_declared_bounds = false;
        let rewritten = evaluate(&dependency, &releases, &[seven_day_layer()], &context, now);
        assert_eq!(rewritten.status, Status::Adoptable);
        assert_eq!(rewritten.adoptable_target, Some(Version::new("6.0.0")));
    }

    #[test]
    fn held_reason_precedence_is_graph_then_bound_then_max_major() {
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let mut newer = classified("6.0.0", 1, Some(6), Some(UpdateKind::Major));
        newer.beyond_declared_bound = true;
        let releases = vec![classified("5.9.0", 0, Some(5), None), newer];
        let mut dependency = fix_dep("5.9.0");
        dependency.graph_ceiling = Some(Version::new("5.9.0"));
        dependency.declared_bound = Some("<6".to_string());
        let mut context = ctx();
        context.allow_major = true;
        let layers = [seven_day_layer(), max_major_layer(5)];

        let graph = evaluate(&dependency, &releases, &layers, &context, now);
        assert_eq!(graph.held_reason, Some(HeldReason::GraphCeiling));

        dependency.graph_ceiling = None;
        let bound = evaluate(&dependency, &releases, &layers, &context, now);
        assert_eq!(
            bound.held_reason,
            Some(HeldReason::DeclaredBound("<6".to_string()))
        );

        dependency.declared_bound = None;
        let max_major = evaluate(&dependency, &releases, &layers, &context, now);
        assert_eq!(max_major.held_reason, Some(HeldReason::MaxMajor(5)));
    }

    #[test]
    fn exact_pin_remains_the_reason_when_a_package_ceiling_also_blocks_candidates() {
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let releases = vec![
            classified("5.9.0", 0, Some(5), None),
            classified("6.0.0", 1, Some(6), Some(UpdateKind::Major)),
        ];
        let mut dependency = fix_dep("5.9.0");
        dependency.pinned = true;
        let mut context = ctx();
        context.allow_major = true;

        let verdict = evaluate(
            &dependency,
            &releases,
            &[seven_day_layer(), max_major_layer(5)],
            &context,
            now,
        );

        assert_eq!(verdict.status, Status::Held);
        assert_eq!(verdict.held_reason, Some(HeldReason::ExactPin));
    }

    #[test]
    fn ceiling_probe_reports_only_the_package_ceiling_hiding_the_matured_target() {
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let mut newer = classified("6.0.0", 1, Some(6), Some(UpdateKind::Major));
        newer.beyond_declared_bound = true;
        let releases = vec![classified("5.9.0", 0, Some(5), None), newer];
        let mut dependency = fix_dep("5.9.0");
        dependency.declared_bound = Some("<6".to_string());
        let mut context = ctx();
        context.allow_major = true;
        let layers = [seven_day_layer(), max_major_layer(5)];

        let declared = evaluate_ceiling_hold(&dependency, &releases, &layers, &context, now)
            .expect("declared hold");
        assert_eq!(declared.reason, CeilingReason::DeclaredBound);
        assert_eq!(declared.target, Version::new("6.0.0"));
        assert_eq!(declared.update_kind, UpdateKind::Major);

        context.honor_declared_bounds = false;
        let configured = evaluate_ceiling_hold(&dependency, &releases, &layers, &context, now)
            .expect("configured hold");
        assert_eq!(configured.reason, CeilingReason::MaxMajor);
    }

    #[test]
    fn fix_never_targets_a_release_beyond_either_ceiling() {
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let safe = classified("5.8.0", 0, Some(5), Some(UpdateKind::Minor));
        let mut beyond_bound = classified("5.8.1", 1, Some(5), Some(UpdateKind::Patch));
        beyond_bound.beyond_declared_bound = true;
        let beyond_max = classified("6.0.0", 2, Some(6), Some(UpdateKind::Major));
        let mut current = classified("5.9.0", 3, Some(5), None);
        current.published_at = Some("2026-01-07T00:00:00Z".parse().expect("timestamp"));

        let mut dependency = fix_dep("5.9.0");
        dependency.declared_bound = Some("<5.8.1".to_string());
        let mut context = ctx();
        context.allow_major = true;
        let verdict = evaluate_fix(
            &dependency,
            &[safe, beyond_bound, beyond_max, current],
            &[seven_day_layer(), max_major_layer(5)],
            &context,
            now,
        );

        assert_eq!(verdict.current.status, Status::CurrentInCooldown);
        assert_eq!(verdict.target, Some(Version::new("5.8.0")));
    }

    #[test]
    fn graph_ceiling_caps_candidates_but_admits_those_at_or_below_it() {
        // The graph permits up to 1.1.0 (a requirer's `==1.1.0`): 1.1.0 is an ordinary adoptable
        // candidate while 1.2.0 above the ceiling is excluded — `latest` still shows 1.2.0.
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let releases = vec![
            dated("1.0.0", 0, "2025-12-01T00:00:00Z"),
            dated("1.1.0", 1, "2025-12-15T00:00:00Z"), // matured, at the ceiling
            dated("1.2.0", 2, "2025-12-20T00:00:00Z"), // matured, above the ceiling
        ];
        let mut dep = fix_dep("1.0.0");
        dep.graph_ceiling = Some(Version::new("1.1.0"));
        let verdict = evaluate(&dep, &releases, &[seven_day_layer()], &ctx(), now);
        assert_eq!(verdict.status, Status::Adoptable);
        assert_eq!(verdict.adoptable_target, Some(Version::new("1.1.0")));
        assert_eq!(verdict.latest, Some(Version::new("1.2.0")));
        assert_eq!(verdict.candidates.len(), 1);
        assert_eq!(verdict.candidates[0].version, Version::new("1.1.0"));
    }

    #[test]
    fn fix_targets_newest_matured_version_older_than_a_too_fresh_pin() {
        // Window cutoff is 2026-01-01; 1.0.0 and 1.0.1 have matured, 1.0.2 (the pin) is too fresh.
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let releases = vec![
            dated("1.0.0", 0, "2025-12-01T00:00:00Z"),
            dated("1.0.1", 1, "2025-12-15T00:00:00Z"),
            dated("1.0.2", 2, "2026-01-07T00:00:00Z"),
        ];
        let verdict = evaluate_fix(
            &fix_dep("1.0.2"),
            &releases,
            &[seven_day_layer()],
            &ctx(),
            now,
        );
        assert_eq!(verdict.current.status, Status::CurrentInCooldown);
        assert_eq!(verdict.target, Some(Version::new("1.0.1")));
    }

    /// Each `0.0.z` release is a major of its own on Cargo, and `fix` rolls one back all the same,
    /// or names it as what the requirers of a transitive one exclude, while a real major stays out.
    #[test]
    fn fix_rolls_a_patch_step_back_across_lines_of_its_own() {
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let mut older = dated("0.0.4", 1, "2025-12-01T00:00:00Z");
        older.major = MajorKey("0.0.4".into());
        let mut current = dated("0.0.5", 2, "2026-01-07T00:00:00Z");
        current.major = MajorKey("0.0.5".into());
        let releases = [older, current];
        let layers = [seven_day_layer()];

        let mut dep = fix_dep("0.0.5");
        let verdict = evaluate_fix(&dep, &releases, &layers, &ctx(), now);
        assert_eq!(verdict.target, Some(Version::new("0.0.4")));

        dep.direct = false;
        dep.graph_floor = Some(Version::new("0.0.5"));
        let verdict = evaluate_fix(&dep, &releases, &layers, &ctx(), now);
        assert_eq!(verdict.held, Some(FixHold::Graph(Version::new("0.0.4"))));
        let windows = PinWindows::new(&dep, None, &layers, &ctx(), now);
        assert_eq!(
            downgrade_candidates(&dep, &releases, &windows, &layers, &ctx()),
            [Version::new("0.0.4")]
        );

        let [mut minor, current] = releases;
        minor.kind_from_current = Some(UpdateKind::Minor);
        let verdict = evaluate_fix(&dep, &[minor, current], &layers, &ctx(), now);
        assert_eq!(verdict.held, Some(FixHold::Ineligible));
    }

    #[test]
    fn a_better_downgrade_is_eligible_and_newer_than_the_target() {
        let undated = |version: &str, order, kind| Release {
            published_at: None,
            kind_from_current: Some(kind),
            ..dated(version, order, "2026-01-01T00:00:00Z")
        };
        let mut prerelease = undated("1.2.0-rc.1", 3, UpdateKind::Patch);
        prerelease.quality = ReleaseQuality::Prerelease;
        let releases = [
            undated("0.9.0", 0, UpdateKind::Major),
            undated("1.0.0", 1, UpdateKind::Minor),
            undated("1.1.0", 2, UpdateKind::Minor),
            prerelease,
            undated("1.2.0", 4, UpdateKind::Patch),
            undated("1.3.0", 5, UpdateKind::Minor),
        ];
        let dep = fix_dep("1.2.0");
        let layers = [seven_day_layer()];
        let better = |target: Option<&str>, allow_major| {
            let target = target.map(Version::new);
            let ctx = ResolveContext {
                allow_major,
                ..ctx()
            };
            let better = better_downgrade(&dep, &releases, target.as_ref(), &layers, &ctx);
            let wanted = releases.iter().filter(|release| better(release));
            wanted.map(|r| r.version.to_string()).collect::<Vec<_>>()
        };

        assert_eq!(better(None, false), ["1.0.0", "1.1.0"]);
        assert_eq!(better(None, true), ["0.9.0", "1.0.0", "1.1.0"]);
        assert_eq!(better(Some("1.0.0"), true), ["1.1.0"]);
    }

    #[test]
    fn fix_leaves_a_compliant_pin_alone() {
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let releases = vec![
            dated("1.0.0", 0, "2025-12-01T00:00:00Z"),
            dated("1.0.1", 1, "2025-12-15T00:00:00Z"),
        ];
        // 1.0.1 matured on 2025-12-15, before the 2026-01-01 cutoff → already compliant.
        let verdict = evaluate_fix(
            &fix_dep("1.0.1"),
            &releases,
            &[seven_day_layer()],
            &ctx(),
            now,
        );
        assert_eq!(verdict.current.status, Status::UpToDate);
        assert_eq!(verdict.target, None);
    }

    #[test]
    fn fix_reports_no_target_when_no_older_version_has_matured() {
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        // Every release is younger than the cutoff, so there is nothing safe to downgrade to.
        let releases = vec![
            dated("1.0.0", 0, "2026-01-05T00:00:00Z"),
            dated("1.0.1", 1, "2026-01-07T00:00:00Z"),
        ];
        let verdict = evaluate_fix(
            &fix_dep("1.0.1"),
            &releases,
            &[seven_day_layer()],
            &ctx(),
            now,
        );
        assert_eq!(verdict.current.status, Status::CurrentInCooldown);
        assert_eq!(verdict.target, None);
    }

    #[test]
    fn releases_dated_after_now_are_not_yet_visible() {
        // With a fixed clock injected (an "as-of" view), a release published after `now` does not
        // exist yet: it is neither the `latest` nor a candidate, so the report stays honest — no
        // versions from the future and no negative ages. Under the real clock nothing is ever
        // future-dated, so this guard never fires in production.
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let releases = vec![
            dated("1.0.0", 0, "2025-12-01T00:00:00Z"), // the pin
            dated("1.0.1", 1, "2025-12-20T00:00:00Z"), // matured before the cutoff → adoptable
            dated("1.0.2", 2, "2026-02-01T00:00:00Z"), // published AFTER now → not yet visible
        ];
        let verdict = evaluate(
            &fix_dep("1.0.0"),
            &releases,
            &[seven_day_layer()],
            &ctx(),
            now,
        );
        assert_eq!(
            verdict.latest,
            Some(Version::new("1.0.1")),
            "the future-dated 1.0.2 must not become the latest"
        );
        assert_eq!(verdict.adoptable_target, Some(Version::new("1.0.1")));
        assert!(
            verdict
                .candidates
                .iter()
                .all(|c| c.version != Version::new("1.0.2")),
            "a release dated after now must not be a candidate"
        );
    }

    #[test]
    fn fix_target_never_rolls_below_the_graph_floor() {
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        // 1.0.0/1.0.1 matured; 1.0.2/1.0.3 are too fresh. The pin is 1.0.3.
        let releases = vec![
            dated("1.0.0", 0, "2025-12-01T00:00:00Z"),
            dated("1.0.1", 1, "2025-12-15T00:00:00Z"),
            dated("1.0.2", 2, "2026-01-06T00:00:00Z"),
            dated("1.0.3", 3, "2026-01-07T00:00:00Z"),
        ];

        // Floor 1.0.1: the newest matured version at or above the floor is 1.0.1 — that is the target.
        let mut at_floor = fix_dep("1.0.3");
        at_floor.graph_floor = Some(Version::new("1.0.1"));
        let verdict = evaluate_fix(&at_floor, &releases, &[seven_day_layer()], &ctx(), now);
        assert_eq!(verdict.target, Some(Version::new("1.0.1")));

        // Floor 1.0.2: the only matured older versions (1.0.0, 1.0.1) sit below the floor, so there
        // is nothing safe to roll back to — never pick a version the graph forbids.
        let mut below_floor = fix_dep("1.0.3");
        below_floor.graph_floor = Some(Version::new("1.0.2"));
        let verdict = evaluate_fix(&below_floor, &releases, &[seven_day_layer()], &ctx(), now);
        assert_eq!(verdict.current.status, Status::CurrentInCooldown);
        assert!(!verdict.current.graph_held, "floor 1.0.2 < pin 1.0.3");
        assert_eq!(verdict.target, None);
        // The graph excludes 1.0.1, which moving the requirers that demand 1.0.2 would admit.
        assert_eq!(verdict.held, Some(FixHold::Graph(Version::new("1.0.1"))));
    }

    #[test]
    fn fix_names_why_no_older_version_qualifies() {
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let held_with = |releases: &[Release]| {
            evaluate_fix(
                &fix_dep("1.0.3"),
                releases,
                &[seven_day_layer()],
                &ctx(),
                now,
            )
            .held
        };
        let pin = dated("1.0.3", 3, "2026-01-07T00:00:00Z");

        let fresh = dated("1.0.2", 2, "2026-01-06T00:00:00Z");
        assert_eq!(held_with(&[fresh, pin.clone()]), Some(FixHold::NoneMatured));

        let mut yanked = dated("1.0.2", 2, "2025-12-01T00:00:00Z");
        yanked.yanked = true;
        assert_eq!(held_with(&[yanked, pin.clone()]), Some(FixHold::Yanked));

        let mut prerelease = dated("1.0.2-rc.1", 2, "2025-12-01T00:00:00Z");
        prerelease.quality = ReleaseQuality::Prerelease;
        assert_eq!(held_with(&[prerelease, pin]), Some(FixHold::Ineligible));
    }

    #[test]
    fn fix_does_not_target_graph_held_violation() {
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let releases = vec![
            dated("1.0.0", 0, "2025-12-01T00:00:00Z"),
            dated("1.0.1", 1, "2026-01-07T00:00:00Z"),
        ];
        let mut dep = fix_dep("1.0.1");
        dep.graph_floor = Some(Version::new("1.0.1"));
        let verdict = evaluate_fix(&dep, &releases, &[seven_day_layer()], &ctx(), now);
        assert_eq!(verdict.current.status, Status::CurrentInCooldown);
        assert!(verdict.current.graph_held);
        assert_eq!(verdict.target, None);
        assert_eq!(verdict.held, Some(FixHold::Graph(Version::new("1.0.0"))));
    }

    #[test]
    fn fix_does_not_downgrade_a_ceiling_held_pin_without_a_floor() {
        // A transitive dep pinned `==1.0.1` by a requirer carries only a `graph_ceiling` (hex/
        // rubygems/conda never compute a floor; uv skips editable requirers). The `==` locks it in
        // both directions, so `fix` must leave the too-fresh pin in place rather than plan a
        // downgrade the requirer would re-bump.
        let now: Timestamp = "2026-01-08T00:00:00Z".parse().expect("now");
        let releases = vec![
            dated("1.0.0", 0, "2025-12-01T00:00:00Z"),
            dated("1.0.1", 1, "2026-01-07T00:00:00Z"),
        ];
        let mut dep = fix_dep("1.0.1");
        dep.graph_floor = None;
        dep.graph_ceiling = Some(Version::new("1.0.1"));
        let verdict = evaluate_fix(&dep, &releases, &[seven_day_layer()], &ctx(), now);
        assert_eq!(verdict.current.status, Status::CurrentInCooldown);
        assert!(verdict.current.graph_held);
        assert_eq!(verdict.target, None);
    }

    #[test]
    fn cooldown_horizon_picks_latest_or_soonest_to_mature() {
        // Mirrors the ruff scenario: locked at 0.15.15 with three newer patches. With a 7-day window
        // and now = 2026-06-17 (cutoff 2026-06-10), 0.15.16 has matured (adoptable) while 0.15.17 and
        // 0.15.18 are still cooling. 0.15.18 is the freshest, but 0.15.17 matures three days sooner.
        let now: Timestamp = "2026-06-17T00:00:00Z".parse().expect("now");
        let releases = vec![
            dated("0.15.15", 0, "2026-01-01T00:00:00Z"),
            dated("0.15.16", 1, "2026-06-05T00:00:00Z"), // matured before the cutoff → adoptable
            dated("0.15.17", 2, "2026-06-13T00:00:00Z"), // cooling, matures 2026-06-20
            dated("0.15.18", 3, "2026-06-16T00:00:00Z"), // cooling, matures 2026-06-23 (the newest)
        ];
        let verdict = evaluate(
            &fix_dep("0.15.15"),
            &releases,
            &[seven_day_layer()],
            &ctx(),
            now,
        );

        // The horizon never moves the decision: 0.15.16 is adoptable, 0.15.18 is the latest.
        assert_eq!(verdict.adoptable_target, Some(Version::new("0.15.16")));
        assert_eq!(verdict.latest, Some(Version::new("0.15.18")));

        // `Latest` (the default) reports the newest candidate; `Soonest` reports the cooling
        // candidate that unlocks first — 0.15.17, not the freshest 0.15.18.
        let latest = verdict
            .cooldown_candidate(crate::CooldownHorizon::Latest, now)
            .expect("a candidate");
        assert_eq!(latest.version, Version::new("0.15.18"));
        let soonest = verdict
            .cooldown_candidate(crate::CooldownHorizon::Soonest, now)
            .expect("a candidate");
        assert_eq!(soonest.version, Version::new("0.15.17"));
    }

    mod advisory {
        use super::*;
        use crate::advisory::{
            Advisory, AdvisoryContext, AdvisoryId, AdvisoryMode, AdvisorySeverity,
            AdvisorySourceId, AdvisorySourceKind, RawAdvisory, RawAffectedRange, RawRangeEvent,
            ResolvedAdvisoryPolicy, classify_advisory,
        };
        use crate::policy::Origin;
        use jiff::SignedDuration;

        const OSV: AdvisorySourceId = AdvisorySourceId("osv");
        const NOW: &str = "2026-06-17T00:00:00Z";

        fn now() -> Timestamp {
            NOW.parse().expect("now")
        }

        /// Locked at 1.0.0 (mature); 1.0.2 fixes the advisory but is only 2 days old — inside
        /// the ordinary 7-day window, outside a 1-day security window.
        fn releases() -> Vec<Release> {
            vec![
                dated("1.0.0", 0, "2026-01-01T00:00:00Z"),
                dated("1.0.1", 1, "2026-01-10T00:00:00Z"),
                dated("1.0.2", 2, "2026-06-15T00:00:00Z"),
            ]
        }

        /// An advisory affecting `[0, 1.0.2)` with severity `severity`, classified against
        /// [`releases`] so its boundaries are fully orderable.
        fn advisory(severity: AdvisorySeverity, withdrawn: bool) -> Advisory {
            let raw = RawAdvisory {
                id: "GHSA-x".to_string(),
                aliases: vec!["CVE-2026-0001".to_string()],
                severity,
                withdrawn,
                summary: "bad".to_string(),
                ranges: vec![RawAffectedRange {
                    events: vec![
                        RawRangeEvent::Introduced("0".to_string()),
                        RawRangeEvent::Fixed("1.0.2".to_string()),
                    ],
                }],
                affected_versions: Vec::new(),
                fixes: vec!["1.0.2".to_string()],
            };
            classify_advisory(&raw, OSV, &releases(), &|v| Version::new(v))
        }

        /// A rollback is the mirror of an adoption: `fix` moving a pin back below the fix
        /// version re-enters the advisory, and the caller is told so — with positive evidence
        /// only, and never for a withdrawn record.
        #[test]
        fn a_rollback_below_the_fix_reports_what_it_re_enters() {
            let releases = releases();
            let (Some(fixed), Some(older)) = (releases.get(2), releases.first()) else {
                panic!("the fixture's fix and older release");
            };
            let live = [advisory(AdvisorySeverity::High, false)];
            let reintroduced = super::super::advisories_reintroduced_by(&live, fixed, older);
            assert_eq!(reintroduced.len(), 1);
            assert_eq!(reintroduced[0].id.as_str(), "GHSA-x");

            // Forward, there is nothing to re-enter.
            assert!(super::super::advisories_reintroduced_by(&live, older, fixed).is_empty());

            let withdrawn = [advisory(AdvisorySeverity::High, true)];
            assert!(super::super::advisories_reintroduced_by(&withdrawn, fixed, older).is_empty());
        }

        /// With a dropped (unorderable) range in play, "the current pin is outside the
        /// surviving ranges" is not proof it escaped — it could sit inside the dropped range —
        /// so the rollback report demands the exact-fix evidence the forward direction
        /// already does.
        #[test]
        fn an_unorderable_advisory_only_reports_a_rollback_from_an_exact_fix() {
            let releases = releases();
            let (Some(current), Some(target)) = (releases.get(2), releases.first()) else {
                panic!("the fixture's current and target release");
            };
            let raw = |fixes: Vec<String>| RawAdvisory {
                id: "GHSA-m".to_string(),
                aliases: Vec::new(),
                severity: AdvisorySeverity::High,
                withdrawn: false,
                summary: "bad".to_string(),
                ranges: vec![
                    RawAffectedRange {
                        events: vec![
                            RawRangeEvent::Introduced("0".to_string()),
                            RawRangeEvent::Fixed("1.0.1".to_string()),
                        ],
                    },
                    // A second release line the fetched list does not cover: dropped, so
                    // the advisory keeps only its exact evidence.
                    RawAffectedRange {
                        events: vec![
                            RawRangeEvent::Introduced("2.0.0".to_string()),
                            RawRangeEvent::Fixed("2.0.5".to_string()),
                        ],
                    },
                ],
                affected_versions: Vec::new(),
                fixes,
            };
            let classify = |fixes: Vec<String>| {
                classify_advisory(&raw(fixes), OSV, &releases, &|v| Version::new(v))
            };

            // 1.0.2 sits outside the surviving range but is not a listed fix: it may sit
            // inside the dropped range, so there is no evidence of a fix to keep.
            let uncertain = [classify(vec!["1.0.1".to_string()])];
            assert!(uncertain[0].unorderable);
            assert!(
                super::super::advisories_reintroduced_by(&uncertain, current, target).is_empty()
            );

            // Listed as a fix, the current pin positively escaped, and the rollback reports.
            let exact = [classify(vec!["1.0.1".to_string(), "1.0.2".to_string()])];
            let reintroduced = super::super::advisories_reintroduced_by(&exact, current, target);
            assert_eq!(reintroduced.len(), 1);
        }

        fn policy(mode: AdvisoryMode) -> ResolvedAdvisoryPolicy {
            ResolvedAdvisoryPolicy {
                enabled: true,
                source: AdvisorySourceKind::Osv,
                mode,
                min_age: SignedDuration::from_hours(24),
                min_age_origin: Origin::Repo("cooldown.toml".into()),
                severity: AdvisorySeverity::High,
                trace: Vec::new(),
            }
        }

        fn verdict_with(
            advisories: &[Advisory],
            policy: &ResolvedAdvisoryPolicy,
        ) -> crate::model::Verdict {
            let advisory = AdvisoryContext { advisories, policy };
            evaluate_advised(
                &fix_dep("1.0.0"),
                &releases(),
                Some(&advisory),
                &[seven_day_layer()],
                &ctx(),
                now(),
            )
        }

        /// The inertness invariant the conformance suite pins: with no advisories (or an empty
        /// slice) the advised functions are bit-for-bit the unadvised ones.
        #[test]
        fn empty_advisories_are_inert() {
            let plain = evaluate(
                &fix_dep("1.0.0"),
                &releases(),
                &[seven_day_layer()],
                &ctx(),
                now(),
            );
            let advised = verdict_with(&[], &policy(AdvisoryMode::Shorten));
            assert_eq!(advised.status, plain.status);
            assert_eq!(advised.adoptable_target, plain.adoptable_target);
            assert_eq!(advised.candidates.len(), plain.candidates.len());
            assert!(advised.candidates.iter().all(|c| c.security.is_none()));

            let locked = dated("1.0.2", 2, "2026-06-15T00:00:00Z");
            let pin = check_pin(
                &fix_dep("1.0.2"),
                &locked,
                &[seven_day_layer()],
                &ctx(),
                now(),
            );
            let shorten = policy(AdvisoryMode::Shorten);
            let advisory = AdvisoryContext {
                advisories: &[],
                policy: &shorten,
            };
            let advised = check_pin_advised(
                &fix_dep("1.0.2"),
                &locked,
                Some(&advisory),
                &[seven_day_layer()],
                &ctx(),
                now(),
            );
            assert_eq!(advised.status, pin.status);
            assert!(advised.security.is_none());
        }

        /// Flag mode: the fixing candidate is annotated but its verdict is untouched — the safe
        /// default changes no decision.
        #[test]
        fn flag_mode_annotates_without_changing_the_verdict() {
            let verdict = verdict_with(
                &[advisory(AdvisorySeverity::High, false)],
                &policy(AdvisoryMode::Flag),
            );
            assert_eq!(verdict.status, Status::Adoptable, "1.0.1 has matured");
            assert_eq!(verdict.adoptable_target, Some(Version::new("1.0.1")));
            let fixing = verdict
                .candidates
                .iter()
                .find(|c| c.version == Version::new("1.0.2"))
                .expect("the fixing candidate");
            assert_eq!(fixing.status, Status::InCooldown, "verdict unchanged");
            let security = fixing.security.as_ref().expect("security relevance");
            assert_eq!(security.fixes, vec![AdvisoryId("GHSA-x".to_string())]);
            assert_eq!(security.severity, AdvisorySeverity::High);
            assert!(!security.applied);
            assert!(fixing.window.shortened_by.is_none());
            // The intermediate 1.0.1 is still affected, so it is NOT flagged as a fix.
            let intermediate = verdict
                .candidates
                .iter()
                .find(|c| c.version == Version::new("1.0.1"))
                .expect("intermediate candidate");
            assert!(intermediate.security.is_none());
        }

        /// Shorten mode: the fixing candidate resolves against the 1-day security window and
        /// becomes adoptable — `upgrade` adopts the fix earlier via the same code path.
        #[test]
        fn shorten_mode_applies_the_security_window_to_the_fixing_candidate() {
            let verdict = verdict_with(
                &[advisory(AdvisorySeverity::High, false)],
                &policy(AdvisoryMode::Shorten),
            );
            let fixing = verdict
                .candidates
                .iter()
                .find(|c| c.version == Version::new("1.0.2"))
                .expect("the fixing candidate");
            assert_eq!(
                fixing.status,
                Status::Adoptable,
                "2d old > 1d security window"
            );
            let security = fixing.security.as_ref().expect("security relevance");
            assert!(security.applied);
            assert_eq!(
                fixing.window.shortened_by,
                Some(AdvisoryId("GHSA-x".to_string()))
            );
            assert_eq!(verdict.adoptable_target, Some(Version::new("1.0.2")));
        }

        /// A candidate that merely escapes the affected range without being an exact fix
        /// version is annotated but never fast-tracked: the residual gate re-certifies the
        /// adopted pin from the locked release alone, where only exact fix membership is
        /// decidable — a shortened range-escape would be planned, applied, and then rolled back
        /// by that gate.
        #[test]
        fn range_escape_without_exact_fix_annotates_but_never_shortens() {
            let releases = vec![
                dated("1.0.0", 0, "2026-01-01T00:00:00Z"),
                dated("1.0.2", 2, "2026-06-15T00:00:00Z"),
                dated("1.0.3", 3, "2026-06-15T00:00:00Z"),
            ];
            let raw = RawAdvisory {
                id: "GHSA-x".to_string(),
                aliases: Vec::new(),
                severity: AdvisorySeverity::High,
                withdrawn: false,
                summary: String::new(),
                ranges: vec![RawAffectedRange {
                    events: vec![
                        RawRangeEvent::Introduced("0".to_string()),
                        RawRangeEvent::Fixed("1.0.2".to_string()),
                    ],
                }],
                affected_versions: Vec::new(),
                fixes: vec!["1.0.2".to_string()],
            };
            let advisory = classify_advisory(&raw, OSV, &releases, &|v| Version::new(v));
            let advisories = [advisory];
            let shorten = policy(AdvisoryMode::Shorten);
            let advisory_ctx = AdvisoryContext {
                advisories: &advisories,
                policy: &shorten,
            };
            let verdict = evaluate_advised(
                &fix_dep("1.0.0"),
                &releases,
                Some(&advisory_ctx),
                &[seven_day_layer()],
                &ctx(),
                now(),
            );
            let fix = verdict
                .candidates
                .iter()
                .find(|c| c.version == Version::new("1.0.2"))
                .expect("the exact fix");
            assert!(fix.security.as_ref().is_some_and(|s| s.applied));
            assert_eq!(fix.status, Status::Adoptable);
            let escape = verdict
                .candidates
                .iter()
                .find(|c| c.version == Version::new("1.0.3"))
                .expect("the range escape");
            let security = escape.security.as_ref().expect("still annotated");
            assert!(!security.applied, "no exact fix evidence, no fast-track");
            assert_eq!(escape.status, Status::InCooldown);
            // The headline lands on the certifiable fix, not the newest escape.
            assert_eq!(verdict.adoptable_target, Some(Version::new("1.0.2")));
        }

        /// A severity below the threshold annotates but never earns the security window.
        #[test]
        fn below_threshold_severity_annotates_but_never_shortens() {
            for severity in [AdvisorySeverity::Low, AdvisorySeverity::Unknown] {
                let verdict =
                    verdict_with(&[advisory(severity, false)], &policy(AdvisoryMode::Shorten));
                let fixing = verdict
                    .candidates
                    .iter()
                    .find(|c| c.version == Version::new("1.0.2"))
                    .expect("the fixing candidate");
                assert_eq!(fixing.status, Status::InCooldown, "severity {severity}");
                let security = fixing.security.as_ref().expect("still annotated");
                assert!(!security.applied);
            }
        }

        /// A withdrawn advisory neither flags nor shortens anything.
        #[test]
        fn withdrawn_advisory_is_ignored_entirely() {
            let verdict = verdict_with(
                &[advisory(AdvisorySeverity::Critical, true)],
                &policy(AdvisoryMode::Shorten),
            );
            assert!(verdict.candidates.iter().all(|c| c.security.is_none()));
        }

        /// An unorderable range boundary drops the advisory's range testimony, so only exact
        /// evidence remains: a candidate that *is* one of its fix versions still flags — and
        /// still earns the security window, that match needs no ordering — while a candidate
        /// that merely escapes the surviving ranges (it could sit inside the dropped one) is
        /// not flagged.
        #[test]
        fn unorderable_advisory_flags_and_shortens_only_on_exact_fix_evidence() {
            let raw = RawAdvisory {
                id: "GHSA-y".to_string(),
                aliases: Vec::new(),
                severity: AdvisorySeverity::Critical,
                withdrawn: false,
                summary: String::new(),
                ranges: vec![RawAffectedRange {
                    // 0.9.0 predates the fetched releases, so the range cannot be ordered.
                    events: vec![
                        RawRangeEvent::Introduced("0.9.0".to_string()),
                        RawRangeEvent::Fixed("1.0.2".to_string()),
                    ],
                }],
                // The pin is enumerated affected, so flagging has positive evidence.
                affected_versions: vec!["1.0.0".to_string()],
                fixes: vec!["1.0.2".to_string()],
            };
            let advisory = classify_advisory(&raw, OSV, &releases(), &|v| Version::new(v));
            assert!(advisory.unorderable);

            let verdict = verdict_with(
                std::slice::from_ref(&advisory),
                &policy(AdvisoryMode::Shorten),
            );
            let fixing = verdict
                .candidates
                .iter()
                .find(|c| c.version == Version::new("1.0.2"))
                .expect("the fixing candidate");
            assert_eq!(
                fixing.status,
                Status::Adoptable,
                "an exact fix-version match shortens without ordering"
            );
            assert!(fixing.security.as_ref().is_some_and(|s| s.applied));

            // 1.0.1 escapes the (dropped) range but is not a fix version: no exact evidence, so
            // it is not flagged — the false-escape protection unorderability exists for.
            let intermediate = verdict
                .candidates
                .iter()
                .find(|c| c.version == Version::new("1.0.1"))
                .expect("intermediate candidate");
            assert!(intermediate.security.is_none());
        }

        /// The regression shape of the real `check` gate: the pin is classified against the
        /// locked release ALONE (no candidate list), so a multi-range advisory is inevitably
        /// unorderable there — the exact fix-version match must still flag it and earn the
        /// security window, else "merging a security bump stops failing the next gate run"
        /// silently only holds for single-range `introduced = "0"` advisories.
        #[test]
        fn check_pin_shortens_with_only_the_locked_release_classified() {
            let raw = RawAdvisory {
                id: "GHSA-v778-237x-gjrc".to_string(),
                aliases: Vec::new(),
                severity: AdvisorySeverity::High,
                withdrawn: false,
                summary: String::new(),
                // The x/crypto shape: two ranges, three boundaries outside `[locked]`.
                ranges: vec![
                    RawAffectedRange {
                        events: vec![
                            RawRangeEvent::Introduced("0".to_string()),
                            RawRangeEvent::Fixed("0.17.0".to_string()),
                        ],
                    },
                    RawAffectedRange {
                        events: vec![
                            RawRangeEvent::Introduced("0.19.0".to_string()),
                            RawRangeEvent::Fixed("0.31.0".to_string()),
                        ],
                    },
                ],
                affected_versions: Vec::new(),
                fixes: vec!["0.17.0".to_string(), "0.31.0".to_string()],
            };
            let locked = dated("0.31.0", 7, "2026-06-15T00:00:00Z");
            let advisory = classify_advisory(&raw, OSV, std::slice::from_ref(&locked), &|v| {
                Version::new(v)
            });
            assert!(advisory.unorderable, "boundaries outside [locked]");

            let advisories = [advisory];
            let shorten = policy(AdvisoryMode::Shorten);
            let advisory_ctx = AdvisoryContext {
                advisories: &advisories,
                policy: &shorten,
            };
            let pin = check_pin_advised(
                &fix_dep("0.31.0"),
                &locked,
                Some(&advisory_ctx),
                &[seven_day_layer()],
                &ctx(),
                now(),
            );
            assert_eq!(
                pin.status,
                Status::UpToDate,
                "the fresh fix passes the gate"
            );
            assert!(pin.security.as_ref().is_some_and(|s| s.applied));
        }

        /// The window that a security fix earns is its own: `fix` rolls a fix that is too young even
        /// for it back to a version that `check` accepts, past one that only that window admits.
        #[test]
        fn a_rollback_target_is_judged_by_its_own_window() {
            let raw = RawAdvisory {
                id: "GHSA-r".to_string(),
                aliases: Vec::new(),
                severity: AdvisorySeverity::High,
                withdrawn: false,
                summary: String::new(),
                ranges: Vec::new(),
                affected_versions: Vec::new(),
                fixes: vec!["1.0.3".to_string()],
            };
            let releases = [
                dated("1.0.1", 1, "2026-05-01T00:00:00Z"),
                dated("1.0.2", 2, "2026-06-14T00:00:00Z"),
                dated("1.0.3", 3, "2026-06-17T23:00:00Z"),
            ];
            let advisory = classify_advisory(&raw, OSV, &releases, &|v| Version::new(v));
            let advisories = [advisory];
            let shorten = policy(AdvisoryMode::Shorten);
            let advisory_ctx = AdvisoryContext {
                advisories: &advisories,
                policy: &shorten,
            };
            let layers = [seven_day_layer()];

            let fix = evaluate_fix_advised(
                &fix_dep("1.0.3"),
                &releases,
                Some(&advisory_ctx),
                &layers,
                &ctx(),
                now(),
            );

            assert_eq!(fix.current.status, Status::CurrentInCooldown);
            assert!(fix.current.window.shortened_by.is_some());
            assert_eq!(fix.target, Some(Version::new("1.0.1")));

            // An older release that is a security fix itself has the shorter window too.
            let dep = fix_dep("1.0.4");
            let windows = PinWindows::new(&dep, Some(&advisory_ctx), &layers, &ctx(), now());
            let four_days_old = "2026-06-14T00:00:00Z";
            assert!(windows.admits(&dated("1.0.3", 3, four_days_old)));
            assert!(!windows.admits(&dated("1.0.2", 2, four_days_old)));
        }

        /// Contradictory feed data — a version listed as both a fix and (enumerated) affected —
        /// earns nothing: not flagged, never shortened.
        #[test]
        fn a_version_both_fixed_and_affected_is_ignored() {
            let raw = RawAdvisory {
                id: "GHSA-z".to_string(),
                aliases: Vec::new(),
                severity: AdvisorySeverity::Critical,
                withdrawn: false,
                summary: String::new(),
                ranges: Vec::new(),
                affected_versions: vec!["1.0.2".to_string()],
                fixes: vec!["1.0.2".to_string()],
            };
            let locked = dated("1.0.2", 2, "2026-06-15T00:00:00Z");
            let advisory = classify_advisory(&raw, OSV, std::slice::from_ref(&locked), &|v| {
                Version::new(v)
            });
            let advisories = [advisory];
            let shorten = policy(AdvisoryMode::Shorten);
            let advisory_ctx = AdvisoryContext {
                advisories: &advisories,
                policy: &shorten,
            };
            let pin = check_pin_advised(
                &fix_dep("1.0.2"),
                &locked,
                Some(&advisory_ctx),
                &[seven_day_layer()],
                &ctx(),
                now(),
            );
            assert!(pin.security.is_none());
            assert_eq!(
                pin.status,
                Status::CurrentInCooldown,
                "the ordinary window stands"
            );
        }

        /// The pin side: a locked version that is itself the advisory's fix resolves against
        /// the security window under the shorten mode, so merging a security bump stops failing
        /// the very next `check` — while flag mode leaves the violation (annotated) in place.
        #[test]
        fn check_pin_passes_a_fresh_security_fix_under_shorten_mode() {
            let locked = dated("1.0.2", 2, "2026-06-15T00:00:00Z");
            let advisories = [advisory(AdvisorySeverity::High, false)];

            let flag = policy(AdvisoryMode::Flag);
            let advisory_ctx = AdvisoryContext {
                advisories: &advisories,
                policy: &flag,
            };
            let pin = check_pin_advised(
                &fix_dep("1.0.2"),
                &locked,
                Some(&advisory_ctx),
                &[seven_day_layer()],
                &ctx(),
                now(),
            );
            assert_eq!(
                pin.status,
                Status::CurrentInCooldown,
                "flag mode: unchanged"
            );
            let security = pin.security.as_ref().expect("annotated");
            assert!(!security.applied);

            let shorten = policy(AdvisoryMode::Shorten);
            let advisory_ctx = AdvisoryContext {
                advisories: &advisories,
                policy: &shorten,
            };
            let pin = check_pin_advised(
                &fix_dep("1.0.2"),
                &locked,
                Some(&advisory_ctx),
                &[seven_day_layer()],
                &ctx(),
                now(),
            );
            assert_eq!(pin.status, Status::UpToDate, "the fix passes the gate");
            let security = pin.security.as_ref().expect("annotated");
            assert!(security.applied);
            assert_eq!(
                pin.window.shortened_by,
                Some(AdvisoryId("GHSA-x".to_string()))
            );
            // A pin that is merely *affected* (not a fix) is never treated as
            // security-relevant: cooldown is not a scanner, so nothing changes for 1.0.0.
            let old_locked = dated("1.0.0", 0, "2026-01-01T00:00:00Z");
            let pin = check_pin_advised(
                &fix_dep("1.0.0"),
                &old_locked,
                Some(&advisory_ctx),
                &[seven_day_layer()],
                &ctx(),
                now(),
            );
            assert!(pin.security.is_none());
            assert_eq!(pin.status, Status::UpToDate);
        }

        /// The poisoned-feed bound, end to end: a Critical advisory cannot undercut an org
        /// (global) floor unless `bypass-floor` was declared in that floor's own layer.
        #[test]
        fn security_window_respects_an_org_floor_without_a_same_layer_bypass() {
            let global_floor_layer = |bypass: Option<bool>| {
                let mut global = PolicyLayer::new(Origin::Global);
                let mut rule = crate::Rule::new(crate::Selector::Default);
                rule.floor = Some(SignedDuration::from_hours(24 * 7));
                global.rules.push(rule);
                global.advisories = bypass.map(|value| crate::AdvisoryPolicy {
                    bypass_floor: Some(value),
                    ..crate::AdvisoryPolicy::default()
                });
                global
            };

            let advisories = [advisory(AdvisorySeverity::Critical, false)];
            let shorten = policy(AdvisoryMode::Shorten);
            let fixing_status = |layers: &[PolicyLayer]| {
                let advisory_ctx = AdvisoryContext {
                    advisories: &advisories,
                    policy: &shorten,
                };
                let verdict = evaluate_advised(
                    &fix_dep("1.0.0"),
                    &releases(),
                    Some(&advisory_ctx),
                    layers,
                    &ctx(),
                    now(),
                );
                verdict
                    .candidates
                    .iter()
                    .find(|c| c.version == Version::new("1.0.2"))
                    .map(|c| c.status)
                    .expect("the fixing candidate")
            };

            // No bypass: the 7d floor stands, so the 2d-old fix stays in cooldown.
            let layers = [seven_day_layer(), global_floor_layer(None)];
            assert_eq!(fixing_status(&layers), Status::InCooldown);
            // A repo-declared bypass cannot lift the org floor (same per-floor rule as
            // `allow`).
            let mut repo = seven_day_layer();
            repo.advisories = Some(crate::AdvisoryPolicy {
                bypass_floor: Some(true),
                ..crate::AdvisoryPolicy::default()
            });
            let layers = [repo, global_floor_layer(None)];
            assert_eq!(fixing_status(&layers), Status::InCooldown);
            // A bypass declared in the floor's own (global) layer lifts it.
            let layers = [seven_day_layer(), global_floor_layer(Some(true))];
            assert_eq!(fixing_status(&layers), Status::Adoptable);
        }

        /// The individual ceiling probes stay advised: lifting the declared bound must surface
        /// the security-fast-tracked fix as the hold target, not an older, still-affected
        /// release that happens to be ordinarily mature — the named action (rewriting the
        /// bound) should reach the fix, not reintroduce the vulnerability one version lower.
        #[test]
        fn ceiling_probe_stays_advised_and_targets_the_fast_tracked_fix() {
            let mut releases = releases();
            for release in &mut releases {
                if release.version != Version::new("1.0.0") {
                    release.beyond_declared_bound = true;
                }
            }
            let mut dep = fix_dep("1.0.0");
            dep.declared_bound = Some("<1.0.1".to_string());
            let advisories = [advisory(AdvisorySeverity::Critical, false)];
            let shorten = policy(AdvisoryMode::Shorten);
            let advisory_ctx = AdvisoryContext {
                advisories: &advisories,
                policy: &shorten,
            };

            let hold = evaluate_ceiling_hold_advised(
                &dep,
                &releases,
                Some(&advisory_ctx),
                &[seven_day_layer()],
                &ctx(),
                now(),
            )
            .expect("a declared-bound hold");
            assert_eq!(hold.reason, CeilingReason::DeclaredBound);
            // 1.0.1 is ordinarily mature but still affected; the advised probe reports the
            // 2-day-old fix the security window fast-tracks.
            assert_eq!(hold.target, Version::new("1.0.2"));
        }
    }

    #[test]
    fn soonest_horizon_falls_back_to_newest_when_nothing_cools() {
        // Every newer release has already matured (cutoff 2026-06-10), so there is no cooling
        // candidate to count down to — `Soonest` then matches `Latest` (the newest candidate).
        let now: Timestamp = "2026-06-17T00:00:00Z".parse().expect("now");
        let releases = vec![
            dated("0.15.15", 0, "2026-01-01T00:00:00Z"),
            dated("0.15.16", 1, "2026-06-01T00:00:00Z"),
            dated("0.15.17", 2, "2026-06-05T00:00:00Z"),
        ];
        let verdict = evaluate(
            &fix_dep("0.15.15"),
            &releases,
            &[seven_day_layer()],
            &ctx(),
            now,
        );
        let soonest = verdict
            .cooldown_candidate(crate::CooldownHorizon::Soonest, now)
            .expect("a candidate");
        assert_eq!(soonest.version, Version::new("0.15.17"));
    }
}
