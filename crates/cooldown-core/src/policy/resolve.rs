use super::model::{
    ByKind, Origin, PolicyLayer, Resolution, ResolveKind, ResolveQuery, ResolvedWindow, Rule,
    RuleRank, Selector, TraceStep, WindowSpec,
};
use crate::duration::duration_as_days;
use jiff::{SignedDuration, Timestamp};

/// Where a rule sits in the stack, which identifies it even among duplicate declarations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RulePosition {
    layer_index: usize,
    rule_index: usize,
}

/// The authority-first winner among the matching rules that set one field.
struct RankedPick<'a, T> {
    position: RulePosition,
    rank: RuleRank<'a>,
    origin: &'a Origin,
    selector: &'a Selector,
    value: T,
}

/// Finds the authority-first winner among the rules that match `query` and set the field `extract`
/// reads: the highest [`RuleRank`], keeping the first of identically ranked rules.
///
/// Only rules that set the field compete, so each field is decided on its own.
fn pick_ranked<'a, T>(
    layers: &'a [PolicyLayer],
    query: &ResolveQuery<'_>,
    extract: impl Fn(&'a Rule) -> Option<T>,
) -> Option<RankedPick<'a, T>> {
    let mut best: Option<RankedPick<'a, T>> = None;
    for (layer_index, layer) in layers.iter().enumerate() {
        for (rule_index, rule) in layer.rules.iter().enumerate() {
            if !rule.selector.matches(query) {
                continue;
            }
            let Some(value) = extract(rule) else {
                continue;
            };
            let rank = RuleRank::of(layer_index, &rule.selector);
            if best.as_ref().is_none_or(|best| rank > best.rank) {
                best = Some(RankedPick {
                    position: RulePosition {
                        layer_index,
                        rule_index,
                    },
                    rank,
                    origin: &layer.origin,
                    selector: &rule.selector,
                    value,
                });
            }
        }
    }
    best
}

/// A field pick: which rule won for one window field.
struct FieldPick {
    /// The winning rule, or `None` for the built-in safety net no rule declares.
    position: Option<RulePosition>,
    origin: Origin,
    selector: Selector,
    spec: WindowSpec,
}

fn field_for_kind(kind: ResolveKind) -> fn(&ByKind) -> Option<&WindowSpec> {
    match kind {
        ResolveKind::CurrentPin | ResolveKind::EffectiveDefault => {
            |by_kind| by_kind.default.as_ref()
        }
        ResolveKind::Candidate(crate::model::UpdateKind::Major) => |by_kind| by_kind.major.as_ref(),
        ResolveKind::Candidate(crate::model::UpdateKind::Minor) => |by_kind| by_kind.minor.as_ref(),
        ResolveKind::Candidate(crate::model::UpdateKind::Patch) => |by_kind| by_kind.patch.as_ref(),
    }
}

fn field_name(kind: ResolveKind) -> &'static str {
    match kind {
        ResolveKind::CurrentPin | ResolveKind::EffectiveDefault => "default",
        ResolveKind::Candidate(crate::model::UpdateKind::Major) => "major",
        ResolveKind::Candidate(crate::model::UpdateKind::Minor) => "minor",
        ResolveKind::Candidate(crate::model::UpdateKind::Patch) => "patch",
    }
}

fn min_age_days_of(spec: &WindowSpec, now: Timestamp) -> f64 {
    match spec {
        WindowSpec::MinAge(duration) => duration_as_days(*duration),
        WindowSpec::Latest => 0.0,
        WindowSpec::Freeze(timestamp) => duration_as_days(crate::duration::since(now, *timestamp)),
    }
}

/// Resolves the effective window for `query` against `layers`, with a full derivation trace.
///
/// Each field is combined by its own rule: `min-age` (and the per-kind windows) is
/// **authority-first** — the highest layer that sets it wins, tie-broken within the layer by
/// selector specificity and then by the selector's pattern, with a per-kind fall-through to the
/// bare `default`; `max-major` uses the same authority-first ordering; `floor` is **max-clamped**
/// across layers; and `allow` is a floor-aware **union** that zeroes an ordinary window but
/// bypasses a floor only when it is co-declared in that floor's layer or is an audited env/CLI
/// override.
/// The returned [`Resolution::trace`] records every rule considered and marks the one that
/// applied.
///
/// Within a layer, equally specific package or project rules are ordered by their pattern: a
/// literal beats any glob, a glob with a longer literal prefix (the characters before its first
/// `*`, `?`, `[`, `]`, `{`, `}` or `\`) beats one with a shorter prefix, and between equal prefixes
/// the pattern whose text is smaller in plain code-point order wins.
/// So `@corp/ui` beats `@corp/ui*`, which beats `@corp/*`, and for `@corp/ui-plugin` the scope
/// rule `@corp/ui*` also beats the suffix rule `*-plugin`.
/// The order depends only on the selectors, never on the order rules are declared in, and the
/// first of several identical selectors wins.
/// An exemption reports the highest-ranked matching `allow` under the same order, so reordering an
/// `allow` list never changes the reported source.
/// Each authority-first field is ranked among only the matching rules that set it, so a winner
/// for one field decides nothing about another, except that a freeze also holds for the update
/// kinds whose own window ranks below it.
///
/// `layers` are expected low → high authority. If no layer sets the resolved field (e.g. the
/// caller omitted the built-in `Default` layer), a 7-day `min-age` safety net is used.
///
/// # Examples
///
/// ```
/// use cooldown_core::{
///     ByKind, ToolId, Origin, PolicyLayer, ResolveKind, ResolveQuery, Rule, Selector,
///     WindowSpec, resolve,
/// };
/// use camino::Utf8Path;
/// use jiff::{SignedDuration, Timestamp};
///
/// let mut layer = PolicyLayer::new(Origin::Cli);
/// let mut rule = Rule::new(Selector::Default);
/// rule.window = ByKind::scalar(WindowSpec::MinAge(SignedDuration::from_hours(24 * 14)));
/// layer.rules.push(rule);
///
/// let now: Timestamp = "2026-01-15T00:00:00Z".parse()?;
/// let query = ResolveQuery {
///     tool: ToolId("cargo"),
///     package: "serde",
///     registry: None,
///     project: Utf8Path::new("."),
///     kind: ResolveKind::CurrentPin,
/// };
///
/// let resolution = resolve(&[layer], &query, now);
/// assert_eq!(resolution.window.decided_by, Origin::Cli);
/// assert!((resolution.window.effective_min_age_days(now) - 14.0).abs() < 1e-9);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[must_use]
pub fn resolve(layers: &[PolicyLayer], query: &ResolveQuery<'_>, now: Timestamp) -> Resolution {
    let mut trace: Vec<TraceStep> = Vec::new();
    let pick = pick_window(layers, query, now, &mut trace);
    trace_max_major(layers, query, &mut trace);
    let floors = collect_floor_candidates(layers, query, &mut trace);
    let allow = resolve_allows(layers, query, &floors, &mut trace);

    // An `allow` reflects as `spec = Latest` (base cutoff = now); a residual floor it could not
    // bypass still clamps. Fully exempt only when no residual floor remains.
    let spec = if allow.matched {
        WindowSpec::Latest
    } else {
        pick.spec.clone()
    };
    let exempt = allow.matched && allow.effective_floor.is_none();
    let (floor_duration, floor_origin) = match &allow.effective_floor {
        Some(floor) => (Some(floor.duration), Some(floor.origin.clone())),
        None => (None, None),
    };
    let advisory_floor = resolve_advisory_floor(layers, &allow.residual_floors, &mut trace);
    // Provenance: when an allow applied, point at the highest-ranked matching allow (layer, then
    // selector specificity and pattern), first wins on ties; else the pick.
    let (decided_by, decided_selector, exempt_origin) = match allow.provenance {
        Some((origin, selector)) => (origin.clone(), selector, Some(origin)),
        None => (pick.origin.clone(), pick.selector.clone(), None),
    };

    let window = ResolvedWindow {
        spec,
        decided_by,
        decided_selector,
        floor: floor_duration,
        floor_origin,
        exempt,
        exempt_origin,
        // Only the advisory shorten mode ever sets this, downstream of ordinary resolution.
        shortened_by: None,
        advisory_floor: advisory_floor.as_ref().map(|floor| floor.duration),
        advisory_floor_origin: advisory_floor.map(|floor| floor.origin),
    };

    let resolution = Resolution { window, trace };
    crate::trace::Event::PolicyResolved {
        query,
        evaluation_at: now,
        resolution: &resolution,
    }
    .emit();
    resolution
}

/// The floor that would still clamp the advisory *security* window: `bypass-floor` is resolved
/// against every residual floor candidate **by exact layer** — the same per-candidate mechanism
/// `allow` uses — so a repo bypass co-declared with a repo floor still cannot escape a separate
/// org (global) floor, and one repo-cascade file cannot lift another cascade file's floor.
///
/// `advisories.bypass-floor` is traced *here* rather than during
/// [`resolve_advisory_policy`](crate::resolve_advisory_policy), because only this pass knows
/// what a declaration actually did: a bypass that lifts no floor of its own layer changed
/// nothing, however the rest of the stack resolved.
fn resolve_advisory_floor(
    layers: &[PolicyLayer],
    residual_floors: &[FloorCandidate],
    trace: &mut Vec<TraceStep>,
) -> Option<FloorCandidate> {
    let bypass_declared = |layer_index: usize| -> bool {
        layers.get(layer_index).is_some_and(|layer| {
            layer
                .advisories
                .as_ref()
                .is_some_and(|advisories| advisories.bypass_floor == Some(true))
        })
    };
    // One step per floor candidate the declaration lifts, not one per layer: a layer can declare
    // several matching floors (a bare `floor` beside a `[package."x"] floor`), and a single step
    // could name only one of their durations.
    for (layer_index, layer) in layers.iter().enumerate() {
        if !bypass_declared(layer_index) {
            continue;
        }
        let mut lifted = residual_floors
            .iter()
            .filter(|floor| floor.layer_index == layer_index)
            .peekable();
        if lifted.peek().is_none() {
            trace.push(TraceStep {
                layer: layer.origin.clone(),
                field: "advisories.bypass-floor".into(),
                selector: None,
                min_age_days: None,
                applied: false,
                // Not necessarily "declares no floor": an `allow` in this layer may already have
                // removed the one it declared, leaving this nothing to lift either way.
                note: "bypass-floor = true considered; no residual floor of this layer remains \
                       for it to lift"
                    .into(),
            });
            continue;
        }
        for floor in lifted {
            trace.push(TraceStep {
                layer: layer.origin.clone(),
                field: "advisories.bypass-floor".into(),
                selector: Some(floor.selector.clone()),
                min_age_days: Some(duration_as_days(floor.duration)),
                applied: true,
                note: "bypass-floor = true lifts this floor for the security window only".into(),
            });
        }
    }
    residual_floors
        .iter()
        .filter(|floor| !bypass_declared(floor.layer_index))
        .max_by(|a, b| (a.duration, a.layer_index).cmp(&(b.duration, b.layer_index)))
        .cloned()
}

/// The effective resolution window of every package a literal `package` selector names for
/// `target`, keyed by the selector's name.
///
/// This feeds a tool's own per-package resolver cutoff (uv's `exclude-newer-package`), so a
/// package-level `min-age`, `freeze`, `floor`, `latest`, or `allow` reaches the native resolver
/// instead of only cooldown's gate.
/// Each name resolves exactly as [`resolve`] resolves a locked pin of that package from
/// `registry` in `project` ([`ResolveKind::CurrentPin`]), with any binding floor folded in via
/// [`ResolvedWindow::effective_spec`].
/// `registry` is the one every package of the tool carries
/// ([`ToolWrite::policy_registry`](crate::ToolWrite::policy_registry)), so a `[registry."…"]`
/// floor binds each package window as it binds cooldown's own gate.
///
/// Every literal name is listed, including one whose window equals the project default: an
/// explicit entry overrides a per-package value the tool may inherit from its own config.
/// Glob patterns (`types-*`) are skipped because they name no single package a native
/// per-package table can key.
/// The name is the selector's raw text; the caller decides whether it is a valid package name
/// for its tool.
#[must_use]
pub fn package_windows(
    layers: &[PolicyLayer],
    target: crate::model::ToolId,
    registry: Option<&str>,
    project: &camino::Utf8Path,
    now: Timestamp,
) -> std::collections::BTreeMap<String, WindowSpec> {
    let mut windows = std::collections::BTreeMap::new();
    let names = layers
        .iter()
        .flat_map(|layer| &layer.rules)
        .filter_map(|rule| match &rule.selector {
            Selector::Package { glob, tool } if tool.is_none_or(|tool| tool == target) => {
                glob.is_literal().then(|| glob.raw())
            }
            _ => None,
        });
    for name in names {
        if windows.contains_key(name) {
            continue;
        }
        let query = ResolveQuery {
            tool: target,
            package: name,
            registry,
            project,
            kind: ResolveKind::CurrentPin,
        };
        let window = resolve(layers, &query, now).window.effective_spec(now);
        windows.insert(name.to_string(), window);
    }
    windows
}

/// The authority-first `max-major` result for a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaxMajorPick {
    /// The inclusive numeric major ceiling.
    pub limit: u64,
    /// The winning policy layer.
    pub origin: Origin,
    /// The winning selector within that layer.
    pub selector: Selector,
}

#[derive(Debug, Clone)]
struct IndexedMaxMajorPick {
    pick: MaxMajorPick,
    position: RulePosition,
}

fn pick_max_major(layers: &[PolicyLayer], query: &ResolveQuery<'_>) -> Option<IndexedMaxMajorPick> {
    pick_ranked(layers, query, |rule| rule.max_major).map(|pick| IndexedMaxMajorPick {
        pick: MaxMajorPick {
            limit: pick.value,
            origin: pick.origin.clone(),
            selector: pick.selector.clone(),
        },
        position: pick.position,
    })
}

/// Resolves the inclusive package `max-major` ceiling by layer authority, then specificity, then
/// pattern, exactly as [`resolve`] orders the window fields.
#[must_use]
pub fn resolve_max_major(layers: &[PolicyLayer], query: &ResolveQuery<'_>) -> Option<MaxMajorPick> {
    pick_max_major(layers, query).map(|pick| pick.pick)
}

fn trace_max_major(layers: &[PolicyLayer], query: &ResolveQuery<'_>, trace: &mut Vec<TraceStep>) {
    let winner = pick_max_major(layers, query);
    for (layer_index, layer) in layers.iter().enumerate() {
        for (rule_index, rule) in layer.rules.iter().enumerate() {
            let Some(limit) = rule.max_major else {
                continue;
            };
            if !rule.selector.matches(query) {
                continue;
            }
            let position = RulePosition {
                layer_index,
                rule_index,
            };
            let applied = winner
                .as_ref()
                .is_some_and(|winner| winner.position == position);
            trace.push(TraceStep {
                layer: layer.origin.clone(),
                field: "max-major".to_string(),
                selector: Some(rule.selector.clone()),
                min_age_days: None,
                applied,
                note: if applied {
                    format!("selected inclusive major ceiling {limit}")
                } else {
                    format!("considered inclusive major ceiling {limit}")
                },
            });
        }
    }
}

/// Picks the authority-first window field for `query` and traces every rule considered.
///
/// `min-age` (and the per-kind windows) is authority-first: the highest layer that sets it wins,
/// tie-broken within the layer by selector specificity and then by the selector's pattern, with a
/// per-kind fall-through to the bare `default`.
/// The requested kind is searched across every layer before the fall-through, so a rule that sets
/// only the bare window never hides another rule's per-kind window.
/// A freeze is no age that a kind could shorten but one cutoff for every kind, so where it is the
/// bare window that applies, it gives way only to a per-kind window of a higher-ranked rule.
/// The built-in `Default` layer always sets `default = 7d`, so a pick effectively always exists;
/// if a caller omits that layer, a 7-day safety net is used.
fn pick_window(
    layers: &[PolicyLayer],
    query: &ResolveQuery<'_>,
    now: Timestamp,
    trace: &mut Vec<TraceStep>,
) -> FieldPick {
    let kind_pick = pick_ranked(layers, query, |rule| {
        field_for_kind(query.kind)(&rule.window)
    });
    let default_pick = pick_ranked(layers, query, |rule| rule.window.default.as_ref());
    let outranked_by_freeze = match (&kind_pick, &default_pick) {
        (Some(kind), Some(default)) => {
            matches!(default.value, WindowSpec::Freeze(_)) && default.rank > kind.rank
        }
        _ => false,
    };
    let used_default = matches!(query.kind, ResolveKind::Candidate(_))
        && (kind_pick.is_none() || outranked_by_freeze);
    let winner = if used_default {
        default_pick
    } else {
        kind_pick
    };
    let pick = winner.map_or_else(
        || FieldPick {
            position: None,
            origin: Origin::Default,
            selector: Selector::Default,
            spec: WindowSpec::MinAge(SignedDuration::from_hours(24 * 7)),
        },
        |pick| FieldPick {
            position: Some(pick.position),
            origin: pick.origin.clone(),
            selector: pick.selector.clone(),
            spec: pick.value.clone(),
        },
    );

    // Trace every rule that set the requested field or the bare window it gave way to, marking the
    // winner by its position so that one of several identical declarations is marked, not all.
    let bare = used_default.then_some(ResolveKind::CurrentPin);
    let resolved_field = bare.unwrap_or(query.kind);
    for (layer_index, layer) in layers.iter().enumerate() {
        for (rule_index, rule) in layer.rules.iter().enumerate() {
            if !rule.selector.matches(query) {
                continue;
            }
            for field in std::iter::once(query.kind).chain(bare) {
                let Some(spec) = field_for_kind(field)(&rule.window) else {
                    continue;
                };
                let position = RulePosition {
                    layer_index,
                    rule_index,
                };
                let is_winner = pick.position == Some(position) && field == resolved_field;
                trace.push(TraceStep {
                    layer: layer.origin.clone(),
                    field: field_name(field).to_string(),
                    selector: Some(rule.selector.clone()),
                    min_age_days: Some(min_age_days_of(spec, now)),
                    applied: is_winner,
                    note: if is_winner {
                        "selected (highest layer, then most specific selector and pattern)".into()
                    } else {
                        "considered".into()
                    },
                });
            }
        }
    }
    if used_default {
        trace.push(TraceStep {
            layer: pick.origin.clone(),
            field: field_name(query.kind).to_string(),
            selector: None,
            min_age_days: None,
            applied: false,
            note: if outranked_by_freeze {
                format!(
                    "the freeze outranks every `{}` window and applies to all updates",
                    field_name(query.kind)
                )
            } else {
                format!(
                    "no rule set the `{}` window; fell through to the bare `min-age`",
                    field_name(query.kind)
                )
            },
        });
    }
    pick
}

/// One matching `floor` rule: the floor duration plus the declaring layer, which decides whether
/// an `allow` can bypass it (only a same-layer or audited env/CLI allow can).
#[derive(Debug, Clone)]
struct FloorCandidate {
    /// Index of the declaring layer in the resolution stack.
    layer_index: usize,
    /// The floor's minimum-age duration.
    duration: SignedDuration,
    /// The declaring layer's origin, for attribution.
    origin: Origin,
    /// The rule's selector, so a trace step can name *which* of a layer's floors it means.
    selector: Selector,
}

/// Collects every matching `floor` rule, tracing each as a floor candidate.
fn collect_floor_candidates(
    layers: &[PolicyLayer],
    query: &ResolveQuery<'_>,
    trace: &mut Vec<TraceStep>,
) -> Vec<FloorCandidate> {
    let mut floors: Vec<FloorCandidate> = Vec::new();
    for (layer_index, layer) in layers.iter().enumerate() {
        for rule in &layer.rules {
            if !rule.selector.matches(query) {
                continue;
            }
            if let Some(floor) = rule.floor {
                trace.push(TraceStep {
                    layer: layer.origin.clone(),
                    field: "floor".into(),
                    selector: Some(rule.selector.clone()),
                    min_age_days: Some(duration_as_days(floor)),
                    applied: false,
                    note: "floor candidate".into(),
                });
                floors.push(FloorCandidate {
                    layer_index,
                    duration: floor,
                    origin: layer.origin.clone(),
                    selector: rule.selector.clone(),
                });
            }
        }
    }
    floors
}

/// The outcome of applying `allow` exemptions: whether any matched, the residual binding floor (if
/// any), and the provenance used to attribute the decision.
/// The provenance is the highest-ranked matching allow (layer, then selector specificity and
/// pattern); the first wins on ties.
struct AllowOutcome {
    matched: bool,
    effective_floor: Option<FloorCandidate>,
    /// Every floor the matched allows could *not* bypass
    /// ([`effective_floor`](Self::effective_floor) is their maximum).
    ///
    /// The advisory `bypass-floor` interaction resolves against this full list, again per
    /// candidate, so lifting one layer's floor never erases another layer's.
    residual_floors: Vec<FloorCandidate>,
    provenance: Option<(Origin, Selector)>,
}

/// Accumulates `allow` exemptions, resolves the residual binding floor, and traces each allow plus
/// the floor that survives.
///
/// The floor-bypass rule is the security-load-bearing part: an `allow` always zeroes an ordinary
/// window, but it bypasses a *floor* only when it is the audited invocation override (env/CLI) or it
/// is **co-declared in the same layer** as that floor. Crucially this is decided PER FLOOR, not
/// against a single max-clamped binding floor — so a repo `allow` co-declared with a repo floor
/// still cannot escape a *separate* org (global) floor in a different layer; that residual floor
/// remains and clamps the window.
fn resolve_allows(
    layers: &[PolicyLayer],
    query: &ResolveQuery<'_>,
    floors: &[FloorCandidate],
    trace: &mut Vec<TraceStep>,
) -> AllowOutcome {
    let mut allows: Vec<(usize, Origin, Selector)> = Vec::new();
    for (layer_index, layer) in layers.iter().enumerate() {
        for rule in &layer.rules {
            if rule.selector.matches(query) && rule.allow {
                allows.push((layer_index, layer.origin.clone(), rule.selector.clone()));
            }
        }
    }
    let allow_matched = !allows.is_empty();
    let has_env_cli_allow = allows
        .iter()
        .any(|(_, origin, _)| matches!(origin, Origin::Env | Origin::Cli));
    let allow_layers: std::collections::HashSet<usize> = allows
        .iter()
        .map(|(layer_index, ..)| *layer_index)
        .collect();

    // A floor is bypassed only by an allow in its own layer or an audited env/CLI allow.
    let bypassed = |floor_layer_index: usize| -> bool {
        allow_matched && (has_env_cli_allow || allow_layers.contains(&floor_layer_index))
    };
    let residual_floors: Vec<FloorCandidate> = floors
        .iter()
        .filter(|floor| !bypassed(floor.layer_index))
        .cloned()
        .collect();
    let effective_floor = residual_floors
        .iter()
        .max_by(|a, b| (a.duration, a.layer_index).cmp(&(b.duration, b.layer_index)))
        .cloned();

    for (layer_index, origin, selector) in &allows {
        let note = if has_env_cli_allow {
            "exemption applies (audited env/CLI override bypasses all floors)"
        } else {
            "exemption zeroes the window; floors in other layers still bind (residual)"
        };
        trace.push(TraceStep {
            layer: origin.clone(),
            field: "allow".into(),
            selector: Some(selector.clone()),
            min_age_days: Some(0.0),
            applied: true,
            note: format!("{note} [layer {layer_index}]"),
        });
    }

    if let Some(floor) = &effective_floor {
        trace.push(TraceStep {
            layer: floor.origin.clone(),
            field: "floor".into(),
            selector: None,
            min_age_days: Some(duration_as_days(floor.duration)),
            applied: true,
            note: if allow_matched {
                "residual floor (not bypassable by the matched allow)".into()
            } else {
                "binding floor (maximum across layers)".into()
            },
        });
    }

    // Reporting the highest-ranked matching allow keeps the source independent of list order.
    // The bypass decision above already counted every matching allow, so ranking changes only the
    // attribution.
    let provenance = pick_ranked(layers, query, |rule| rule.allow.then_some(()))
        .map(|pick| (pick.origin.clone(), pick.selector.clone()));
    AllowOutcome {
        matched: allow_matched,
        effective_floor,
        residual_floors,
        provenance,
    }
}

#[cfg(test)]
mod tests {
    use super::package_windows;
    use crate::model::ToolId;
    use crate::{ByKind, Origin, PatternGlob, PolicyLayer, Rule, Selector, WindowSpec};
    use camino::Utf8Path;
    use jiff::{SignedDuration, Timestamp};

    const UV: ToolId = ToolId("uv");
    /// The registry the uv adapter tags every package with.
    const PYPI: &str = "pypi";

    fn days(count: i64) -> WindowSpec {
        WindowSpec::MinAge(SignedDuration::from_hours(24 * count))
    }

    fn rule(selector: Selector, window: Option<WindowSpec>) -> Rule {
        let mut rule = Rule::new(selector);
        if let Some(window) = window {
            rule.window = ByKind::scalar(window);
        }
        rule
    }

    fn package(glob: &str, tool: Option<ToolId>) -> Selector {
        Selector::Package {
            glob: PatternGlob::new(glob).expect("glob"),
            tool,
        }
    }

    fn now() -> Timestamp {
        "2026-10-21T00:00:00Z".parse().expect("timestamp")
    }

    /// The issue's policy: a 14-day default with a tool-qualified `0d` exemption, plus a global
    /// package rule that also applies to uv and one qualified for another tool that does not.
    #[test]
    fn lists_every_literal_package_rule_that_applies_to_the_tool() {
        let mut layer = PolicyLayer::new(Origin::Repo("cooldown.toml".into()));
        layer.rules.push(rule(Selector::Default, Some(days(14))));
        layer
            .rules
            .push(rule(package("onnxruntime", Some(UV)), Some(days(0))));
        layer
            .rules
            .push(rule(package("numpy", None), Some(days(30))));
        layer
            .rules
            .push(rule(package("ort", Some(ToolId("cargo"))), Some(days(0))));

        let windows = package_windows(&[layer], UV, Some(PYPI), Utf8Path::new("."), now());

        // The exemption and the stricter global rule both reach uv; the cargo-only rule does not.
        assert_eq!(
            windows.into_iter().collect::<Vec<_>>(),
            [
                ("numpy".to_string(), days(30)),
                ("onnxruntime".to_string(), days(0)),
            ]
        );
    }

    /// Glob selectors name no single package a native per-package table can key, so they are
    /// skipped, while a rule whose window only matches the default is still listed so it can
    /// override an inherited native entry.
    #[test]
    fn skips_globs_and_keeps_default_valued_names() {
        let mut layer = PolicyLayer::new(Origin::Repo("cooldown.toml".into()));
        layer.rules.push(rule(Selector::Default, Some(days(14))));
        layer
            .rules
            .push(rule(package("types-*", None), Some(days(0))));
        layer
            .rules
            .push(rule(package("httpx", None), Some(days(14))));

        let windows = package_windows(&[layer], UV, Some(PYPI), Utf8Path::new("."), now());

        assert_eq!(
            windows.into_iter().collect::<Vec<_>>(),
            [("httpx".to_string(), days(14))]
        );
    }

    /// Each name resolves through the full cascade: a higher layer's default outranks a lower
    /// layer's package rule, an `allow` exempts, and a floor in another layer still clamps it.
    #[test]
    fn resolves_each_name_through_the_whole_cascade() {
        let mut global = PolicyLayer::new(Origin::Global);
        global
            .rules
            .push(rule(package("outranked", None), Some(days(0))));
        let mut floor = rule(package("floored", None), None);
        floor.floor = Some(SignedDuration::from_hours(24 * 3));
        global.rules.push(floor);

        let mut repo = PolicyLayer::new(Origin::Repo("cooldown.toml".into()));
        repo.rules.push(rule(Selector::Default, Some(days(14))));
        let mut allowed = rule(package("allowed", None), None);
        allowed.allow = true;
        repo.rules.push(allowed);
        let mut floored = rule(package("floored", None), None);
        floored.allow = true;
        repo.rules.push(floored);

        let windows = package_windows(&[global, repo], UV, Some(PYPI), Utf8Path::new("."), now());

        // The repo default is a higher layer than the global package rule, so it wins.
        assert_eq!(windows.get("outranked"), Some(&days(14)));
        // An allow with no binding floor exempts the package outright.
        assert_eq!(windows.get("allowed"), Some(&WindowSpec::Latest));
        // The global floor survives the repo allow, which is declared in another layer.
        assert_eq!(windows.get("floored"), Some(&days(3)));
    }

    /// Every uv package is a `pypi` package, so a `pypi` floor binds a named package's shorter
    /// window just as it binds cooldown's own gate, while a floor for another registry does not.
    #[test]
    fn a_floor_of_the_tools_registry_binds_every_package_window() {
        let mut layer = PolicyLayer::new(Origin::Repo("cooldown.toml".into()));
        layer.rules.push(rule(Selector::Default, Some(days(14))));
        let mut pypi = rule(Selector::Registry(PYPI.to_string()), None);
        pypi.floor = Some(SignedDuration::from_hours(24 * 30));
        layer.rules.push(pypi);
        let mut other = rule(Selector::Registry("npm".to_string()), None);
        other.floor = Some(SignedDuration::from_hours(24 * 60));
        layer.rules.push(other);
        layer
            .rules
            .push(rule(package("requests", None), Some(days(7))));

        let windows = package_windows(&[layer], UV, Some(PYPI), Utf8Path::new("."), now());

        assert_eq!(windows.get("requests"), Some(&days(30)));
    }
}
