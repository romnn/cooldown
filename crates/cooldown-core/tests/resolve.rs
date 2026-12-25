//! The precedence-matrix suite: layer × selector × field, including the floor max-clamp and the
//! allow-vs-floor security rule. These pin authority-first resolution by example.

mod common;
use common::*;
use cooldown_core::*;
use indoc::{formatdoc, indoc};

use camino::{Utf8Path, Utf8PathBuf};
use jiff::SignedDuration;

fn days(n: i64) -> SignedDuration {
    SignedDuration::from_hours(24 * n)
}

fn repo(toml: &str) -> PolicyLayer {
    layer(toml, Origin::Repo(Utf8PathBuf::from("cooldown.toml")))
}
fn repo_at(path: &str, toml: &str) -> PolicyLayer {
    layer(toml, Origin::Repo(Utf8PathBuf::from(path)))
}
fn global(toml: &str) -> PolicyLayer {
    layer(toml, Origin::Global)
}
fn native(toml: &str) -> PolicyLayer {
    layer(toml, Origin::Native)
}
fn cli(toml: &str) -> PolicyLayer {
    layer(toml, Origin::Cli)
}

fn q<'a>(pkg: &'a str, project: &'a Utf8Path, kind: ResolveKind) -> ResolveQuery<'a> {
    ResolveQuery {
        tool: GO,
        package: pkg,
        registry: None,
        project,
        kind,
    }
}

fn win(layers: &[PolicyLayer], pkg: &str, kind: ResolveKind) -> ResolvedWindow {
    let proj = Utf8PathBuf::from(".");
    resolve(layers, &q(pkg, &proj, kind), now()).window
}

fn effective_default(layers: &[PolicyLayer]) -> ResolvedWindow {
    let proj = Utf8PathBuf::from(".");
    resolve(
        layers,
        &ResolveQuery {
            tool: GO,
            package: "",
            registry: None,
            project: Utf8Path::new(proj.as_str()),
            kind: ResolveKind::EffectiveDefault,
        },
        now(),
    )
    .window
}

/// The plan's worked example: a global, *specific* `[package."left-pad"] = 30d` LOSES to a repo,
/// *general* top-level `min-age = 14d`. Layer dominates selector.
#[test]
fn authority_first_layer_dominates_selector() {
    let layers = vec![
        config::builtin_default_layer(),
        global(indoc! {r#"
            [package."left-pad"]
            min-age = "30d""#}),
        repo(r#"min-age = "14d""#),
    ];
    let w = win(&layers, "left-pad", ResolveKind::CurrentPin);
    assert_eq!(w.spec, WindowSpec::MinAge(days(14)));
    assert_eq!(
        w.decided_by,
        Origin::Repo(Utf8PathBuf::from("cooldown.toml"))
    );
}

/// Within one layer, the most specific selector wins.
#[test]
fn within_layer_specificity_breaks_tie() {
    let layers = vec![
        config::builtin_default_layer(),
        repo(indoc! {r#"
            min-age = "14d"
            [package."left-pad"]
            min-age = "30d""#}),
    ];
    assert_eq!(
        win(&layers, "left-pad", ResolveKind::CurrentPin).spec,
        WindowSpec::MinAge(days(30))
    );
    assert_eq!(
        win(&layers, "other", ResolveKind::CurrentPin).spec,
        WindowSpec::MinAge(days(14))
    );
}

#[test]
fn tool_scoped_package_rules_resolve_independently() {
    let layer = repo(indoc! {r#"
        [tool.go.package."shared"]
        max-major = 2

        [tool.cargo.package."shared"]
        max-major = 5
    "#});
    let project = Utf8Path::new(".");
    let go = ResolveQuery {
        tool: GO,
        package: "shared",
        registry: None,
        project,
        kind: ResolveKind::CurrentPin,
    };
    let cargo = ResolveQuery {
        tool: ToolId("cargo"),
        ..go
    };

    let go_pick = resolve_max_major(std::slice::from_ref(&layer), &go).expect("go ceiling");
    let cargo_pick = resolve_max_major(&[layer], &cargo).expect("cargo ceiling");
    assert_eq!(go_pick.limit, 2);
    assert_eq!(cargo_pick.limit, 5);
    assert_eq!(go_pick.selector.specificity(), 5);
    assert_eq!(
        go_pick.selector.token().as_deref(),
        Some("package=go:shared")
    );
}

#[test]
fn max_major_is_authority_first_then_specificity() {
    let layers = vec![
        global(
            r#"
            [tool.go.package."widget"]
            max-major = 3
            "#,
        ),
        repo(
            r#"
            [package."*"]
            max-major = 6

            [tool.go.package."widget"]
            max-major = 5
            "#,
        ),
    ];
    let query = q("widget", Utf8Path::new("."), ResolveKind::CurrentPin);
    let pick = resolve_max_major(&layers, &query).expect("ceiling");
    assert_eq!(pick.limit, 5, "repo authority wins, then tool specificity");
    std::assert_matches!(pick.origin, Origin::Repo(_));

    let resolution = resolve(&layers, &query, now());
    let applied = resolution
        .trace
        .iter()
        .find(|step| step.field == "max-major" && step.applied)
        .expect("max-major trace winner");
    assert!(applied.note.contains('5'));
}

#[test]
fn max_major_trace_marks_exactly_one_duplicate_selector_as_applied() {
    let mut layer = PolicyLayer::new(Origin::Repo(Utf8PathBuf::from("cooldown.toml")));
    for limit in [2, 3] {
        let mut rule = Rule::new(Selector::Package {
            glob: PatternGlob::new("widget").expect("glob"),
            tool: Some(GO),
        });
        rule.max_major = Some(limit);
        layer.rules.push(rule);
    }
    let query = q("widget", Utf8Path::new("."), ResolveKind::CurrentPin);

    let resolution = resolve(std::slice::from_ref(&layer), &query, now());
    let applied: Vec<_> = resolution
        .trace
        .iter()
        .filter(|step| step.field == "max-major" && step.applied)
        .collect();

    assert_eq!(
        resolve_max_major(&[layer], &query).map(|pick| pick.limit),
        Some(2)
    );
    assert_eq!(applied.len(), 1);
    assert!(applied[0].note.contains('2'));
}

#[test]
fn max_major_and_nested_packages_are_rejected_outside_package_rules() {
    for config in [
        "max-major = 5",
        indoc! {"
            [tool.go]
            max-major = 5"},
        indoc! {"
            [registry.crates.package.foo]
            max-major = 5"},
        indoc! {r#"
            [project.".".package.foo]
            max-major = 5"#},
    ] {
        let error = config::parse_config(config, Origin::Global).expect_err("invalid config");
        let message = error.to_string();
        assert!(
            message.contains("max-major")
                || message.contains("nested `package` tables are only supported under [tool.*]"),
            "unexpected error: {message}"
        );
    }
}

#[test]
fn non_tool_selectors_reject_misplaced_exclude_lists_with_a_location_hint() {
    for table in ["package.foo", "registry.example", r#"project.".""#] {
        for key in ["exclude-folders", "exclude-packages"] {
            let config = formatdoc! {r#"
                [{table}]
                {key} = ["ignored"]"#};
            let error = config::ConfigDocument::parse(&config, &Origin::Global)
                .expect_err("invalid config");
            let message = error.to_string();
            assert!(message.contains(key), "unexpected error: {message}");
            assert!(
                message.contains("exclusion lists live under [tool.*]"),
                "unexpected error: {message}"
            );
        }
    }
}

/// `repo > native > global > default` for `min-age`.
#[test]
fn layer_authority_order() {
    let base = vec![
        config::builtin_default_layer(),
        global(r#"min-age = "10d""#),
    ];
    assert_eq!(
        win(&base, "x", ResolveKind::CurrentPin).spec,
        WindowSpec::MinAge(days(10))
    );

    let mut with_native = base.clone();
    with_native.push(native(r#"min-age = "20d""#));
    assert_eq!(
        win(&with_native, "x", ResolveKind::CurrentPin).spec,
        WindowSpec::MinAge(days(20))
    );

    let mut with_repo = with_native.clone();
    with_repo.push(repo(r#"min-age = "14d""#));
    assert_eq!(
        win(&with_repo, "x", ResolveKind::CurrentPin).spec,
        WindowSpec::MinAge(days(14))
    );
}

/// A floor max-clamps the window up; a repo `min-age = 0d` is clamped by a global `floor`.
#[test]
fn floor_max_clamps_window() {
    let layers = vec![
        config::builtin_default_layer(),
        global(r#"floor = "7d""#),
        repo(indoc! {r#"
            [package."some-tool"]
            min-age = "0d""#}),
    ];
    let w = win(&layers, "some-tool", ResolveKind::CurrentPin);
    assert_eq!(w.spec, WindowSpec::MinAge(days(0)), "selected window is 0d");
    assert!(
        (w.effective_min_age_days(now()) - 7.0).abs() < 1e-9,
        "but clamped up to 7d"
    );
    assert_eq!(
        w.clamped_by(now()).map(cooldown_core::Origin::token),
        Some("global".to_string())
    );
}

/// An `allow` from any layer exempts against an ordinary window (no floor present).
#[test]
fn allow_union_exempts_against_window() {
    let layers = vec![
        config::builtin_default_layer(),
        global(r#"allow = ["left-pad"]"#),
        repo(r#"min-age = "14d""#),
    ];
    let w = win(&layers, "left-pad", ResolveKind::CurrentPin);
    assert!(w.exempt);
    assert!(
        w.effective_min_age_days(now()).abs() < 1e-9,
        "an exempt window resolves to a 0-day cooldown"
    );
}

/// The security rule: a repo `allow` cannot undercut an org (global) floor; a co-declared global
/// `allow` can; an explicit CLI `allow` always can.
#[test]
fn allow_vs_floor_security_rule() {
    let layers = vec![
        config::builtin_default_layer(),
        global(indoc! {r#"
            floor = "7d"
            allow = ["github.com/acme/*"]"#}),
        repo(r#"allow = ["some-tool"]"#),
    ];

    // Repo allow for some-tool is a different layer than the global floor → cannot bypass.
    let st = win(&layers, "some-tool", ResolveKind::CurrentPin);
    assert!(!st.exempt, "repo allow must not bypass the org floor");
    assert!((st.effective_min_age_days(now()) - 7.0).abs() < 1e-9);

    // Global allow for @acme/* is co-declared with the floor → bypasses.
    let acme = win(&layers, "github.com/acme/widget", ResolveKind::CurrentPin);
    assert!(
        acme.exempt,
        "co-declared global allow bypasses its own floor"
    );

    // CLI allow always bypasses (audited human override).
    let with_cli = vec![
        config::builtin_default_layer(),
        global(r#"floor = "7d""#),
        cli(r#"allow = ["some-tool"]"#),
    ];
    let st2 = win(&with_cli, "some-tool", ResolveKind::CurrentPin);
    assert!(st2.exempt, "CLI allow must always bypass a floor");
}

/// Which `allow` entry is reported does not depend on the list's order: the literal `@corp/ui`
/// outranks its glob `@corp/*` in either order.
/// The glob still names the packages the literal does not cover.
#[test]
fn allow_source_prefers_the_literal_in_either_list_order() {
    let toml = r#"allow = ["@corp/ui", "@corp/*"]"#;
    for layers in rule_orders(toml) {
        let window = win(&layers, "@corp/ui", ResolveKind::CurrentPin);
        assert!(window.exempt);
        assert_eq!(
            window.decided_selector.token().as_deref(),
            Some("package=@corp/ui")
        );
        assert_eq!(
            window.decided_by,
            Origin::Repo(Utf8PathBuf::from("cooldown.toml"))
        );
        assert_eq!(
            window.exempt_origin,
            Some(Origin::Repo(Utf8PathBuf::from("cooldown.toml")))
        );
        assert_eq!(window.source(), "repo:cooldown.toml:package=@corp/ui");

        let window = win(&layers, "@corp/other", ResolveKind::CurrentPin);
        assert!(window.exempt);
        assert_eq!(window.source(), "repo:cooldown.toml:package=@corp/*");
    }
}

/// Layer authority comes before selector specificity and pattern, so a higher layer's glob `allow`
/// is reported over a lower layer's literal `allow`.
#[test]
fn a_higher_layer_glob_allow_outranks_a_lower_layer_literal() {
    let layers = vec![
        config::builtin_default_layer(),
        global(r#"allow = ["@corp/ui"]"#),
        repo(r#"allow = ["@corp/*"]"#),
    ];
    let window = win(&layers, "@corp/ui", ResolveKind::CurrentPin);
    assert!(window.exempt);
    assert_eq!(
        window.exempt_origin,
        Some(Origin::Repo(Utf8PathBuf::from("cooldown.toml")))
    );
    assert_eq!(window.source(), "repo:cooldown.toml:package=@corp/*");
}

/// Between two globs of one layer, the longer literal prefix is reported in either list order.
/// `@corp/ui*` is reported for `@corp/ui-kit`, while `@corp/*` still covers the other packages.
#[test]
fn allow_source_takes_the_longer_literal_prefix() {
    let toml = r#"allow = ["@corp/*", "@corp/ui*"]"#;
    for layers in rule_orders(toml) {
        let window = win(&layers, "@corp/ui-kit", ResolveKind::CurrentPin);
        assert!(window.exempt);
        assert_eq!(window.source(), "repo:cooldown.toml:package=@corp/ui*");

        let window = win(&layers, "@corp/other", ResolveKind::CurrentPin);
        assert!(window.exempt);
        assert_eq!(window.source(), "repo:cooldown.toml:package=@corp/*");
    }
}

/// Globs with equally long literal prefixes are separated by their raw text, and the smaller text
/// is reported.
/// That comparison reads only the patterns, so the list order does not matter.
#[test]
fn allow_source_falls_back_to_the_smaller_raw_pattern() {
    let toml = r#"allow = ["@corp/*kit", "@corp/*-kit"]"#;
    for layers in rule_orders(toml) {
        let window = win(&layers, "@corp/ui-kit", ResolveKind::CurrentPin);
        assert!(window.exempt);
        assert_eq!(window.source(), "repo:cooldown.toml:package=@corp/*-kit");
    }
}

/// A higher layer's `allow` cannot bypass an org floor in a lower layer, in either list order.
/// The floor still clamps the window, the reported source is the highest-ranked `allow`, and every
/// matching `allow` is traced as applied.
#[test]
fn a_residual_floor_still_binds_under_a_higher_layer_allow() {
    let toml = r#"allow = ["@corp/ui", "@corp/*"]"#;
    for mut layers in rule_orders(toml) {
        // The org floor sits between the built-in default and the repo layer.
        layers.insert(1, global(r#"floor = "10d""#));

        let window = win(&layers, "@corp/ui", ResolveKind::CurrentPin);
        assert!(!window.exempt, "the lower-layer floor is not bypassed");
        assert_eq!(window.floor, Some(days(10)));
        assert_eq!(window.floor_origin, Some(Origin::Global));
        assert!((window.effective_min_age_days(now()) - 10.0).abs() < 1e-9);
        assert_eq!(window.source(), "repo:cooldown.toml:package=@corp/ui");

        let resolution = resolve(
            &layers,
            &q("@corp/ui", Utf8Path::new("."), ResolveKind::CurrentPin),
            now(),
        );
        let allows: Vec<_> = resolution
            .trace
            .iter()
            .filter(|step| step.field == "allow")
            .collect();
        assert_eq!(allows.len(), 2, "{:#?}", resolution.trace);
        assert!(
            allows.iter().all(|step| step.applied),
            "{:#?}",
            resolution.trace
        );
    }
}

/// A freeze is one cutoff for every update kind, so a per-kind window beats it only from a rule
/// that ranks higher, while a bare window of a higher layer still replaces the freeze as before.
#[test]
fn a_freeze_applies_to_every_kind() {
    const FREEZE: &str = r#"freeze = "2026-06-01""#;
    let patch = ResolveKind::Candidate(UpdateKind::Patch);
    let weekly_patches = r#"min-age = { default = "14d", patch = "7d" }"#;
    let frozen =
        |layers: &[PolicyLayer]| matches!(win(layers, "m", patch).spec, WindowSpec::Freeze(_));

    // Over a lower layer's window for the kind, whichever way the freeze was given
    assert!(frozen(&[global(weekly_patches), repo(FREEZE)]));
    assert!(frozen(&[repo(weekly_patches), cli(FREEZE)]));
    assert!(frozen(&[global(weekly_patches), native(FREEZE)]));

    // The trace shows the windows it outranks beside it
    let project = Utf8PathBuf::from(".");
    let layers = [global(weekly_patches), repo(FREEZE)];
    let trace = resolve(&layers, &q("m", &project, patch), now()).trace;
    let steps: Vec<_> = trace
        .iter()
        .map(|step| (step.layer.token(), step.field.as_str(), step.applied))
        .collect();
    assert_eq!(
        steps,
        [
            ("global".into(), "patch", false),
            ("global".into(), "default", false),
            ("repo:cooldown.toml".into(), "default", true),
            ("repo:cooldown.toml".into(), "patch", false),
        ]
    );

    // Under a higher layer's window for the kind
    assert!(!frozen(&[global(FREEZE), repo(weekly_patches)]));
    // Under a more specific rule of the same layer
    let package = formatdoc! {r#"
        {FREEZE}

        [package."m"]
        min-age = {{ patch = "7d" }}
    "#};
    assert!(!frozen(&[repo(&package)]));
    // Replaced by a higher layer's bare window, which leaves the lower patch window in force
    let replaced = [
        global(weekly_patches),
        repo(FREEZE),
        cli(r#"min-age = "3d""#),
    ];
    assert_eq!(win(&replaced, "m", patch).spec, WindowSpec::MinAge(days(7)));
}

/// Per-kind fallthrough: a per-kind window wins for its kind; absent one, the bare `min-age`
/// applies. `CurrentPin` always uses the bare `min-age`.
#[test]
fn per_kind_fallthrough() {
    let layers = vec![
        config::builtin_default_layer(),
        global(indoc! {r#"
            [package."ex"]
            min-age = { major = "30d" }"#}),
        repo(r#"min-age = "14d""#),
    ];
    // Major: only the global per-kind sets `major` → 30d (per-kind wins for its kind).
    assert_eq!(
        win(&layers, "ex", ResolveKind::Candidate(UpdateKind::Major)).spec,
        WindowSpec::MinAge(days(30))
    );
    // Minor: nobody set `minor` → fall through to the bare `min-age` → repo's 14d.
    assert_eq!(
        win(&layers, "ex", ResolveKind::Candidate(UpdateKind::Minor)).spec,
        WindowSpec::MinAge(days(14))
    );
    // The pin always uses the bare `min-age` → 14d.
    assert_eq!(
        win(&layers, "ex", ResolveKind::CurrentPin).spec,
        WindowSpec::MinAge(days(14))
    );
}

/// The `minAgeSource` string is `<origin>:<selector>`.
#[test]
fn min_age_source_string() {
    let layers = vec![
        config::builtin_default_layer(),
        repo(indoc! {r#"
            [package."left-pad"]
            min-age = "30d""#}),
    ];
    let w = win(&layers, "left-pad", ResolveKind::CurrentPin);
    assert_eq!(w.source(), "repo:cooldown.toml:package=left-pad");
}

/// The effective project default excludes package selectors, even broad ones.
#[test]
fn effective_default_ignores_package_selectors() {
    let layers = vec![
        config::builtin_default_layer(),
        repo(indoc! {r#"
            min-age = "14d"
            [package."*"]
            min-age = "30d""#}),
    ];
    let window = effective_default(&layers);
    assert_eq!(window.spec, WindowSpec::MinAge(days(14)));
    assert_eq!(window.source(), "repo:cooldown.toml");
}

/// A `tool` selector applies only to its tool.
#[test]
fn tool_selector_scopes_by_tool() {
    let layers = vec![
        config::builtin_default_layer(),
        repo(indoc! {r#"
            [tool.go]
            min-age = "21d"
            [tool.uv]
            min-age = "30d""#}),
    ];
    // GO query picks the go tool rule (21d), not uv's.
    let w = win(&layers, "x", ResolveKind::CurrentPin);
    assert_eq!(w.spec, WindowSpec::MinAge(days(21)));
}

/// Regression (critical): a repo `allow` co-declared with a repo `floor` must NOT escape a
/// separate, lower-layer org/global floor. The global floor remains as a residual clamp.
#[test]
fn codeclared_allow_cannot_escape_a_separate_global_floor() {
    let layers = vec![
        config::builtin_default_layer(),
        global(r#"floor = "10d""#),
        repo(indoc! {r#"
            floor = "30d"
            allow = ["evil-pkg"]"#}),
    ];
    let w = win(&layers, "evil-pkg", ResolveKind::CurrentPin);
    // The repo allow bypasses the repo 30d floor (same layer) but NOT the global 10d floor.
    assert!(
        !w.exempt,
        "must not be fully exempt while an org floor remains"
    );
    assert!(
        (w.effective_min_age_days(now()) - 10.0).abs() < 1e-9,
        "residual global floor of 10d must still clamp, got {}",
        w.effective_min_age_days(now())
    );
    assert_eq!(
        w.clamped_by(now()).map(cooldown_core::Origin::token),
        Some("global".to_string())
    );
}

/// A full `[advisories]` table survives the trip from TOML text through parsing to the resolved
/// policy — the same path a real `cooldown.toml` takes.
#[test]
fn advisories_table_parses_and_resolves_from_toml() {
    use indoc::indoc;
    let layers = layers_from(vec![repo(indoc! {r#"
        [advisories]
        enabled = true
        source = "osv"
        mode = "shorten"
        min-age = "36h"
        severity = "moderate"
        bypass-floor = true
    "#})]);
    let policy = resolve_advisory_policy(&layers);
    assert!(policy.enabled);
    assert_eq!(policy.source, AdvisorySourceKind::Osv);
    assert_eq!(policy.mode, AdvisoryMode::Shorten);
    assert_eq!(policy.min_age, SignedDuration::from_hours(36));
    assert_eq!(
        policy.min_age_origin,
        Origin::Repo(Utf8PathBuf::from("cooldown.toml"))
    );
    assert_eq!(policy.severity, AdvisorySeverity::Moderate);
    // The derivation is auditable per field, not per layer: one step for each key the layer
    // set.
    // `bypass-floor` is absent because it resolves per floor candidate during window
    // resolution, which is the only pass that knows whether it lifted anything.
    let fields: Vec<&str> = policy
        .trace
        .iter()
        .map(|step| step.field.as_str())
        .collect();
    assert_eq!(
        fields,
        vec![
            "advisories.enabled",
            "advisories.source",
            "advisories.mode",
            "advisories.min-age",
            "advisories.severity",
        ]
    );
    assert!(policy.trace.iter().all(|step| step.applied));
}

/// A field whose value lost — an overwritten authority-first `min-age`, a `mode = shorten`
/// declined by an explicit `flag`, a `severity` below the ratchet — is traced as *considered*,
/// not applied, so `explain` never claims a layer's value took effect when it did not.
#[test]
fn advisory_trace_marks_losing_fields_as_not_applied() {
    use indoc::indoc;
    let layers = layers_from(vec![
        global(indoc! {r#"
            [advisories]
            enabled = true
            mode = "flag"
            min-age = "12h"
            severity = "critical"
        "#}),
        repo(indoc! {r#"
            [advisories]
            mode = "shorten"
            min-age = "48h"
            severity = "low"
        "#}),
    ]);
    let policy = resolve_advisory_policy(&layers);
    // The winners: repo's min-age (authority-first), global's flag (monotone), critical
    // (ratchet).
    assert_eq!(policy.min_age, SignedDuration::from_hours(48));
    assert_eq!(policy.mode, AdvisoryMode::Flag);
    assert_eq!(policy.severity, AdvisorySeverity::Critical);

    let step = |field: &str, layer: &str| {
        policy
            .trace
            .iter()
            .find(|step| step.field == field && step.layer.token() == layer)
            .unwrap_or_else(|| panic!("a {field} step for {layer}"))
    };
    assert!(!step("advisories.min-age", "global").applied);
    assert!(
        step("advisories.min-age", "global")
            .note
            .contains("overridden by a higher layer")
    );
    assert!(step("advisories.min-age", "repo:cooldown.toml").applied);
    assert!(!step("advisories.mode", "repo:cooldown.toml").applied);
    assert!(!step("advisories.severity", "repo:cooldown.toml").applied);
    assert!(step("advisories.severity", "global").applied);
}

/// The same two combine rules with the layers the other way round: neither `mode` nor `severity`
/// is authority-first, so a lower layer's value can still be the winner and the *higher* layer's
/// step is the one demoted.
///
/// A step is only decidable once the whole stack is folded, which is why the trace is finalized
/// afterwards rather than as each layer lands.
#[test]
fn advisory_trace_demotes_a_higher_layer_that_lost_its_field() {
    use indoc::indoc;
    let layers = layers_from(vec![
        global(indoc! {r#"
            [advisories]
            enabled = true
            mode = "shorten"
            severity = "critical"
        "#}),
        repo(indoc! {r#"
            [advisories]
            mode = "flag"
            severity = "low"
        "#}),
    ]);
    let policy = resolve_advisory_policy(&layers);
    assert_eq!(policy.mode, AdvisoryMode::Flag);
    assert_eq!(policy.severity, AdvisorySeverity::Critical);

    let step = |field: &str, layer: &str| {
        policy
            .trace
            .iter()
            .find(|step| step.field == field && step.layer.token() == layer)
            .unwrap_or_else(|| panic!("a {field} step for {layer}"))
    };
    // The repo's `flag` won even though the global layer set `shorten` first.
    assert!(step("advisories.mode", "repo:cooldown.toml").applied);
    assert!(!step("advisories.mode", "global").applied);
    assert!(
        step("advisories.mode", "global")
            .note
            .contains("declined; an explicit `flag` stands")
    );
    // The threshold ratchets up, so the *higher* layer's `low` is the demoted one.
    assert!(step("advisories.severity", "global").applied);
    assert!(!step("advisories.severity", "repo:cooldown.toml").applied);
    assert!(
        step("advisories.severity", "repo:cooldown.toml")
            .note
            .contains("ratchets up to critical")
    );
    // Exactly one applied step per field, never two claiming to have decided it.
    for field in ["advisories.mode", "advisories.severity"] {
        let applied = policy
            .trace
            .iter()
            .filter(|step| step.field == field && step.applied)
            .count();
        assert_eq!(applied, 1, "{field} must report a single winner");
    }
}

/// `bypass-floor` is traced where its outcome is decided — per floor *candidate*, during window
/// resolution — so a declaration reports each floor it lifted, and one that lifts nothing says so
/// instead of claiming it applied.
#[test]
fn advisory_bypass_floor_traces_what_it_actually_lifted() {
    use indoc::indoc;
    let project = Utf8PathBuf::from(".");
    let bypass_steps = |layers: &[PolicyLayer]| -> Vec<cooldown_core::TraceStep> {
        resolve(layers, &q("x", &project, ResolveKind::CurrentPin), now())
            .trace
            .into_iter()
            .filter(|step| step.field == "advisories.bypass-floor")
            .collect()
    };

    let with_floor = vec![
        config::builtin_default_layer(),
        repo(indoc! {r#"
            floor = "30d"

            [advisories]
            enabled = true
            mode = "shorten"
            bypass-floor = true
        "#}),
    ];
    let bypass = bypass_steps(&with_floor);
    assert_eq!(bypass.len(), 1);
    assert!(bypass[0].applied, "it lifted this layer's 30d floor");
    assert_eq!(bypass[0].min_age_days, Some(30.0));

    // A layer can declare several matching floors; each is lifted, and each is reported with the
    // selector and duration that identify it — one step could name only one of them.
    let two_floors = vec![
        config::builtin_default_layer(),
        repo(indoc! {r#"
            floor = "1d"

            [package."x"]
            floor = "30d"

            [advisories]
            enabled = true
            mode = "shorten"
            bypass-floor = true
        "#}),
    ];
    let bypass = bypass_steps(&two_floors);
    let mut lifted: Vec<f64> = bypass
        .iter()
        .filter(|step| step.applied)
        .filter_map(|step| step.min_age_days)
        .collect();
    lifted.sort_by(f64::total_cmp);
    assert_eq!(lifted, vec![1.0, 30.0], "every lifted floor is reported");
    assert!(
        bypass.iter().any(|step| step
            .selector
            .as_ref()
            .and_then(cooldown_core::Selector::token)
            .is_some_and(|token| token.contains('x'))),
        "the package floor's step names its selector: {bypass:?}"
    );

    // The same declaration in a layer whose floor never reached the candidate list changed
    // nothing.
    let no_floor = vec![
        config::builtin_default_layer(),
        global(r#"floor = "10d""#),
        repo(indoc! {r#"
            [advisories]
            enabled = true
            mode = "shorten"
            bypass-floor = true
        "#}),
    ];
    let bypass = bypass_steps(&no_floor);
    assert_eq!(bypass.len(), 1);
    assert!(!bypass[0].applied, "no floor of this layer to lift");
    assert!(bypass[0].note.contains("no residual floor"));
}

/// `bypass-floor` mirrors the `allow` rule exactly: it lifts the *declaring layer's* floor for
/// the security window, and every other layer's floor survives as the advisory floor — so a
/// repo cannot use a CVE as a lever against a separate org/global floor.
#[test]
fn advisory_bypass_lifts_only_the_declaring_layers_floor() {
    use indoc::indoc;
    let layers = vec![
        config::builtin_default_layer(),
        global(r#"floor = "10d""#),
        repo(indoc! {r#"
            floor = "30d"

            [advisories]
            enabled = true
            mode = "shorten"
            bypass-floor = true
        "#}),
    ];
    let w = win(&layers, "x", ResolveKind::CurrentPin);
    // Ordinary resolution is untouched: the 30d repo floor still binds normally.
    assert_eq!(w.floor, Some(days(30)));
    // For the security window the repo bypass lifts only the repo floor; the global 10d floor
    // remains the advisory floor.
    assert_eq!(w.advisory_floor, Some(days(10)));
    assert_eq!(
        w.advisory_floor_origin.as_ref().map(Origin::token),
        Some("global".to_string())
    );
}

/// Two repo-cascade files are two *layers*, not one authority band: a nested file's
/// `bypass-floor` cannot lift a floor declared in a different cascade file.
#[test]
fn advisory_bypass_does_not_cross_repo_cascade_files() {
    use indoc::indoc;
    let layers = vec![
        config::builtin_default_layer(),
        repo(r#"floor = "30d""#),
        repo_at(
            "nested/cooldown.toml",
            indoc! {r#"
            [advisories]
            enabled = true
            mode = "shorten"
            bypass-floor = true
        "#},
        ),
    ];
    let w = win(&layers, "x", ResolveKind::CurrentPin);
    // The other cascade file's floor survives for the security window.
    assert_eq!(w.advisory_floor, Some(days(30)));
}

/// `enabled` is authority-first: the nearest layer that sets it wins, so a repo can decline a
/// globally enabled feed — and an org can enable it over a repo's silence.
#[test]
fn advisories_enabled_is_authority_first() {
    use indoc::indoc;
    let layers = layers_from(vec![
        global(indoc! {r"
            [advisories]
            enabled = true
        "}),
        repo(indoc! {r"
            [advisories]
            enabled = false
        "}),
    ]);
    assert!(!resolve_advisory_policy(&layers).enabled);

    let layers = layers_from(vec![
        global(indoc! {r"
            [advisories]
            enabled = true
        "}),
        repo(""),
    ]);
    assert!(resolve_advisory_policy(&layers).enabled);
}

/// Declaring `--advisory-min-age` (or `--advisory-severity`) on the CLI/env enables the feed at
/// that layer: either flag without `--advisories` must not be a silent no-op.
#[test]
fn advisory_window_flags_enable_the_feed() {
    let fields = cooldown_core::config::WindowFields {
        advisory_min_age: Some("1d".to_string()),
        ..cooldown_core::config::WindowFields::default()
    };
    let cli_layer = cooldown_core::config::layer_from_fields(Origin::Cli, &fields)
        .expect("valid fields")
        .expect("a non-empty layer");
    let policy = resolve_advisory_policy(&[cli_layer]);
    assert!(policy.enabled, "declaring the window implies the feed");
    assert_eq!(policy.mode, AdvisoryMode::Shorten);
    assert_eq!(policy.min_age, SignedDuration::from_hours(24));
}

/// Unknown `[advisories]` tokens are config errors naming the field and the accepted values,
/// not silent defaults.
#[test]
fn advisories_bad_tokens_are_config_errors() {
    use indoc::indoc;
    let severity = indoc! {r#"
        [advisories]
        severity = "catastrophic"
    "#};
    let mode = indoc! {r#"
        [advisories]
        mode = "panic"
    "#};
    let source = indoc! {r#"
        [advisories]
        source = "ouija"
    "#};
    let min_age = indoc! {r#"
        [advisories]
        min-age = "soon"
    "#};
    for (toml, needle) in [
        (severity, "severity"),
        (mode, "mode"),
        (source, "source"),
        (min_age, "soon"),
    ] {
        let error = cooldown_core::config::parse_config(toml, Origin::Global)
            .expect_err("bad token must fail");
        assert!(
            error.to_string().contains(needle),
            "error for {toml:?} should mention {needle:?}: {error}"
        );
    }
}

/// The repository stack of `toml` twice: once with its rules as parsed and once reversed.
///
/// Reversing the TOML text alone proves nothing about rule order, because the parser reads package
/// and project tables from sorted maps; reversing the parsed rules is what puts the other rule
/// first.
fn rule_orders(toml: &str) -> [Vec<PolicyLayer>; 2] {
    let parsed = repo(toml);
    let mut reversed = parsed.clone();
    reversed.rules.reverse();
    [layers_from(vec![parsed]), layers_from(vec![reversed])]
}

fn win_in(layers: &[PolicyLayer], pkg: &str, project: &str, kind: ResolveKind) -> ResolvedWindow {
    resolve(layers, &q(pkg, Utf8Path::new(project), kind), now()).window
}

fn effective_default_in(layers: &[PolicyLayer], project: &str) -> ResolvedWindow {
    win_in(layers, "", project, ResolveKind::EffectiveDefault)
}

/// The issue's example: a literal package rule beats a scope glob in the same layer however the
/// tables are written and however the rules are ordered, and the glob still decides its other
/// packages.
#[test]
fn a_literal_package_rule_beats_a_same_layer_glob_in_every_order() {
    use indoc::indoc;
    let glob_first = indoc! {r#"
        [package."@corp/*"]
        latest = true

        [package."@corp/ui"]
        min-age = "30d"
    "#};
    let literal_first = indoc! {r#"
        [package."@corp/ui"]
        min-age = "30d"

        [package."@corp/*"]
        latest = true
    "#};
    for toml in [glob_first, literal_first] {
        for layers in rule_orders(toml) {
            let window = win(&layers, "@corp/ui", ResolveKind::CurrentPin);
            assert_eq!(window.spec, WindowSpec::MinAge(days(30)));
            assert_eq!(window.source(), "repo:cooldown.toml:package=@corp/ui");

            let window = win(&layers, "@corp/other", ResolveKind::CurrentPin);
            assert_eq!(window.spec, WindowSpec::Latest);
            assert_eq!(window.source(), "repo:cooldown.toml:package=@corp/*");
        }
    }
}

/// A glob whose text sorts before the literal it shadows, as `@corp/a*` sorts before `@corp/api`,
/// still loses to the literal.
#[test]
fn a_literal_beats_a_glob_that_sorts_before_it() {
    use indoc::indoc;
    let toml = indoc! {r#"
        [package."@corp/a*"]
        latest = true

        [package."@corp/api"]
        min-age = "30d"
    "#};
    for layers in rule_orders(toml) {
        let window = win(&layers, "@corp/api", ResolveKind::CurrentPin);
        assert_eq!(window.spec, WindowSpec::MinAge(days(30)));
        assert_eq!(window.source(), "repo:cooldown.toml:package=@corp/api");
        assert_eq!(
            win(&layers, "@corp/app", ResolveKind::CurrentPin).spec,
            WindowSpec::Latest
        );
    }
}

/// Between two globs, the longer literal prefix wins: a nested scope glob beats the whole scope,
/// and a namespace prefix beats a suffix pattern.
#[test]
fn the_longer_literal_prefix_wins_between_globs() {
    use indoc::indoc;
    let nested = indoc! {r#"
        [package."@corp/*"]
        latest = true

        [package."@corp/ui*"]
        min-age = "30d"
    "#};
    for layers in rule_orders(nested) {
        let window = win(&layers, "@corp/ui-kit", ResolveKind::CurrentPin);
        assert_eq!(window.spec, WindowSpec::MinAge(days(30)));
        assert_eq!(window.source(), "repo:cooldown.toml:package=@corp/ui*");
    }

    let suffix = indoc! {r#"
        [package."*-plugin"]
        latest = true

        [package."@corp/ui*"]
        min-age = "30d"
    "#};
    for layers in rule_orders(suffix) {
        let window = win(&layers, "@corp/ui-plugin", ResolveKind::CurrentPin);
        assert_eq!(window.spec, WindowSpec::MinAge(days(30)));
        assert_eq!(window.source(), "repo:cooldown.toml:package=@corp/ui*");
        // The suffix rule still decides a plugin outside the scope.
        assert_eq!(
            win(&layers, "eslint-plugin", ResolveKind::CurrentPin).spec,
            WindowSpec::Latest
        );
    }
}

/// Two globs with equally long literal prefixes fall back to their raw text: the smaller one wins,
/// whichever rule comes first.
#[test]
fn equal_prefixes_fall_back_to_the_smaller_raw_pattern() {
    use indoc::indoc;
    let toml = indoc! {r#"
        [package."@corp/*kit"]
        latest = true

        [package."@corp/*-kit"]
        min-age = "30d"
    "#};
    for layers in rule_orders(toml) {
        let window = win(&layers, "@corp/ui-kit", ResolveKind::CurrentPin);
        assert_eq!(window.spec, WindowSpec::MinAge(days(30)));
        assert_eq!(window.source(), "repo:cooldown.toml:package=@corp/*-kit");
    }
}

/// `max-major` follows the same order as the windows: a literal beats a glob in either rule order.
#[test]
fn a_literal_beats_a_glob_for_max_major() {
    use indoc::indoc;
    let toml = indoc! {r#"
        [package."@corp/*"]
        max-major = 3

        [package."@corp/ui"]
        max-major = 5
    "#};
    for layers in rule_orders(toml) {
        let query = q("@corp/ui", Utf8Path::new("."), ResolveKind::CurrentPin);
        let pick = resolve_max_major(&layers, &query).expect("ceiling");
        assert_eq!(pick.limit, 5);
        assert_eq!(pick.selector.token().as_deref(), Some("package=@corp/ui"));

        let query = q("@corp/other", Utf8Path::new("."), ResolveKind::CurrentPin);
        let pick = resolve_max_major(&layers, &query).expect("ceiling");
        assert_eq!(pick.limit, 3);
    }
}

/// Every per-kind window field is picked by the same order, each on its own.
#[test]
fn a_literal_beats_a_glob_for_every_window_field() {
    use indoc::indoc;
    let toml = indoc! {r#"
        [package."@corp/*"]
        min-age = { default = "1d", major = "2d", minor = "3d", patch = "4d" }

        [package."@corp/ui"]
        min-age = { default = "10d", major = "20d", minor = "30d", patch = "40d" }
    "#};
    for layers in rule_orders(toml) {
        for (kind, expected) in [
            (ResolveKind::CurrentPin, 10),
            (ResolveKind::Candidate(UpdateKind::Major), 20),
            (ResolveKind::Candidate(UpdateKind::Minor), 30),
            (ResolveKind::Candidate(UpdateKind::Patch), 40),
        ] {
            let window = win(&layers, "@corp/ui", kind);
            assert_eq!(window.spec, WindowSpec::MinAge(days(expected)), "{kind:?}");
            assert_eq!(window.source(), "repo:cooldown.toml:package=@corp/ui");
        }
    }
}

/// The ranking chooses a winner per field among the rules that set it, so a literal's bare window
/// does not erase a glob's explicit major window: the major kind is searched across every rule
/// before falling through to the bare default.
#[test]
fn a_literal_scalar_window_keeps_a_globs_per_kind_window() {
    use indoc::indoc;
    let toml = indoc! {r#"
        [package."@corp/*"]
        min-age = { major = "30d" }

        [package."@corp/ui"]
        min-age = "10d"
    "#};
    for layers in rule_orders(toml) {
        let major = win(
            &layers,
            "@corp/ui",
            ResolveKind::Candidate(UpdateKind::Major),
        );
        assert_eq!(major.spec, WindowSpec::MinAge(days(30)));
        assert_eq!(major.source(), "repo:cooldown.toml:package=@corp/*");

        // No rule sets `minor`, so it falls through to the literal's bare window.
        let minor = win(
            &layers,
            "@corp/ui",
            ResolveKind::Candidate(UpdateKind::Minor),
        );
        assert_eq!(minor.spec, WindowSpec::MinAge(days(10)));
        assert_eq!(minor.source(), "repo:cooldown.toml:package=@corp/ui");
    }
}

/// Layer authority and selector specificity still come before the pattern: a higher layer's glob
/// beats a lower layer's literal, and a tool-qualified glob beats an unqualified literal.
#[test]
fn layer_and_selector_specificity_outrank_the_pattern() {
    use indoc::indoc;
    let layers = layers_from(vec![
        global(indoc! {r#"
            [package."@corp/ui"]
            min-age = "30d"
            max-major = 5
        "#}),
        repo(indoc! {r#"
            [package."@corp/*"]
            latest = true
            max-major = 3
        "#}),
    ]);
    assert_eq!(
        win(&layers, "@corp/ui", ResolveKind::CurrentPin).spec,
        WindowSpec::Latest
    );
    let query = q("@corp/ui", Utf8Path::new("."), ResolveKind::CurrentPin);
    assert_eq!(
        resolve_max_major(&layers, &query).map(|pick| pick.limit),
        Some(3)
    );

    let qualified = indoc! {r#"
        [tool.go.package."@corp/*"]
        min-age = "30d"
        max-major = 3

        [package."@corp/ui"]
        min-age = "10d"
        max-major = 5
    "#};
    for layers in rule_orders(qualified) {
        let window = win(&layers, "@corp/ui", ResolveKind::CurrentPin);
        assert_eq!(window.spec, WindowSpec::MinAge(days(30)));
        assert_eq!(window.source(), "repo:cooldown.toml:package=go:@corp/*");
        assert_eq!(
            resolve_max_major(&layers, &query).map(|pick| pick.limit),
            Some(3)
        );
    }
}

/// Project patterns are ranked like package patterns, including for the effective default.
#[test]
fn project_patterns_rank_like_package_patterns() {
    use indoc::indoc;
    let toml = indoc! {r#"
        [project."apps/*"]
        min-age = "30d"

        [project."apps/web"]
        min-age = "10d"

        [project."apps/web/*"]
        min-age = "20d"
    "#};
    for layers in rule_orders(toml) {
        // A literal project beats the glob that also matches it.
        let window = win_in(&layers, "x", "apps/web", ResolveKind::CurrentPin);
        assert_eq!(window.spec, WindowSpec::MinAge(days(10)));
        assert_eq!(window.source(), "repo:cooldown.toml:project=apps/web");
        let window = effective_default_in(&layers, "apps/web");
        assert_eq!(window.spec, WindowSpec::MinAge(days(10)));

        // A nested project glob beats the broader one by its longer prefix.
        let window = win_in(&layers, "x", "apps/web/admin", ResolveKind::CurrentPin);
        assert_eq!(window.spec, WindowSpec::MinAge(days(20)));
        assert_eq!(window.source(), "repo:cooldown.toml:project=apps/web/*");
        let window = effective_default_in(&layers, "apps/web/admin");
        assert_eq!(window.spec, WindowSpec::MinAge(days(20)));

        // The broad glob still decides a sibling project.
        assert_eq!(
            effective_default_in(&layers, "apps/api").spec,
            WindowSpec::MinAge(days(30))
        );
    }
}

/// Pattern ranking leaves the other combine rules alone: floors still max-clamp and `allow` is
/// still a union, whichever rule is more specific.
#[test]
fn pattern_ranking_leaves_floor_and_allow_unchanged() {
    use indoc::indoc;
    let floors = indoc! {r#"
        [package."@corp/*"]
        floor = "10d"

        [package."@corp/ui"]
        min-age = "1d"
        floor = "3d"
    "#};
    for layers in rule_orders(floors) {
        let window = win(&layers, "@corp/ui", ResolveKind::CurrentPin);
        assert_eq!(window.floor, Some(days(10)));
        assert!((window.effective_min_age_days(now()) - 10.0).abs() < 1e-9);
    }

    let allows = indoc! {r#"
        allow = ["@corp/*"]

        [package."@corp/ui"]
        min-age = "30d"
    "#};
    for layers in rule_orders(allows) {
        let window = win(&layers, "@corp/ui", ResolveKind::CurrentPin);
        assert!(window.exempt);
        assert_eq!(window.spec, WindowSpec::Latest);
    }
}
