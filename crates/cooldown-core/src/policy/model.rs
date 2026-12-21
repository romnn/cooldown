use crate::duration::{duration_as_days, since};
use crate::model::{ToolId, UpdateKind};
use camino::Utf8Path;
use jiff::{SignedDuration, Timestamp};
use std::cmp::Reverse;
use std::fmt;

/// Where a policy value comes from, lowest → highest authority when compared by layer index in a
/// [`PolicyStack`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum Origin {
    /// The built-in `min-age = 7d` default.
    Default,
    /// The global user config (`~/.config/cooldown/config.toml`).
    Global,
    /// A native manifest config, normalised into the unified model.
    Native,
    /// A repo/project `cooldown.toml` (nearer wins within the cascade).
    ///
    /// The path is the file's report spelling: `/`-separated and relative to the repository
    /// root, or absolute for a file outside it (see [`Origin::token`]).
    Repo(camino::Utf8PathBuf),
    /// An explicit `--config` / `COOLDOWN_CONFIG` file (one shared top file layer).
    ///
    /// The path is spelled like [`Origin::Repo`]'s.
    Config(camino::Utf8PathBuf),
    /// `COOLDOWN_*` environment variables.
    Env,
    /// CLI flags.
    Cli,
}

impl Origin {
    /// The stable token that names this layer in reports and messages.
    ///
    /// It is one of `default`, `global`, `native`, `env`, `cli`, `repo:<path>` or
    /// `config:<path>`.
    /// The `<path>` of a file inside the repository is `/`-separated and relative to the
    /// repository root, such as `repo:cooldown.toml` or `config:ci/cooldown.toml`, so it reads the
    /// same on every machine and platform.
    /// A file outside the repository has no such spelling and keeps its absolute, native path,
    /// which is machine-specific by nature: a `--config` file elsewhere, or a cascade
    /// `cooldown.toml` outside the root, which only a run that no `.git` anchors can reach.
    /// The global config is always `global`, wherever it lives.
    ///
    /// The JSON fields built from it are a window's `source` and `clampedBy`, `config`'s `source`,
    /// `layers` and `generatedMembers.origin`, and `explain`'s `decidedBy` and step `layer`; a
    /// `source` appends `:<selector>` when a rule decided it.
    #[must_use]
    pub fn token(&self) -> String {
        match self {
            Origin::Default => "default".into(),
            Origin::Global => "global".into(),
            Origin::Native => "native".into(),
            Origin::Repo(path) => format!("repo:{path}"),
            Origin::Config(path) => format!("config:{path}"),
            Origin::Env => "env".into(),
            Origin::Cli => "cli".into(),
        }
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.token())
    }
}

/// The characters that give a pattern glob syntax; a pattern without any of them is literal.
const GLOB_SYNTAX: [char; 7] = ['*', '?', '[', ']', '{', '}', '\\'];

/// A compiled glob with its original pattern preserved for display/equality.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(transparent)]
pub struct PatternGlob {
    raw: String,
    #[serde(skip)]
    matcher: globset::GlobMatcher,
}

impl PatternGlob {
    /// Compiles a glob `pattern`, preserving the original text for display and equality.
    ///
    /// `*` is allowed to cross `/` (the separator is not treated as literal), so a prefix
    /// pattern such as `github.com/acme/*` matches nested paths and `@acme/*` matches a whole
    /// scope — the intended "everything under this prefix" semantics.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Config`](crate::CoreError::Config) when `pattern` is not a valid glob.
    ///
    /// # Examples
    ///
    /// ```
    /// use cooldown_core::PatternGlob;
    ///
    /// let glob = PatternGlob::new("github.com/acme/*")?;
    /// assert!(glob.is_match("github.com/acme/widget"));
    /// assert!(!glob.is_match("github.com/other/widget"));
    /// # Ok::<(), cooldown_core::CoreError>(())
    /// ```
    pub fn new(pattern: &str) -> Result<Self, crate::error::CoreError> {
        // `*` crosses `/` (literal_separator = false), so `github.com/acme/*` matches nested paths
        // and `@acme/*` matches a scope — the intended "everything under this prefix" semantics.
        let glob = globset::GlobBuilder::new(pattern)
            .literal_separator(false)
            .build()
            .map_err(|error| {
                crate::error::CoreError::Config(format!("invalid glob {pattern:?}: {error}"))
            })?;
        Ok(PatternGlob {
            raw: pattern.to_string(),
            matcher: glob.compile_matcher(),
        })
    }

    /// Returns whether `s` matches the compiled glob.
    #[must_use]
    pub fn is_match(&self, s: &str) -> bool {
        self.matcher.is_match(s)
    }

    /// Whether the pattern has no glob syntax, so it matches only its own text.
    #[must_use]
    pub fn is_literal(&self) -> bool {
        !self.raw.contains(GLOB_SYNTAX)
    }

    /// Whether the pattern's only glob syntax is single `*` wildcards, each matching any run of
    /// characters including `/`.
    ///
    /// A literal pattern is simple too.
    /// `**` is excluded because the glob gives `**/` and `/**` a recursive-directory meaning.
    #[must_use]
    pub fn is_simple_wildcard(&self) -> bool {
        !self.raw.contains(['?', '[', ']', '{', '}', '\\']) && !self.raw.contains("**")
    }

    /// Returns the original pattern text the glob was compiled from.
    #[must_use]
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// The text before the pattern's first glob syntax, which starts every string it matches.
    pub(crate) fn literal_prefix(&self) -> &str {
        self.raw.split(GLOB_SYNTAX).next().unwrap_or_default()
    }

    /// The pattern's precedence over other patterns of an equally specific selector.
    pub(crate) fn rank(&self) -> PatternRank<'_> {
        PatternRank {
            literal: self.is_literal(),
            literal_prefix: self.literal_prefix().chars().count(),
            raw: Reverse(&self.raw),
        }
    }
}

/// How narrowly a pattern is spelled, ranking the rules of equally specific selectors.
///
/// A higher rank wins.
/// A literal ranks above every glob, a glob with a longer literal prefix (counted in characters up
/// to its first glob syntax) above one with a shorter prefix, and between equal prefixes the
/// pattern whose text is smaller in plain code-point order wins.
/// The rank depends only on the text, so it never depends on the order rules are declared in.
///
/// The rank is a precedence heuristic, not proof that one glob contains another: `@corp/ui*`
/// outranks `*-plugin`, so a scope rule beats a suffix rule where both match, although neither
/// glob contains the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PatternRank<'a> {
    literal: bool,
    literal_prefix: usize,
    /// Reversed so that the smaller text ranks higher.
    raw: Reverse<&'a str>,
}

impl PartialEq for PatternGlob {
    fn eq(&self, other: &Self) -> bool {
        self.raw == other.raw
    }
}

impl Eq for PatternGlob {}

/// What a rule applies to.
///
/// Specificity descends from a tool-qualified package through an unqualified package, registry,
/// project, tool, and finally the default.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum Selector {
    /// Matches every package; the catch-all with the lowest specificity.
    Default,
    /// Matches every package managed by one tool/tool (e.g. all Cargo dependencies).
    Tool(ToolId),
    /// Matches packages served by a specific registry, by registry identifier.
    Registry(String),
    /// Matches packages whose project path matches the [`PatternGlob`].
    Project(PatternGlob),
    /// Matches packages whose name matches the [`PatternGlob`], optionally within one tool.
    Package {
        /// The package-name pattern.
        glob: PatternGlob,
        /// The tool qualification, or `None` when the rule applies across tools.
        tool: Option<ToolId>,
    },
}

impl Selector {
    /// Higher = more specific; breaks ties *within* a layer.
    ///
    /// Equally specific package or project rules are ordered by their pattern next, as
    /// [`resolve`](crate::resolve) describes.
    #[must_use]
    pub fn specificity(&self) -> u8 {
        match self {
            Selector::Package { tool: Some(_), .. } => 5,
            Selector::Package { tool: None, .. } => 4,
            Selector::Registry(_) => 3,
            Selector::Project(_) => 2,
            Selector::Tool(_) => 1,
            Selector::Default => 0,
        }
    }

    /// Whether this selector applies to the queried package.
    #[must_use]
    pub fn matches(&self, query: &ResolveQuery<'_>) -> bool {
        match self {
            Selector::Default => true,
            Selector::Tool(tool) => *tool == query.tool,
            Selector::Registry(registry) => query.registry == Some(registry.as_str()),
            Selector::Project(glob) => glob.is_match(query.project.as_str()),
            Selector::Package { glob, tool } => {
                !matches!(query.kind, ResolveKind::EffectiveDefault)
                    && tool.is_none_or(|tool| tool == query.tool)
                    && glob.is_match(query.package)
            }
        }
    }

    /// The name or path pattern this selector matches, for the package and project selectors.
    pub(crate) fn pattern(&self) -> Option<&PatternGlob> {
        match self {
            Selector::Package { glob, .. } | Selector::Project(glob) => Some(glob),
            Selector::Default | Selector::Tool(_) | Selector::Registry(_) => None,
        }
    }

    /// The `<selector>` half of the `minAgeSource` string, e.g. `package=left-pad`.
    #[must_use]
    pub fn token(&self) -> Option<String> {
        match self {
            Selector::Default => None,
            Selector::Tool(tool) => Some(format!("tool={tool}")),
            Selector::Registry(registry) => Some(format!("registry={registry}")),
            Selector::Project(glob) => Some(format!("project={}", glob.raw())),
            Selector::Package {
                glob,
                tool: Some(tool),
            } => Some(format!("package={tool}:{}", glob.raw())),
            Selector::Package { glob, tool: None } => Some(format!("package={}", glob.raw())),
        }
    }
}

/// A rule's precedence in an authority-first field pick; a higher rank wins.
///
/// Layer authority comes first, then [`Selector::specificity`], then the [`PatternRank`] of a
/// package or project pattern.
/// Selectors of equal specificity are of one kind, so either both ranks carry a pattern or
/// neither does.
/// Two rules that match the same query tie only when their selectors are identical, and
/// [`resolve`](crate::resolve) keeps the first of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RuleRank<'a> {
    /// The index of the rule's layer, low to high authority.
    pub(crate) layer_index: usize,
    specificity: u8,
    pattern: Option<PatternRank<'a>>,
}

impl<'a> RuleRank<'a> {
    /// The rank of a rule with `selector` in the layer at `layer_index`.
    pub(crate) fn of(layer_index: usize, selector: &'a Selector) -> Self {
        RuleRank {
            layer_index,
            specificity: selector.specificity(),
            pattern: selector.pattern().map(PatternGlob::rank),
        }
    }
}

/// A resolved window: a rolling minimum age, the explicit opt-out, or an absolute cutoff.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum WindowSpec {
    /// A rolling minimum release age.
    MinAge(SignedDuration),
    /// The explicit, audited opt-out (window = 0).
    Latest,
    /// An absolute cutoff instead of a rolling window (reproducible).
    Freeze(Timestamp),
}

impl WindowSpec {
    /// Whether the window admits every release: [`WindowSpec::Latest`], or a zero minimum age,
    /// which `latest = true` is documented sugar for.
    #[must_use]
    pub fn is_exemption(&self) -> bool {
        match self {
            WindowSpec::Latest => true,
            WindowSpec::MinAge(duration) => duration.is_zero(),
            WindowSpec::Freeze(_) => false,
        }
    }

    /// The cutoff instant *before* any floor clamp: a release published at or before it is mature.
    #[must_use]
    pub fn base_cutoff(&self, now: Timestamp) -> Timestamp {
        match self {
            WindowSpec::MinAge(duration) => now - *duration,
            WindowSpec::Latest => now,
            WindowSpec::Freeze(timestamp) => *timestamp,
        }
    }
}

/// Formats a [`WindowSpec`] as a tool-facing `exclude-newer`-style cutoff value, or `None` when the
/// spec excludes nothing.
///
/// This is the single renderer for the resolver cutoff cooldown hands to publish-time-aware tools
/// (uv's `--exclude-newer` / native `uv.toml`): both the per-project resolution window and `sync`'s
/// native write go through it, so they never disagree. An age becomes a *relative* span ("14 days",
/// "36 hours", "90 seconds"; singular "1 day") so the tool re-evaluates it against the current "now"
/// on each check and a re-check stays stable across runs — an absolute cutoff would drift every run
/// and report the lock perpetually stale. A freeze becomes its absolute RFC3339 instant. A
/// zero/negative age and [`WindowSpec::Latest`] exclude nothing, so they map to `None`.
///
/// # Examples
///
/// ```
/// use cooldown_core::{WindowSpec, window_exclude_newer};
/// use jiff::SignedDuration;
///
/// assert_eq!(
///     window_exclude_newer(&WindowSpec::MinAge(SignedDuration::from_hours(24 * 14))).as_deref(),
///     Some("14 days"),
/// );
/// assert_eq!(window_exclude_newer(&WindowSpec::Latest), None);
/// ```
#[must_use]
pub fn window_exclude_newer(spec: &WindowSpec) -> Option<String> {
    const SECS_PER_DAY: i64 = 86_400;
    const SECS_PER_HOUR: i64 = 3_600;
    match spec {
        WindowSpec::MinAge(duration) => {
            let secs = duration.as_secs();
            if secs <= 0 {
                return None;
            }
            let (count, unit) = if secs % SECS_PER_DAY == 0 {
                (secs / SECS_PER_DAY, "day")
            } else if secs % SECS_PER_HOUR == 0 {
                (secs / SECS_PER_HOUR, "hour")
            } else {
                (secs, "second")
            };
            Some(if count == 1 {
                format!("1 {unit}")
            } else {
                format!("{count} {unit}s")
            })
        }
        WindowSpec::Freeze(timestamp) => Some(timestamp.to_string()),
        WindowSpec::Latest => None,
    }
}

/// Per-kind windows mapping the `min-age` table field-for-field. A fixed-field struct: no `Ord` on
/// `UpdateKind`, no heap alloc.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ByKind {
    /// The bare `min-age` window, used as the per-kind fallback and for an already-locked pin.
    pub default: Option<WindowSpec>,
    /// The window for major-version updates, when set.
    pub major: Option<WindowSpec>,
    /// The window for minor-version updates, when set.
    pub minor: Option<WindowSpec>,
    /// The window for patch-version updates, when set.
    pub patch: Option<WindowSpec>,
}

impl ByKind {
    /// Builds a [`ByKind`] that sets only the bare [`default`](ByKind::default) window to `spec`.
    ///
    /// This is the common case where a rule declares a single scalar `min-age` rather than a
    /// per-kind table.
    ///
    /// # Examples
    ///
    /// ```
    /// use cooldown_core::{ByKind, WindowSpec};
    /// use jiff::SignedDuration;
    ///
    /// let window = ByKind::scalar(WindowSpec::MinAge(SignedDuration::from_hours(24 * 7)));
    /// assert!(window.default.is_some());
    /// assert!(window.major.is_none());
    /// ```
    #[must_use]
    pub fn scalar(spec: WindowSpec) -> Self {
        ByKind {
            default: Some(spec),
            ..Default::default()
        }
    }
}

/// A single config rule: a selector and the values it sets.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Rule {
    /// What the rule applies to.
    pub selector: Selector,
    /// The per-kind windows this rule sets.
    pub window: ByKind,
    /// Whether this selector is exempted from the cooldown (an `allow` entry).
    pub allow: bool,
    /// A hard minimum window contributed by this rule (max-clamped across layers).
    pub floor: Option<SignedDuration>,
    /// The highest numeric major this package may adopt.
    pub max_major: Option<u64>,
}

impl Rule {
    /// Builds an empty rule for `selector`: no windows, exemption, floor, or major ceiling.
    ///
    /// Set [`window`](Rule::window), [`allow`](Rule::allow), [`floor`](Rule::floor), and
    /// [`max_major`](Rule::max_major) on the returned value to declare the policy this selector
    /// contributes.
    ///
    /// # Examples
    ///
    /// ```
    /// use cooldown_core::{ByKind, Rule, Selector, WindowSpec};
    /// use jiff::SignedDuration;
    ///
    /// let mut rule = Rule::new(Selector::Default);
    /// rule.window = ByKind::scalar(WindowSpec::MinAge(SignedDuration::from_hours(24 * 14)));
    /// assert!(!rule.allow);
    /// ```
    #[must_use]
    pub fn new(selector: Selector) -> Self {
        Rule {
            selector,
            window: ByKind::default(),
            allow: false,
            floor: None,
            max_major: None,
        }
    }
}

/// One layer of policy from a single origin.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PolicyLayer {
    /// Where this layer's policy came from, which fixes its authority in a [`PolicyStack`].
    pub origin: Origin,
    /// The rules this layer contributes, in declaration order.
    pub rules: Vec<Rule>,
    /// A config layer may set `strict-native`; combined monotonically on the stack.
    pub strict_native: Option<bool>,
    /// The layer's `[advisories]` table, when set; combined per field by
    /// [`resolve_advisory_policy`](crate::advisory::resolve_advisory_policy).
    pub advisories: Option<crate::advisory::AdvisoryPolicy>,
}

impl PolicyLayer {
    /// Builds an empty layer for `origin`: no rules and no `strict-native` setting.
    ///
    /// Push [`Rule`]s onto [`rules`](PolicyLayer::rules) to populate the layer.
    ///
    /// # Examples
    ///
    /// ```
    /// use cooldown_core::{Origin, PolicyLayer, Rule, Selector};
    ///
    /// let mut layer = PolicyLayer::new(Origin::Cli);
    /// layer.rules.push(Rule::new(Selector::Default));
    /// assert_eq!(layer.origin, Origin::Cli);
    /// ```
    #[must_use]
    pub fn new(origin: Origin) -> Self {
        PolicyLayer {
            origin,
            rules: Vec::new(),
            strict_native: None,
            advisories: None,
        }
    }
}

/// The full layered policy for one project, plus the monotone-combined `strict_native`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PolicyStack {
    /// Low → high authority: `[Default, Global, Native, RepoCascade…, Config, Env, Cli]`.
    pub layers: Vec<PolicyLayer>,
    /// `true` if any layer set it (CLI `--no-fail-on-stricter-native` forces it off during loading).
    pub strict_native: bool,
}

/// Whether to resolve the bare window (the locked pin), the effective project default, or a
/// per-kind candidate window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum ResolveKind {
    /// The `check` gate: an already-locked version has no from→to kind, so it uses the bare
    /// `min-age`.
    CurrentPin,
    /// The effective project default window, excluding package selectors.
    ///
    /// Used by `config` to report the policy a project defaults to before a package- or
    /// registry-specific selector narrows it further.
    EffectiveDefault,
    /// An `outdated`/`upgrade` candidate of the given kind.
    Candidate(UpdateKind),
}

/// A resolution query: which package, in which tool/registry/project, for which kind.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct ResolveQuery<'a> {
    /// The tool the package belongs to.
    pub tool: ToolId,
    /// The package name, matched against [`Selector::Package`] globs.
    pub package: &'a str,
    /// The registry serving the package, if known; matched against [`Selector::Registry`].
    pub registry: Option<&'a str>,
    /// The project path, matched against [`Selector::Project`] globs.
    pub project: &'a Utf8Path,
    /// Which window to resolve: the bare pin or a per-kind candidate.
    pub kind: ResolveKind,
}

/// One step of an `explain` derivation.
#[derive(Debug, Clone, serde::Serialize)]
pub struct TraceStep {
    /// The layer that contributed this step.
    pub layer: Origin,
    /// The field being resolved (e.g. `default`, `major`, `floor`, `allow`).
    pub field: String,
    /// The selector of the rule this step came from, if any.
    pub selector: Option<Selector>,
    /// The step's window expressed as a number of days, when applicable.
    pub min_age_days: Option<f64>,
    /// Whether this step won (was applied) rather than merely considered.
    pub applied: bool,
    /// A human-readable explanation of why the step was considered or applied.
    pub note: String,
}

/// The resolved window plus the field-by-field trace `explain` prints.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Resolution {
    /// The window selected for the query.
    pub window: ResolvedWindow,
    /// The field-by-field derivation, in the order `explain` prints it.
    pub trace: Vec<TraceStep>,
}

/// The window selected for a package, with provenance and any floor clamp / exemption.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ResolvedWindow {
    /// The selected window before any floor clamp.
    pub spec: WindowSpec,
    /// The layer+selector that decided the window (or the `allow` rule, when exempt).
    pub decided_by: Origin,
    /// The selector of the rule that decided the window, paired with [`decided_by`](Self::decided_by).
    pub decided_selector: Selector,
    /// The binding (maximum) floor across layers, if any.
    pub floor: Option<SignedDuration>,
    /// The origin of the binding [`floor`](Self::floor), if one applies.
    pub floor_origin: Option<Origin>,
    /// Whether an `allow` entry exempts this package (and bypasses any floor).
    pub exempt: bool,
    /// The origin of the highest-ranked matching `allow` entry, if any matched.
    ///
    /// It is set even when a residual floor keeps [`exempt`](Self::exempt) false, so a reader can
    /// see which `allow` applied but could not lift that floor.
    pub exempt_origin: Option<Origin>,
    /// The advisory that replaced the ordinary window with the security window, when the
    /// `[advisories]` shorten mode applied (the JSON `shortenedBy`, a sibling of `clampedBy` —
    /// a clamp tightens, a shorten loosens; keeping them separate keeps `explain` honest about
    /// which happened).
    ///
    /// `None` for every ordinarily-resolved window.
    pub shortened_by: Option<crate::advisory::AdvisoryId>,
    /// The floor that would still bind if the advisory security window replaced this window.
    ///
    /// `[advisories] bypass-floor = true` is resolved **per floor candidate by exact layer** —
    /// the same mechanism `allow` uses — so a bypass lifts only its own layer's floor and the
    /// largest floor no bypass could lift remains here.
    /// Mirrors [`floor`](Self::floor) when no layer declares a bypass.
    pub advisory_floor: Option<SignedDuration>,
    /// The origin of [`advisory_floor`](Self::advisory_floor), if one remains.
    pub advisory_floor_origin: Option<Origin>,
}

impl ResolvedWindow {
    /// Whether the window is an exemption that stays one: its declared window admits every
    /// release and no positive floor binds.
    ///
    /// A freeze that a zero floor folds into a zero age is no exemption, since it gates again once
    /// the date passes.
    #[must_use]
    pub fn is_exemption(&self, now: Timestamp) -> bool {
        self.spec.is_exemption() && self.effective_spec(now).is_exemption()
    }

    /// The effective cutoff at `now`, applying the floor max-clamp. A release published at or
    /// before this instant is mature. An `allow` is reflected by `spec == Latest` (base = `now`),
    /// so a residual floor it could not bypass still clamps — the floor is never short-circuited.
    #[must_use]
    pub fn cutoff(&self, now: Timestamp) -> Timestamp {
        let base = self.spec.base_cutoff(now);
        match self.floor {
            // A longer floor pushes the cutoff *earlier* (stricter): keep the earliest.
            Some(floor) => base.min(now - floor),
            None => base,
        }
    }

    /// The window's spec with any binding floor folded in, mirroring [`cutoff`](Self::cutoff)'s clamp.
    ///
    /// A longer floor pushes the cutoff earlier (stricter), so the returned spec is never weaker than
    /// cooldown's own gate: a `MinAge` rises to the longer of its age and the floor; a `Latest`
    /// (window = 0) becomes `MinAge(floor)` when a floor still binds; a `Freeze` becomes `MinAge(floor)`
    /// only when the floor's relative cutoff lands earlier than the freeze date, otherwise the absolute
    /// freeze stands. With no binding floor the spec is returned unchanged. This is the spec a
    /// resolver cutoff or native `exclude-newer` is rendered from, so a floor-protected window is never
    /// persisted weaker than [`cutoff`](Self::cutoff) enforces.
    #[must_use]
    pub fn effective_spec(&self, now: Timestamp) -> WindowSpec {
        let Some(floor) = self.floor else {
            return self.spec.clone();
        };
        match &self.spec {
            WindowSpec::MinAge(duration) => WindowSpec::MinAge((*duration).max(floor)),
            WindowSpec::Latest => WindowSpec::MinAge(floor),
            WindowSpec::Freeze(instant) if (now - floor) < *instant => WindowSpec::MinAge(floor),
            WindowSpec::Freeze(instant) => WindowSpec::Freeze(*instant),
        }
    }

    /// The origin of a floor that actually tightened the window at `now`, for the JSON `clampedBy`.
    #[must_use]
    pub fn clamped_by(&self, now: Timestamp) -> Option<&Origin> {
        let floor = self.floor?;
        let base = self.spec.base_cutoff(now);
        if (now - floor) < base {
            self.floor_origin.as_ref()
        } else {
            None
        }
    }

    /// The effective window as a float number of days, for display.
    #[must_use]
    pub fn effective_min_age_days(&self, now: Timestamp) -> f64 {
        let cutoff = self.cutoff(now);
        duration_as_days(since(now, cutoff))
    }

    /// The `minAgeSource` string: `<origin>` or `<origin>:<selector>`.
    #[must_use]
    pub fn source(&self) -> String {
        match self.decided_selector.token() {
            Some(selector) => format!("{}:{selector}", self.decided_by.token()),
            None => self.decided_by.token(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{WindowSpec, window_exclude_newer};
    use jiff::{SignedDuration, Timestamp};

    #[test]
    fn window_exclude_newer_renders_relative_spans() {
        assert_eq!(
            window_exclude_newer(&WindowSpec::MinAge(SignedDuration::from_hours(24 * 14)))
                .as_deref(),
            Some("14 days")
        );
        assert_eq!(
            window_exclude_newer(&WindowSpec::MinAge(SignedDuration::from_hours(36))).as_deref(),
            Some("36 hours")
        );
        assert_eq!(
            window_exclude_newer(&WindowSpec::MinAge(SignedDuration::from_secs(90))).as_deref(),
            Some("90 seconds")
        );
    }

    #[test]
    fn window_exclude_newer_uses_singular_for_one() {
        assert_eq!(
            window_exclude_newer(&WindowSpec::MinAge(SignedDuration::from_hours(24))).as_deref(),
            Some("1 day")
        );
    }

    #[test]
    fn window_exclude_newer_maps_empty_windows_to_none() {
        assert_eq!(
            window_exclude_newer(&WindowSpec::MinAge(SignedDuration::ZERO)),
            None
        );
        assert_eq!(window_exclude_newer(&WindowSpec::Latest), None);
    }

    #[test]
    fn window_exclude_newer_renders_freeze_as_rfc3339() {
        let instant: Timestamp = "2026-06-01T00:00:00Z".parse().expect("timestamp");
        assert_eq!(
            window_exclude_newer(&WindowSpec::Freeze(instant)).as_deref(),
            Some("2026-06-01T00:00:00Z")
        );
    }
}
