//! Colorful TTY tables. Rendering is deterministic when `use_color` is false (snapshot tests use
//! that), and styled for the terminal otherwise.

use crate::model::{
    CheckItem, CheckMeta, CheckStatus, CheckSummary, ExplainMeta, ExplainStep, LockEntry,
    OutdatedItem, OutdatedStatus, OutdatedSummary, SecurityInfo, UpgradeEdgeInfo, UpgradeItem,
    UpgradeMeta, UpgradeRow, UpgradeSummary, Window, held_reason_label,
};
use comfy_table::{Cell, Color, ContentArrangement, Table};
use cooldown_core::{Diagnostic, MemberRef, SkipReason, Status};
use std::{
    collections::{HashMap, hash_map::Entry},
    fmt::Write as _,
    hash::Hash,
};

/// The color of the package-name column (every listed dependency is actionable).
const PACKAGE_COLOR: Color = Color::Cyan;

/// The color of the "Adoptable" version — the version takeable now. Deliberately *not* the green of
/// the adoptable *status*: held rows can show a matured manual-pin target too, so this must read as
/// "this version is takeable" independent of the row's status.
const ADOPTABLE_COLOR: Color = Color::Magenta;

/// Presentation flags shared by the dependency-table renderers.
#[derive(Debug, Clone, Copy, Default)]
pub struct RenderOptions {
    /// Colorize output for the terminal.
    pub use_color: bool,
    /// List every source package on its own line instead of `first (+N others)`.
    pub list_packages: bool,
    /// Show the "Used by" column as workspace paths instead of package names.
    pub paths: bool,
    /// Add the "Project" column attributing each row to its project. Without this flag the column
    /// still appears when otherwise identical rows come from different projects. The column stays
    /// hidden when every row belongs to the repo root.
    pub show_projects: bool,
    /// Suppress actionable tips (e.g. the `--major` command after an `upgrade` holds a major back).
    pub no_suggestions: bool,
    /// `outdated --why`: print, below the table, the reason the upgrade resolve gives for each
    /// blocked row. The reasons are sentences (a partial landing and its remedy, a split and the
    /// flag that converges it), too wide for the status column, so they are opt-in.
    pub why: bool,
}

/// Shows the "Used by" column when it distinguishes at least two workspace members.
fn needs_used_by_column<T>(
    items: &[T],
    project: impl Fn(&T) -> &str,
    members: impl Fn(&T) -> &[MemberRef],
) -> bool {
    // Member paths are relative to their own project.
    let mut members = items.iter().flat_map(|item| {
        let project = project(item);
        members(item).iter().map(move |member| (project, member))
    });
    let Some(first) = members.next() else {
        return false;
    };
    members.any(|member| member != first)
}

/// Whether some row's project is not just the root. A repo whose only project is the root (`.`) has
/// nothing useful to attribute, so the column stays hidden even when `--show-projects` is set.
fn has_distinct_project<T>(items: &[T], project: impl Fn(&T) -> &str) -> bool {
    items.iter().any(|it| !is_root_path(project(it)))
}

/// Determines whether project attribution is needed without collapsing distinct dependency rows.
///
/// The key must contain exactly the cells the report would render without "Project". Matching keys
/// from different projects are visually ambiguous, so their paths appear automatically; an
/// explicit request still forces attribution for otherwise distinguishable rows.
fn project_column_needed<T, K>(
    items: &[T],
    requested: bool,
    project: impl Fn(&T) -> &str,
    visible_row_key: impl Fn(&T) -> K,
) -> bool
where
    K: Eq + Hash,
{
    if !has_distinct_project(items, |item| project(item)) {
        return false;
    }
    if requested {
        return true;
    }

    let mut projects_by_row = HashMap::new();
    for item in items {
        let project = path_label(project(item));
        match projects_by_row.entry(visible_row_key(item)) {
            Entry::Vacant(entry) => {
                entry.insert(project);
            }
            Entry::Occupied(entry) if entry.get() != &project => return true,
            Entry::Occupied(_) => {}
        }
    }
    false
}

fn is_root_path(path: &str) -> bool {
    matches!(path, "." | "./" | "")
}

/// Render a project/path label, showing the root as `./` so it reads clearly as a path.
fn path_label(path: &str) -> String {
    if path == "." {
        "./".to_string()
    } else {
        path.to_string()
    }
}

fn base_table(use_color: bool) -> Table {
    let mut t = Table::new();
    t.load_style(comfy_table::presets::UTF8_HORIZONTAL_ONLY)
        .set_content_arrangement(ContentArrangement::Dynamic);
    // The caller has already decided whether to colorize (TTY / `--color`); enforce it so comfy-
    // table's own TTY check can't strip ANSI when the output is piped (e.g. into a screenshot tool).
    if use_color {
        t.enforce_styling();
    } else {
        t.force_no_tty();
    }
    t
}

/// A muted gray (256-color) for the table's rule lines, so the borders don't glare against the text.
const BORDER_COLOR: &str = "\x1b[38;5;240m";
const FG_RESET: &str = "\x1b[39m";

/// Recolor the table's horizontal rule lines to a muted gray when coloring is on. comfy-table has no
/// border-color API, so this post-processes the rendered string: a line made entirely of box-drawing
/// characters is a separator and gets dimmed; content rows (which carry the only real text) are left
/// untouched, so their own cell colors are never disturbed.
fn dim_borders(table: &str, use_color: bool) -> String {
    if !use_color {
        return table.to_string();
    }
    let mut out = String::with_capacity(table.len());
    for (index, line) in table.lines().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        if !line.is_empty() && line.chars().all(is_rule_char) {
            let _ = write!(out, "{BORDER_COLOR}{line}{FG_RESET}");
        } else {
            out.push_str(line);
        }
    }
    out
}

/// A box-drawing or spacing character — the only characters a separator rule is built from.
fn is_rule_char(c: char) -> bool {
    c == ' ' || ('\u{2500}'..='\u{257f}').contains(&c)
}

fn status_color(s: OutdatedStatus) -> Color {
    match s {
        OutdatedStatus::Adoptable => Color::Green,
        OutdatedStatus::UpToDate => Color::DarkGreen,
        OutdatedStatus::InCooldown => Color::Yellow,
        OutdatedStatus::CurrentInCooldown | OutdatedStatus::Error => Color::Red,
        OutdatedStatus::Exempt => Color::Cyan,
        OutdatedStatus::Blocked | OutdatedStatus::Held => Color::DarkGrey,
        OutdatedStatus::UnknownAge => Color::Magenta,
    }
}

fn status_label(s: OutdatedStatus) -> &'static str {
    match s {
        OutdatedStatus::Adoptable => "adoptable",
        OutdatedStatus::UpToDate => "up-to-date",
        OutdatedStatus::InCooldown => "in cooldown",
        OutdatedStatus::CurrentInCooldown => "current in cooldown",
        OutdatedStatus::Exempt => "exempt",
        OutdatedStatus::Blocked => "blocked",
        OutdatedStatus::Held => "held",
        OutdatedStatus::UnknownAge => "unknown age",
        OutdatedStatus::Error => "error",
    }
}

fn outdated_latest_cell(item: &OutdatedItem) -> String {
    item.latest
        .as_ref()
        .map_or_else(|| "—".to_string(), |latest| latest.version.clone())
}

fn outdated_cooldown_cell(item: &OutdatedItem) -> String {
    // No upgrade candidate: when the dep is up to date the `latest` column *is* the current pin, so
    // its age is the pin's — show that over the window for a consistent `age/window` cell instead of
    // a bare window. Keyed on `latest == current` (the real invariant), so a commit pin (whose
    // `latest` differs from the pin) and the rare up-to-date-with-an-unclassifiable-newer-release
    // case (whose `latest` is some other version) both fall through to the bare window rather than
    // borrowing the wrong version's age.
    let current_age_days = item.candidate_age_days.or_else(|| {
        item.latest
            .as_ref()
            .filter(|latest| latest.version == item.current)
            .and_then(|latest| latest.age_days)
    });
    cooldown_cell(
        &item.window,
        current_age_days,
        item.cooldown_version.as_deref(),
    )
}

fn outdated_status_cell(item: &OutdatedItem) -> String {
    // A blocked row names the conflicting requirer inline ("blocked by <pkg>") so the matured target
    // reads as "wanted but held out of the graph by …", mirroring the `upgrade` skip.
    let status = match (item.status, &item.blocked_by, &item.held_by) {
        (OutdatedStatus::Blocked, Some(blocker), _) => format!("blocked by {blocker}"),
        (OutdatedStatus::Held, _, Some(reason)) => held_reason_label(reason.reason()),
        _ => status_label(item.status).to_string(),
    };
    // A security-relevant row names what adopting the candidate fixes — the difference between
    // a silent hold and "those days are spent on a known-exploitable version".
    match &item.security {
        Some(security) => format!(
            "{status} {}",
            outdated_security_note(security, outdated_row_referent(item))
        ),
        None => status,
    }
}

/// The version an outdated row's status cell speaks about: the adoptable target when there is
/// one, else the candidate whose cooldown the row displays, else the current pin.
fn outdated_row_referent(item: &OutdatedItem) -> &str {
    item.adoptable_target
        .as_deref()
        .or(item.cooldown_version.as_deref())
        .unwrap_or(&item.current)
}

/// [`security_note`], naming the security-relevant version when it is not the one the row's
/// status refers to: with a mature routine target and a newer, still-cooling exact fix,
/// `adoptable ⚠ fixes GHSA-…` would claim the adoptable target fixes the advisory — the fix is
/// a different version, so the note must say which.
fn outdated_security_note(security: &SecurityInfo, referent: &str) -> String {
    if security.version == referent {
        security_note(security)
    } else {
        format!(
            "⚠ {} fixes {} ({})",
            security.version,
            security.fixes.join(", "),
            security.severity
        )
    }
}

/// The security annotation on a flagged row: `⚠ fixes GHSA-… (high)`, listing every fixed
/// advisory id and the highest severity.
fn security_note(security: &SecurityInfo) -> String {
    format!(
        "⚠ fixes {} ({})",
        security.fixes.join(", "),
        security.severity
    )
}

fn cell_colored(text: impl Into<String>, color: Color, use_color: bool) -> Cell {
    let c = Cell::new(text.into());
    if use_color { c.fg(color) } else { c }
}

fn fmt_days(d: f64) -> String {
    let days = d.round();
    if days == 0.0 {
        "0d".to_string()
    } else {
        format!("{days:.0}d")
    }
}

fn with_window_clamp(mut cell: String, window: &Window) -> String {
    if let Some(by) = &window.clamped_by {
        let _ = write!(cell, " (≥{by})");
    }
    cell
}

fn with_window_shorten(mut cell: String, window: &Window) -> String {
    if let Some(by) = &window.shortened_by {
        let _ = write!(cell, " (security {by})");
    }
    cell
}

fn with_window_provenance(cell: String, window: &Window) -> String {
    with_window_shorten(with_window_clamp(cell, window), window)
}

fn age_over_window_cell(window: &Window, age: &str) -> String {
    with_window_provenance(format!("{age}/{}", fmt_days(window.min_age_days)), window)
}

/// The `outdated` "Cooldown" cell: the shown version's `age/window` (e.g. `13d/14d`) — the upgrade
/// candidate's age when a newer version exists, or the current pin's age when up to date. Falls back
/// to the bare window when no age applies — a commit pin, or an unknown publish time. A stricter
/// native / registry clamp is appended as `(≥<source>)`; an advisory shortening is appended as
/// `(security <id>)`. When the countdown refers to a version no other column names (under
/// `--countdown soonest`), that version is appended in parentheses, e.g. `4d/7d (0.15.17)`.
fn cooldown_cell(
    window: &Window,
    candidate_age_days: Option<f64>,
    version: Option<&str>,
) -> String {
    let cell = match candidate_age_days {
        Some(age) => age_over_window_cell(window, &fmt_days(age)),
        None => with_window_provenance(fmt_days(window.min_age_days), window),
    };
    match version {
        Some(version) => format!("{cell} ({version})"),
        None => cell,
    }
}

fn check_cooldown_cell(window: &Window, age_days: Option<f64>) -> String {
    let age = age_days.map_or_else(|| "?".to_string(), fmt_days);
    age_over_window_cell(window, &age)
}

/// A status column cell: the one-word label and the color the row renders it in.
struct StatusCell {
    label: &'static str,
    color: Color,
}

fn check_status_cell(status: CheckStatus) -> StatusCell {
    let (label, color) = match status {
        CheckStatus::Violation => ("violation", Color::Red),
        CheckStatus::Acknowledged => ("acknowledged", Color::Cyan),
        CheckStatus::Allowed => ("allowed", Color::Yellow),
        CheckStatus::UnknownAge => ("unknown age", Color::Magenta),
        CheckStatus::Error => ("error", Color::Red),
    };
    StatusCell { label, color }
}

fn check_notes_cell(item: &CheckItem) -> String {
    let mut notes = Vec::new();
    if let Some(security) = &item.security {
        // The pin is itself an advisory's fix version; under the shorten mode its window is the
        // security window, so merging a security bump stops failing the very next gate run.
        let mut note = security_note(security);
        if security.applied {
            note.push_str("; security window applied");
        }
        notes.push(note);
    }
    if item.graph_held {
        notes.push("graph-held".to_string());
    }
    if let Some(graph_floor) = &item.graph_floor {
        // "graph floor", not bare "floor": beside a violation a bare "floor 0.4.4" reads as the
        // version a fix would land on, but this is the resolved graph's lower bound — the
        // remediation target is the newest matured release at/above it, which may differ.
        notes.push(format!("graph floor {graph_floor}"));
    }
    if let Some(error) = &item.error {
        notes.push(error.message.clone());
    }
    notes.join("; ")
}

/// Render the "Used by" column for one dependency: the member packages by name (or by path under
/// `paths`). Blank when unattributed; with `list_all`, every member on its own line (a multi-line
/// cell, so the row's other columns stay on the first line); otherwise the shortest label plus a
/// `(+N others)` count, keeping the summarized cell narrow. A transitive dependency (`!direct`) is
/// the members that *reach* it, prefixed `via …` so it does not read as a direct declarer.
fn members_cell(members: &[MemberRef], list_all: bool, paths: bool, direct: bool) -> String {
    let mut labels: Vec<String> = members
        .iter()
        .map(|member| {
            if paths {
                path_label(&member.path)
            } else {
                member.name.clone()
            }
        })
        .collect();
    labels.sort();
    labels.dedup();
    if labels.is_empty() {
        return String::new();
    }
    let cell = if list_all {
        labels.join("\n")
    } else {
        // Show the shortest label first to keep the column narrow; alphabetical breaks length ties.
        let first = labels
            .iter()
            .min_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)))
            .cloned()
            .unwrap_or_default();
        match labels.len() - 1 {
            0 => first,
            1 => format!("{first} (+1 other)"),
            n => format!("{first} (+{n} others)"),
        }
    };
    if direct { cell } else { format!("via {cell}") }
}

/// Render the `outdated` report.
#[must_use]
pub fn render_outdated(
    summary: &OutdatedSummary,
    items: &[OutdatedItem],
    warnings: &[Diagnostic],
    errors: &[Diagnostic],
    opts: &RenderOptions,
) -> String {
    let RenderOptions {
        use_color,
        list_packages,
        paths,
        show_projects,
        // Tips only appear in the mutation reports (`upgrade`/`fix`).
        no_suggestions: _,
        why,
    } = *opts;
    let mut out = String::new();
    if items.is_empty() {
        let incomplete = !errors.is_empty() || summary.skipped_stale_projects != 0;
        if summary.total == 0 && incomplete {
            out.push_str("No dependencies could be evaluated.\n");
        } else if summary.total == 0 {
            out.push_str("No dependencies to evaluate.\n");
        } else if incomplete {
            out.push_str("Some projects could not be evaluated.\n");
        } else if summary.total == summary.up_to_date {
            out.push_str("All dependencies are up to date.\n");
        } else {
            out.push_str("No dependencies match the current display filters.\n");
        }
    } else {
        let used_by = needs_used_by_column(items, |it| &it.project, |it| &it.members);
        // The errors below the table name the project a row failed in.
        let mut failed = items.iter().filter(|item| item.error.is_some());
        let first = failed.next().map(|item| &item.project);
        let several_failed = failed.any(|item| Some(&item.project) != first);
        let project = project_column_needed(
            items,
            show_projects || several_failed,
            |item| item.project.as_str(),
            |item| {
                (
                    item.name.clone(),
                    used_by.then(|| members_cell(&item.members, list_packages, paths, item.direct)),
                    item.current.clone(),
                    item.adoptable_target
                        .clone()
                        .unwrap_or_else(|| "—".to_string()),
                    outdated_latest_cell(item),
                    outdated_cooldown_cell(item),
                    outdated_status_cell(item),
                )
            },
        );
        let mut t = base_table(use_color);
        let mut header = vec!["Package"];
        if used_by {
            header.push("Used by");
        }
        if project {
            header.push("Project");
        }
        // "Cooldown" shows the newest candidate's age against its window as `age/window`
        // (e.g. `13d/14d` — almost adoptable); rows with no candidate show the bare window.
        header.extend(["Current", "Adoptable", "Latest", "Cooldown", "Status"]);
        t.set_header(header);
        for it in items {
            // Draw the eye to the version that can be taken now — including on a held row, where it
            // is the newest version safe to manually pin to.
            let adoptable = match &it.adoptable_target {
                Some(version) => cell_colored(version.clone(), ADOPTABLE_COLOR, use_color),
                None => Cell::new("—"),
            };
            let latest = outdated_latest_cell(it);
            let cooldown = outdated_cooldown_cell(it);
            let mut row = vec![cell_colored(it.name.clone(), PACKAGE_COLOR, use_color)];
            if used_by {
                row.push(Cell::new(members_cell(
                    &it.members,
                    list_packages,
                    paths,
                    it.direct,
                )));
            }
            if project {
                row.push(Cell::new(path_label(&it.project)));
            }
            row.push(Cell::new(&it.current));
            row.push(adoptable);
            row.push(Cell::new(latest));
            row.push(Cell::new(cooldown));
            let status_text = outdated_status_cell(it);
            row.push(cell_colored(
                status_text,
                status_color(it.status),
                use_color,
            ));
            t.add_row(row);
        }
        out.push_str(&dim_borders(&t.to_string(), use_color));
        out.push('\n');
    }
    if why {
        push_blocked_reasons(&mut out, items);
    }
    push_outdated_summary(&mut out, summary);
    push_diagnostics(
        &mut out,
        warnings,
        &with_row_errors(errors, items),
        use_color,
    );
    out
}

/// `errors`, followed by why rows of `items` failed, which the table has no room for.
///
/// What failed several rows of a project is one failure of that project.
fn with_row_errors(errors: &[Diagnostic], items: &[OutdatedItem]) -> Vec<Diagnostic> {
    let mut failures = errors.to_vec();
    for error in items.iter().filter_map(|item| item.error.as_ref()) {
        let known = failures.iter_mut().find(|failure| {
            failure.message == error.message
                && failure.kind == error.kind
                && failure.project == error.project
                && failure.tool == error.tool
        });
        match known {
            None => failures.push(error.clone()),
            Some(known) if known.package != error.package => known.package = None,
            Some(_) => {}
        }
    }
    failures
}

/// The `--why` block: one line per blocked row with the reason the upgrade resolve gave, in table
/// order, so the reader gets `upgrade --dry-run`'s explanation without running it.
fn push_blocked_reasons(out: &mut String, items: &[OutdatedItem]) {
    let blocked: Vec<&OutdatedItem> = items
        .iter()
        .filter(|item| item.status == OutdatedStatus::Blocked)
        .collect();
    if blocked.is_empty() {
        return;
    }
    out.push_str("why blocked:\n");
    for item in blocked {
        let target = item.adoptable_target.as_deref().unwrap_or("—");
        let reason = item
            .blocked_reason
            .as_deref()
            .unwrap_or("the resolver rejected this change");
        let _ = writeln!(out, "  {} {} → {target}: {reason}", item.name, item.current);
    }
}

fn push_outdated_summary(out: &mut String, summary: &OutdatedSummary) {
    let _ = write!(
        out,
        "\n{} adoptable · {} blocked · {} in cooldown · {} up-to-date · {} exempt · {} held · {} unknown-age",
        summary.adoptable,
        summary.blocked,
        summary.in_cooldown,
        summary.up_to_date,
        summary.exempt,
        summary.held,
        summary.unknown_age,
    );
    if summary.errors > 0 {
        let _ = write!(out, " · {} errors", summary.errors);
    }
    if summary.skipped_stale_projects > 0 {
        let _ = write!(
            out,
            " · {} stale {} skipped",
            summary.skipped_stale_projects,
            stale_project_word(summary.skipped_stale_projects),
        );
    }
    out.push('\n');
}

/// Render the `check` report.
#[must_use]
pub fn render_check(
    meta: &CheckMeta,
    summary: &CheckSummary,
    items: &[CheckItem],
    warnings: &[Diagnostic],
    errors: &[Diagnostic],
    opts: &RenderOptions,
) -> String {
    let RenderOptions {
        use_color,
        list_packages,
        paths,
        show_projects,
        // Tips only appear in the mutation reports (`upgrade`/`fix`).
        no_suggestions: _,
        why: _,
    } = *opts;
    let mut out = String::new();
    if items.is_empty() && errors.is_empty() && summary.skipped_stale_projects == 0 {
        // A gate that evaluated nothing has nothing to vouch for, so it does not claim a pass.
        if summary.checked == 0 {
            let _ = writeln!(out, "no dependencies to evaluate ({} scope).", meta.scope);
        } else {
            let _ = writeln!(
                out,
                "✓ {} dependencies pass the cooldown gate ({} scope).",
                summary.checked, meta.scope
            );
        }
    } else if !items.is_empty() {
        let used_by = needs_used_by_column(items, |it| &it.project, |it| &it.members);
        let project = project_column_needed(
            items,
            show_projects,
            |item| item.project.as_str(),
            |item| {
                (
                    item.name.clone(),
                    used_by.then(|| members_cell(&item.members, list_packages, paths, item.direct)),
                    item.current.clone(),
                    check_cooldown_cell(&item.window, item.age_days),
                    check_status_cell(item.status).label,
                    check_notes_cell(item),
                )
            },
        );
        let mut t = base_table(use_color);
        let mut header = vec!["Package"];
        if used_by {
            header.push("Used by");
        }
        if project {
            header.push("Project");
        }
        header.extend(["Version", "Cooldown", "Status", "Notes"]);
        t.set_header(header);
        for it in items {
            let StatusCell { label, color } = check_status_cell(it.status);
            let cooldown = check_cooldown_cell(&it.window, it.age_days);
            let notes = check_notes_cell(it);
            let mut row = vec![cell_colored(it.name.clone(), PACKAGE_COLOR, use_color)];
            if used_by {
                row.push(Cell::new(members_cell(
                    &it.members,
                    list_packages,
                    paths,
                    it.direct,
                )));
            }
            if project {
                row.push(Cell::new(path_label(&it.project)));
            }
            row.push(Cell::new(&it.current));
            row.push(Cell::new(cooldown));
            row.push(cell_colored(label, color, use_color));
            row.push(Cell::new(notes));
            t.add_row(row);
        }
        out.push_str(&dim_borders(&t.to_string(), use_color));
        out.push('\n');
    }
    let _ = write!(out, "\nchecked {}", summary.checked);
    if summary.direct > 0 {
        let _ = write!(out, " ({} direct)", summary.direct);
    }
    let skipped = summary.skipped_stale_projects;
    if skipped > 0 {
        let projects = stale_project_word(skipped);
        let _ = write!(out, " · {skipped} stale {projects} skipped");
    }
    let _ = write!(out, " · {} violations", summary.violations);
    // Keep every optional count on the summary line before the first diagnostic.
    for (count, label) in [
        (summary.acknowledged, "acknowledged"),
        (summary.allowed, "allowed"),
        (summary.exempt, "exempt"),
        (summary.unknown_age, "unknown-age"),
        (summary.errors, "errors"),
        (summary.security_relevant, "security-relevant"),
        (meta.unjudged.len(), "not judged"),
    ] {
        if count > 0 {
            let _ = write!(out, " · {count} {label}");
        }
    }
    out.push('\n');
    push_diagnostics(&mut out, warnings, errors, use_color);
    out
}

fn stale_project_word(count: usize) -> &'static str {
    if count == 1 { "project" } else { "projects" }
}

/// Render the `upgrade` report.
#[must_use]
pub fn render_upgrade(
    meta: &UpgradeMeta,
    summary: &UpgradeSummary,
    items: &[UpgradeRow],
    warnings: &[Diagnostic],
    errors: &[Diagnostic],
    opts: &RenderOptions,
) -> String {
    render_mutation("upgrade", meta, summary, items, warnings, errors, *opts)
}

/// Render the `fix` report.
#[must_use]
pub fn render_fix(
    meta: &UpgradeMeta,
    summary: &UpgradeSummary,
    items: &[UpgradeRow],
    warnings: &[Diagnostic],
    errors: &[Diagnostic],
    opts: &RenderOptions,
) -> String {
    render_mutation("fix", meta, summary, items, warnings, errors, *opts)
}

/// One table row's worth of items: either a lone row or a batch of identical clean edge
/// corrections collapsed into a single row.
enum EdgeRenderUnit<'a> {
    Single(&'a UpgradeRow),
    Group(Vec<&'a UpgradeItem>),
}

/// Collapses identical clean edge corrections — same tool, project, package identity, binding
/// move, and action, with no per-edge detail — into one render unit each, keeping first-occurrence
/// order. A run that restores the same `windows-sys 0.52.0 → 0.59.0` binding for a dozen
/// dependents reads as one row naming them, not a dozen rows differing only in the dependent.
/// Tool, project, and registry are part of the identity: the same correction in two projects (or
/// for a same-named package from another registry) is two facts, and merging them would attribute
/// one project's edges to the other. Detail-carrying rows (held, unaddressable,
/// rebound-with-reason) stay individual: their details are per-edge facts.
fn group_edge_corrections(items: &[UpgradeRow]) -> Vec<EdgeRenderUnit<'_>> {
    type GroupKey<'a> = (
        &'a str,
        &'a str,
        &'a str,
        Option<&'a str>,
        &'a str,
        &'a str,
        &'static str,
    );
    let mut units: Vec<EdgeRenderUnit<'_>> = Vec::new();
    let mut group_index: std::collections::HashMap<GroupKey<'_>, usize> =
        std::collections::HashMap::new();
    for row in items {
        let groupable = row.change().and_then(|item| {
            let edge = item.edge.as_ref().filter(|edge| {
                matches!(
                    edge.action,
                    cooldown_core::EdgeBindingAction::Restored
                        | cooldown_core::EdgeBindingAction::Canonicalized
                ) && edge.detail.is_none()
            })?;
            Some((item, edge))
        });
        let Some((item, edge)) = groupable else {
            units.push(EdgeRenderUnit::Single(row));
            continue;
        };
        let key = (
            item.tool.as_str(),
            item.project.as_str(),
            item.name.as_str(),
            item.registry.as_deref(),
            item.from.as_str(),
            item.to.as_str(),
            edge.action.wire_value(),
        );
        if let Some(&index) = group_index.get(&key) {
            if let Some(EdgeRenderUnit::Group(group)) = units.get_mut(index) {
                group.push(item);
            } else {
                // `group_index` only ever records indices of `Group` units pushed right below, so
                // this arm should be unreachable.
                // Should the invariant ever break, an extra standalone row beats silently dropping
                // the correction from the mutation report.
                units.push(EdgeRenderUnit::Single(row));
            }
        } else {
            group_index.insert(key, units.len());
            units.push(EdgeRenderUnit::Group(vec![item]));
        }
    }
    units
}

/// The status cells for a collapsed correction group: the singular phrasing when the group holds
/// one edge, the dependent roster (capped) when it holds several.
fn edge_group_status(group: &[&UpgradeItem]) -> MutationStatus {
    const SHOWN: usize = 3;
    let (Some(first), Some(edge)) = (group.first(), group.first().and_then(|it| it.edge.as_ref()))
    else {
        return MutationStatus {
            status: "planned",
            reason: String::new(),
            color: Color::Cyan,
        };
    };
    if group.len() == 1 {
        return edge_status(first, edge);
    }
    let mut labels: Vec<String> = group
        .iter()
        .filter_map(|it| it.edge.as_ref())
        .map(|edge| {
            // Same-name/version dependents from different sources are distinct facts; the
            // source label keeps them tellable apart, matching the single-row phrasing.
            let source = edge
                .dependent_source
                .as_deref()
                .map(|source| format!(" ({source})"))
                .unwrap_or_default();
            format!("{} {}{source}", edge.dependent, edge.dependent_version)
        })
        .collect();
    labels.sort();
    let mut list = labels
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if labels.len() > SHOWN {
        let _ = write!(list, ", +{} more", labels.len() - SHOWN);
    }
    let subject = format!(
        "{} dependents' {} edge bindings ({list})",
        labels.len(),
        first.name
    );
    match edge.action {
        cooldown_core::EdgeBindingAction::Canonicalized => MutationStatus {
            status: "canonicalized",
            reason: format!("{subject} bound to the canonical satisfying locked version"),
            color: Color::Green,
        },
        _ => MutationStatus {
            status: "restored",
            reason: format!(
                "kept {} for {} dependents ({list}); the re-resolve had rebound them to {}",
                first.to,
                labels.len(),
                first.from
            ),
            color: Color::Green,
        },
    }
}

/// The From cell of a mutation row.
///
/// A restored edge row's `from` is the re-resolve's transient binding and its `to` the binding
/// the lock kept, so the lock never left `to`: the row shows `to → to`, and its reason names the
/// transient binding.
fn from_cell(it: &UpgradeItem) -> &str {
    match &it.edge {
        Some(edge) if edge.action == cooldown_core::EdgeBindingAction::Restored => &it.to,
        _ => &it.from,
    }
}

/// The Status/Reason cells of one mutation row — both cells share the color.
struct MutationStatus {
    /// The one-word status cell.
    status: &'static str,
    /// The reason/detail cell; empty for a clean apply.
    reason: String,
    color: Color,
}

/// The status cells for a lock-edge *binding* row: the outcome word names the edge-policy
/// result and the reason names the dependent whose edge moved.
fn edge_status(it: &UpgradeItem, edge: &UpgradeEdgeInfo) -> MutationStatus {
    let source = edge
        .dependent_source
        .as_deref()
        .map(|source| format!(" ({source})"))
        .unwrap_or_default();
    let dependent = format!("{} {}{source}", edge.dependent, edge.dependent_version);
    let subject = format!("{dependent}'s {} edge binding", it.name);
    match edge.action {
        cooldown_core::EdgeBindingAction::Restored => MutationStatus {
            status: "restored",
            reason: format!(
                "kept {} for {dependent}; the re-resolve had rebound it to {}",
                it.to, it.from
            ),
            color: Color::Green,
        },
        cooldown_core::EdgeBindingAction::Canonicalized => MutationStatus {
            status: "canonicalized",
            reason: format!("{subject} bound to the canonical satisfying locked version"),
            color: Color::Green,
        },
        cooldown_core::EdgeBindingAction::Rebound => MutationStatus {
            status: "rebound",
            reason: match &edge.detail {
                Some(detail) => format!("the re-resolve moved {subject}; left as bound: {detail}"),
                None => format!("the re-resolve moved {subject}; left as bound"),
            },
            color: Color::Yellow,
        },
        cooldown_core::EdgeBindingAction::Held => MutationStatus {
            status: "held",
            reason: match &edge.detail {
                Some(detail) => format!("{subject} left in place: {detail}"),
                None => format!("{subject} left in place; correction withheld"),
            },
            color: Color::Yellow,
        },
        cooldown_core::EdgeBindingAction::Unaddressable => MutationStatus {
            status: "unaddressable",
            reason: match &edge.detail {
                Some(detail) => format!("{subject} could not be corrected: {detail}"),
                None => format!("{subject} could not be corrected safely"),
            },
            color: Color::Yellow,
        },
    }
}

/// The status cells for one mutation row, plus the security annotation a fast-tracked row
/// carries.
///
/// `committed` is false for a `--dry-run`, whose rows carry the outcome the real run *would*
/// have produced; the security clause is then phrased in that mood rather than claiming an
/// adoption the run never made.
///
/// An edge row reports a lock-edge *binding* move (the From/To cells are binding versions), so
/// its status word names the edge-policy outcome and its reason names the dependent whose edge
/// moved.
fn mutation_status(it: &UpgradeItem, committed: bool) -> MutationStatus {
    if let Some(edge) = &it.edge {
        return edge_status(it, edge);
    }
    let cells = plain_status(it);
    // Say what a security-relevant move fixes, and — when the security window is what made the
    // target eligible this early — that the fast-track is the reason it was in play at all.
    let Some(security) = &it.security else {
        return cells;
    };
    let mut note = security_note(security);
    if security.applied {
        // `SecurityInfo::applied` is about the *window*, not the mutation.
        // A fast-tracked candidate the transitive gate rejected was eligible, never adopted;
        // and a dry run adopted nothing at all, however its rows are labelled.
        note.push_str(match (it.applied, committed) {
            (true, true) => "; adopted on the security window",
            (true, false) => "; would adopt on the security window",
            (false, _) => "; eligible on the security window",
        });
    }
    MutationStatus {
        reason: if cells.reason.is_empty() {
            note
        } else {
            format!("{}; {note}", cells.reason)
        },
        ..cells
    }
}

/// The status cells for a version-change row, before any security annotation.
///
/// The applied word is per-item, not per-command: a too-fresh pin an `upgrade` rolls back is
/// `downgraded`, not `upgraded`.
/// A held-back cross-major is a `skipped` row whose reason is `needs --major`, or its message when
/// it is another package that would cross; a clean apply has an empty reason because Status already
/// says it, unless the move made room for another package.
fn plain_status(it: &UpgradeItem) -> MutationStatus {
    if it.applied {
        MutationStatus {
            status: if it.downgrade {
                "downgraded"
            } else {
                "upgraded"
            },
            reason: it
                .made_room_for
                .as_ref()
                .map(|held| format!("made room for {held}"))
                .unwrap_or_default(),
            color: Color::Green,
        }
    } else if let Some(sk) = &it.skipped {
        MutationStatus {
            status: "skipped",
            reason: if sk.reason == SkipReason::NeedsMajor && sk.offending.is_none() {
                "needs --major".to_string()
            } else {
                sk.message.clone()
            },
            color: Color::Yellow,
        }
    } else if let Some(e) = &it.error {
        MutationStatus {
            status: "failed",
            reason: e.message.clone(),
            color: Color::Red,
        }
    } else {
        MutationStatus {
            status: "planned",
            reason: String::new(),
            color: Color::Cyan,
        }
    }
}

/// The labels of the public registries the paired lock writers name, which an addition or
/// removal row leaves for `--json` rather than repeat on every row.
const PUBLIC_REGISTRIES: [&str; 3] = ["crates.io", "npm", "pypi"];

/// The status cells of an addition or removal row: its word, and the label of a source other than
/// a public registry, which tells apart two releases of one version from different sources.
fn membership_status(status: &'static str, entry: &LockEntry) -> MutationStatus {
    let label = entry
        .registry
        .as_deref()
        .filter(|label| !PUBLIC_REGISTRIES.contains(label));
    MutationStatus {
        status,
        reason: label.unwrap_or_default().to_string(),
        color: Color::Green,
    }
}

/// The text of the end an addition or removal row does not have.
const MISSING_END: &str = "—";

/// The cells one mutation table row shows, the project column aside.
struct MutationCells<'a> {
    name: &'a str,
    members: &'a [MemberRef],
    direct: bool,
    from: &'a str,
    to: &'a str,
    status: MutationStatus,
}

impl<'a> MutationCells<'a> {
    /// The cells of the version change or edge row `it`, with the status cells `status`.
    fn of_change(it: &'a UpgradeItem, status: MutationStatus) -> Self {
        MutationCells {
            name: &it.name,
            members: &it.members,
            direct: it.direct,
            from: from_cell(it),
            to: &it.to,
            status,
        }
    }

    /// The cells of `row` shown alone.
    fn of_row(row: &'a UpgradeRow, committed: bool) -> Self {
        match row {
            UpgradeRow::Change(it) => MutationCells::of_change(it, mutation_status(it, committed)),
            UpgradeRow::Added(entry) => MutationCells {
                name: &entry.name,
                members: &[],
                direct: false,
                from: MISSING_END,
                to: &entry.version,
                status: membership_status("added", entry),
            },
            UpgradeRow::Removed(entry) => MutationCells {
                name: &entry.name,
                members: &[],
                direct: false,
                from: &entry.version,
                to: MISSING_END,
                status: membership_status("removed", entry),
            },
        }
    }
}

/// The summary's counts of the releases the locks gained and lost, each only when nonzero.
fn membership_summary_note(summary: &UpgradeSummary) -> String {
    let mut note = String::new();
    if summary.added > 0 {
        let _ = write!(note, " · {} added", summary.added);
    }
    if summary.removed > 0 {
        let _ = write!(note, " · {} removed", summary.removed);
    }
    note
}

fn edge_summary_note(summary: &UpgradeSummary) -> String {
    let mut note = String::new();
    if summary.edges_corrected > 0 {
        let _ = write!(note, " · {} edges corrected", summary.edges_corrected);
    }
    if summary.edges_rebound > 0 {
        let _ = write!(note, " · {} edges rebound", summary.edges_rebound);
    }
    if summary.edges_held > 0 {
        let _ = write!(note, " · {} edges held", summary.edges_held);
    }
    if summary.edges_unaddressable > 0 {
        let _ = write!(
            note,
            " · {} edges unaddressable",
            summary.edges_unaddressable
        );
    }
    note
}

fn mutation_project_column_needed(
    items: &[UpgradeRow],
    used_by: bool,
    opts: RenderOptions,
    committed: bool,
) -> bool {
    project_column_needed(items, opts.show_projects, UpgradeRow::project, |row| {
        let MutationCells {
            name,
            members,
            direct,
            from,
            to,
            status,
        } = MutationCells::of_row(row, committed);
        (
            name.to_owned(),
            used_by.then(|| members_cell(members, opts.list_packages, opts.paths, direct)),
            from.to_owned(),
            to.to_owned(),
            status.status,
            status.reason,
        )
    })
}

/// The report's lock line: what the run did (or deliberately did not do) to the lock.
fn lock_line(meta: &UpgradeMeta) -> &'static str {
    if meta.dry_run {
        "dry-run (lock untouched)"
    } else {
        match meta.lock_status {
            Some(cooldown_core::LockStatus::Current) => "lock re-verified",
            Some(cooldown_core::LockStatus::Stale) => "lock stale",
            Some(cooldown_core::LockStatus::Unknown) => "lock currency unknown",
            // A real run can end before the final verification (a failed edge normalization
            // terminates it after a batch already committed), so an absent status means
            // "not verified", never "untouched".
            None => "lock not verified",
        }
    }
}

/// The table of a mutation report's rows.
///
/// `committed` is false for a `--dry-run`, whose rows read as what the real run would do.
fn mutation_table(items: &[UpgradeRow], committed: bool, opts: RenderOptions) -> String {
    let RenderOptions {
        use_color,
        list_packages,
        paths,
        ..
    } = opts;
    let used_by = needs_used_by_column(items, UpgradeRow::project, |row| {
        row.change().map_or(&[][..], |it| it.members.as_slice())
    });
    let project = mutation_project_column_needed(items, used_by, opts, committed);
    let mut t = base_table(use_color);
    let mut header = vec!["Package"];
    if used_by {
        header.push("Used by");
    }
    if project {
        header.push("Project");
    }
    // No "Kind" column: for a `0.x` dep the semver-field kind (e.g. `minor`) contradicts a
    // `needs --major` result, and From/To already shows the size of the jump. "Status" is the
    // colored one-word outcome; "Reason" is the detail — empty for a clean upgrade (both share
    // the row's color).
    header.extend(["From", "To", "Status", "Reason"]);
    t.set_header(header);
    for unit in group_edge_corrections(items) {
        let (row_project, cells) = match &unit {
            EdgeRenderUnit::Single(row) => (row.project(), MutationCells::of_row(row, committed)),
            EdgeRenderUnit::Group(group) => {
                let Some(first) = group.first() else { continue };
                (
                    first.project.as_str(),
                    MutationCells::of_change(first, edge_group_status(group)),
                )
            }
        };
        let MutationCells {
            name,
            members,
            direct,
            from,
            to,
            status:
                MutationStatus {
                    status,
                    reason,
                    color,
                },
        } = cells;
        let mut row = vec![cell_colored(name, PACKAGE_COLOR, use_color)];
        if used_by {
            row.push(Cell::new(members_cell(
                members,
                list_packages,
                paths,
                direct,
            )));
        }
        if project {
            row.push(Cell::new(path_label(row_project)));
        }
        row.push(Cell::new(from));
        row.push(Cell::new(to));
        row.push(cell_colored(status, color, use_color));
        row.push(cell_colored(reason, color, use_color));
        t.add_row(row);
    }
    dim_borders(&t.to_string(), use_color)
}

fn render_mutation(
    verb: &str,
    meta: &UpgradeMeta,
    summary: &UpgradeSummary,
    items: &[UpgradeRow],
    warnings: &[Diagnostic],
    errors: &[Diagnostic],
    opts: RenderOptions,
) -> String {
    let RenderOptions {
        use_color,
        // The table reads its column options itself.
        list_packages: _,
        paths: _,
        show_projects: _,
        no_suggestions,
        // The `--why` block belongs to the outdated table alone.
        why: _,
    } = opts;
    let mut out = String::new();
    // A lock may have changed without a row: some tools' locks cannot be compared, and one that
    // cannot be read at the end counts as changed.
    let unlisted = meta.applied && !items.iter().any(UpgradeRow::applied);
    if !items.is_empty() {
        // Explicit, not inferred from an absent lock status: a real run can end before the
        // final lock verification with a batch already committed, and its rows must not read
        // as a dry run's.
        let committed = !meta.dry_run;
        out.push_str(&mutation_table(items, committed, opts));
        out.push('\n');
    }
    if unlisted {
        let _ = writeln!(out, "Changes to the lock could not be listed.");
    } else if items.is_empty() && !errors.is_empty() {
        let _ = writeln!(out, "Could not complete the {verb}.");
    } else if items.is_empty() {
        let _ = writeln!(out, "Nothing to {verb}.");
    }
    let lock = lock_line(meta);
    // The held-back `needs --major` rows are counted in `skipped`; break out how many so the user
    // sees what is merely a flag away.
    let names = major_held_back(items);
    let needs_major = items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter(|it| {
            it.skipped
                .as_ref()
                .is_some_and(|s| s.reason == SkipReason::NeedsMajor)
        })
        .count();
    let major_note = if needs_major == 0 {
        String::new()
    } else {
        format!(" ({needs_major} need --major)")
    };
    let membership_note = membership_summary_note(summary);
    let edge_note = edge_summary_note(summary);
    let _ = writeln!(
        out,
        "\n{} applied{} · {} skipped{} · {} errors{} · {}",
        summary.applied,
        membership_note,
        summary.skipped,
        major_note,
        summary.errors,
        edge_note,
        lock
    );
    if meta.build.requested {
        let _ = writeln!(
            out,
            "build: {}",
            match meta.build.ok {
                Some(true) => "ok",
                Some(false) => "FAILED",
                None => "not run",
            }
        );
    }
    if !no_suggestions {
        push_major_card(&mut out, &names, use_color);
    }
    push_diagnostics(&mut out, warnings, errors, use_color);
    out
}

/// The distinct package names of the cross-major updates held back as `needs --major` rows (sorted,
/// deduped across projects) — the count and subjects the suggestion card reports.
///
/// A row that another package's major holds is no major update itself.
fn major_held_back(items: &[UpgradeRow]) -> Vec<&str> {
    let mut names: Vec<&str> = items
        .iter()
        .filter_map(UpgradeRow::change)
        .filter(|it| {
            it.skipped
                .as_ref()
                .is_some_and(|s| s.reason == SkipReason::NeedsMajor && s.offending.is_none())
        })
        .map(|it| it.name.as_str())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// Colors for the suggestion card (applied only when coloring is on).
const CARD_BORDER: &str = "\x1b[36m"; // cyan box
const CARD_TITLE: &str = "\x1b[1;36m"; // bold-cyan "Tip" title
const CARD_CMD: &str = "\x1b[1;32m"; // bold-green command
const ANSI_RESET: &str = "\x1b[0m";
/// Horizontal padding inside the card, and how far the whole card is indented from the margin.
const CARD_PAD: usize = 2;
const CARD_INDENT: &str = "  ";

fn paint(text: &str, ansi: &str, use_color: bool) -> String {
    if use_color {
        format!("{ansi}{text}{ANSI_RESET}")
    } else {
        text.to_string()
    }
}

/// Render a free-floating "Tip" card suggesting the `cooldown upgrade --major` command that adopts the
/// held-back cross-major updates (plain `--major` takes them all; the user scopes with `-p` to subset).
///
/// It is a hand-drawn rounded box with a titled top border, a colored frame, and the command set
/// apart in green — there is no lightweight Rust equivalent of JS's `boxen`, and drawing it directly
/// keeps full control of color without fighting a table renderer's ANSI-vs-width accounting. Indented
/// so it reads as an aside. Suppressed by `--no-suggestions` (the caller checks that).
fn push_major_card(out: &mut String, names: &[&str], use_color: bool) {
    if names.is_empty() {
        return;
    }
    // Plain `--major` adopts every held-back cross-major (the rows above); a `-p` list would only be
    // needed to take a subset, which the table already makes visible.
    let cmd = String::from("cooldown upgrade --major");
    let subject = if names.len() == 1 {
        "1 package has".to_string()
    } else {
        format!("{} packages have", names.len())
    };
    let them = if names.len() == 1 { "it" } else { "them" };

    // (line, is_command); empty lines are vertical padding inside the box.
    let rows = [
        (String::new(), false),
        (format!("{subject} a major update available."), false),
        (format!("To upgrade {them}, run:"), false),
        (String::new(), false),
        (cmd, true),
        (String::new(), false),
    ];
    let inner = rows
        .iter()
        .map(|(line, _)| line.chars().count())
        .max()
        .unwrap_or(0);
    let span = inner + CARD_PAD * 2;

    // Top border carrying the title: `╭─ Tip ─────╮`.
    let title = "─ Tip ";
    let fill = "─".repeat(span.saturating_sub(title.chars().count()));
    let top = if use_color {
        format!(
            "{CARD_BORDER}╭─ {ANSI_RESET}{CARD_TITLE}Tip{ANSI_RESET}{CARD_BORDER} {fill}╮{ANSI_RESET}"
        )
    } else {
        format!("╭{title}{fill}╮")
    };
    let bar = paint("│", CARD_BORDER, use_color);
    let bottom = paint(&format!("╰{}╯", "─".repeat(span)), CARD_BORDER, use_color);

    let _ = writeln!(out);
    let _ = writeln!(out, "{CARD_INDENT}{top}");
    for (line, is_cmd) in &rows {
        let body = if *is_cmd {
            paint(line, CARD_CMD, use_color)
        } else {
            line.clone()
        };
        let right = " ".repeat(inner - line.chars().count());
        let pad = " ".repeat(CARD_PAD);
        let _ = writeln!(out, "{CARD_INDENT}{bar}{pad}{body}{right}{pad}{bar}");
    }
    let _ = writeln!(out, "{CARD_INDENT}{bottom}");
}

/// Render the `explain` decision and derivation.
pub fn render_explain(
    meta: &ExplainMeta,
    steps: &[ExplainStep],
    warnings: &[Diagnostic],
    errors: &[Diagnostic],
    use_color: bool,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "effective window: {} (decided by {})",
        fmt_days(meta.effective.min_age_days),
        meta.effective.decided_by
    );
    let _ = writeln!(out, "project: {}", meta.project);
    if let Some(r) = &meta.registry {
        let _ = writeln!(out, "registry: {r}");
    }
    // The decision the window feeds into: one verdict per resolved version, exactly as `outdated`
    // would show it, with the reason behind a blocked one — the answer to "why is this blocked?"
    // without an `upgrade --dry-run` over the whole graph.
    for verdict in &meta.verdicts {
        let versions = match &verdict.adoptable_target {
            Some(target) => format!("{} → {target}", verdict.current),
            None => verdict.current.clone(),
        };
        // A row still cooling names the release it is cooling towards, which the versions alone
        // do not show.
        let latest = verdict
            .latest
            .as_ref()
            .filter(|latest| {
                latest.version != verdict.current
                    && verdict.adoptable_target.as_deref() != Some(latest.version.as_str())
            })
            .map(|latest| format!("latest {}, ", latest.version))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "verdict: {versions} {} ({latest}cooldown {})",
            outdated_status_cell(verdict),
            outdated_cooldown_cell(verdict)
        );
        if let Some(reason) = &verdict.blocked_reason {
            let _ = writeln!(out, "  reason: {reason}");
        }
    }
    if !meta.declarations.is_empty() {
        out.push_str("declared by:\n");
        for declaration in &meta.declarations {
            let mut line = format!(
                "  {} ({}): {}",
                declaration.member.name,
                declaration.member.path,
                declaration.range.as_deref().unwrap_or("no range")
            );
            if let Some(resolved) = &declaration.resolved {
                let _ = write!(line, " → {resolved}");
            }
            if !declaration.fields.is_empty() {
                let _ = write!(line, " [{}]", declaration.fields.join(", "));
            }
            if declaration.excluded {
                line.push_str(" (excluded)");
            }
            let _ = writeln!(out, "{line}");
        }
    }
    if !meta.excluded_members.is_empty() {
        // The declarations the run ignores, so an update the excluded members would otherwise veto
        // (a pnpm importer on another line) is explained rather than silently allowed.
        let excluded: Vec<String> = meta
            .excluded_members
            .iter()
            .map(|member| format!("{} ({})", member.name, member.path))
            .collect();
        let _ = writeln!(
            out,
            "excluded members: {} (declarations ignored by exclude-folders/exclude-packages or the selection)",
            excluded.join(", ")
        );
    }
    out.push('\n');
    let mut t = base_table(use_color);
    t.set_header(vec![
        "Layer", "Field", "Selector", "Window", "Applied", "Note",
    ]);
    for s in steps {
        let applied = if s.applied { "✓" } else { "" };
        let color = if s.applied {
            Color::Green
        } else {
            Color::DarkGrey
        };
        t.add_row(vec![
            Cell::new(&s.layer),
            Cell::new(&s.field),
            Cell::new(s.selector.clone().unwrap_or_default()),
            Cell::new(s.min_age_days.map(fmt_days).unwrap_or_default()),
            cell_colored(applied, color, use_color),
            Cell::new(&s.note),
        ]);
    }
    out.push_str(&dim_borders(&t.to_string(), use_color));
    out.push('\n');
    push_diagnostics(&mut out, warnings, errors, use_color);
    out
}

fn push_diagnostics(
    out: &mut String,
    warnings: &[Diagnostic],
    errors: &[Diagnostic],
    _use_color: bool,
) {
    for w in warnings {
        let pkg = w.package.as_deref().unwrap_or("");
        let _ = writeln!(out, "warning [{}] {} {}", w.kind, pkg, w.message);
    }
    for e in errors {
        let _ = writeln!(out, "error [{}] {} {}", e.kind, error_subject(e), e.message);
    }
}

/// What an error is about: its package and the project below the root it is in, or else the project
/// and file it names, so an error that stopped a whole project says which one.
fn error_subject(error: &Diagnostic) -> String {
    match (&error.package, &error.project, &error.path) {
        (Some(package), Some(project), _) if project != "." => format!("{package} in {project}"),
        (Some(package), ..) => package.clone(),
        (None, Some(project), Some(path)) => format!("{project} ({path})"),
        (None, Some(project), None) => project.clone(),
        (None, None, Some(path)) => path.clone(),
        (None, None, None) => String::new(),
    }
}

/// Map a core [`Status`] to a `check` finding status. `UpToDate`/`Exempt` are not findings.
#[must_use]
pub fn check_status_of(status: Status, acknowledged: bool) -> Option<CheckStatus> {
    if acknowledged {
        return Some(CheckStatus::Acknowledged);
    }
    match status {
        Status::CurrentInCooldown => Some(CheckStatus::Violation),
        Status::UnknownAge => Some(CheckStatus::UnknownAge),
        // `UpToDate`/`Exempt` are passing, not findings. The remaining variants
        // (`Adoptable`/`InCooldown`/`Held`) are not produced by check_pin, but
        // map defensively to "not a finding".
        Status::UpToDate
        | Status::Exempt
        | Status::Adoptable
        | Status::InCooldown
        | Status::Held => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        RenderOptions, check_cooldown_cell, check_notes_cell, has_distinct_project, members_cell,
        mutation_status, outdated_status_cell, path_label, push_diagnostics, render_check,
        render_explain, render_fix, render_outdated, render_upgrade, stale_project_word,
    };
    use crate::{
        BuildInfo, CheckItem, CheckMeta, CheckStatus, CheckSummary, EffectiveInfo,
        ExplainDeclaration, ExplainMeta, LatestInfo, LockEntry, OutdatedItem, OutdatedStatus,
        OutdatedSummary, SecurityInfo, SkippedInfo, UpgradeItem, UpgradeMeta, UpgradeRow,
        UpgradeSummary, Window,
    };
    use cooldown_core::{Diagnostic, DiagnosticKind, MemberRef, SkipReason, UpdateKind};
    use indoc::indoc;

    /// `items` as the version-change rows of a report.
    fn changes(items: &[UpgradeItem]) -> Vec<UpgradeRow> {
        items
            .iter()
            .map(|item| UpgradeRow::Change(Box::new(item.clone())))
            .collect()
    }

    /// An error about a package names it and its project; one that stopped a whole project names the
    /// project and the file it concerns instead of leaving the slot empty.
    #[test]
    fn an_error_line_names_its_package_or_else_its_project_and_file() {
        let project = Diagnostic::new(DiagnosticKind::ToolFailed, "tool `cargo` failed")
            .with_project("nested")
            .with_path("Cargo.toml");
        let package = project.clone().with_package("regex");
        let mut out = String::new();
        push_diagnostics(&mut out, &[], &[project, package], false);
        assert_eq!(
            out,
            indoc! {"
                error [tool_failed] nested (Cargo.toml) tool `cargo` failed
                error [tool_failed] regex in nested tool `cargo` failed
            "}
        );
    }

    /// The report hands edge rows source labels, which the reason shows as they are.
    #[test]
    fn rebound_status_shows_the_labelled_source_detail() {
        let mut item = needs_major_item("foo", "1.0.0", "1.0.0", UpdateKind::Patch, ".");
        item.applied = true;
        item.skipped = None;
        item.edge = Some(crate::UpgradeEdgeInfo {
            dependent: "app".to_string(),
            dependent_version: "0.1.0".to_string(),
            dependent_source: Some("git:example.com".to_string()),
            action: cooldown_core::EdgeBindingAction::Rebound,
            detail: Some(
                r#"the binding target changed: "foo 1.0.0 (git:example.com#1)" → "foo 1.0.0 (git:example.com#2)""#
                    .to_string(),
            ),
        });

        let status = mutation_status(&item, true);

        assert_eq!(
            status.reason,
            r#"the re-resolve moved app 0.1.0 (git:example.com)'s foo edge binding; left as bound: the binding target changed: "foo 1.0.0 (git:example.com#1)" → "foo 1.0.0 (git:example.com#2)""#
        );
    }

    #[test]
    fn identical_clean_edge_corrections_collapse_into_one_row_naming_dependents() {
        use super::{EdgeRenderUnit, edge_group_status, group_edge_corrections};
        let restored_edge = |dependent: &str| {
            let mut item =
                needs_major_item("windows-sys", "0.52.0", "0.59.0", UpdateKind::Minor, ".");
            item.applied = true;
            item.skipped = None;
            item.edge = Some(crate::UpgradeEdgeInfo {
                dependent: dependent.to_string(),
                dependent_version: "1.0.0".to_string(),
                dependent_source: None,
                action: cooldown_core::EdgeBindingAction::Restored,
                detail: None,
            });
            item
        };
        let items = vec![
            restored_edge("fd-lock"),
            restored_edge("fs-set-times"),
            restored_edge("rustix"),
            restored_edge("winx"),
        ];
        let items = changes(&items);
        let units = group_edge_corrections(&items);
        assert_eq!(units.len(), 1, "four identical corrections are one row");
        let EdgeRenderUnit::Group(group) = &units[0] else {
            panic!("expected a grouped unit");
        };
        let status = edge_group_status(group);
        assert_eq!(status.status, "restored");
        assert!(
            status.reason.starts_with("kept 0.59.0 for 4 dependents ("),
            "{}",
            status.reason
        );
        assert!(status.reason.contains("fd-lock 1.0.0"));
        assert!(
            status.reason.contains("+1 more"),
            "roster caps at three names: {}",
            status.reason
        );
        // A detail-carrying held row for the same package must stay its own unit.
        let mut held = restored_edge("held-dep");
        if let Some(edge) = held.edge.as_mut() {
            edge.action = cooldown_core::EdgeBindingAction::Held;
            edge.detail = Some("verification failed".to_string());
        }
        let mixed = vec![restored_edge("fd-lock"), held];
        assert_eq!(group_edge_corrections(&changes(&mixed)).len(), 2);
        // The same correction observed in a different project (or registry) is a different fact;
        // merging would attribute one project's edges to the other.
        let mut other_project = restored_edge("fs-set-times");
        other_project.project = "other-project".to_string();
        let mut other_registry = restored_edge("fd-lock");
        other_registry.registry = Some("registry.example.com".to_string());
        let cross = vec![
            restored_edge("fd-lock"),
            restored_edge("fs-set-times"),
            other_project,
            other_registry,
        ];
        assert_eq!(
            group_edge_corrections(&changes(&cross)).len(),
            3,
            "cross-project and cross-registry corrections stay separate"
        );
    }

    /// A restored edge row for `name`: the re-resolve bound `dependent`'s edge to `transient`,
    /// and the lock kept `kept`, so the row's `from` is the transient binding.
    fn restored_edge_item(name: &str, transient: &str, kept: &str, dependent: &str) -> UpgradeItem {
        UpgradeItem {
            index: None,
            applied: true,
            skipped: None,
            edge: Some(crate::UpgradeEdgeInfo {
                dependent: dependent.to_string(),
                dependent_version: "0.14.6".to_string(),
                dependent_source: Some("crates.io".to_string()),
                action: cooldown_core::EdgeBindingAction::Restored,
                detail: None,
            }),
            ..needs_major_item(name, transient, kept, UpdateKind::Minor, ".")
        }
    }

    /// The whitespace-separated cells of the rendered table row that starts with `name`.
    fn row_cells<'a>(out: &'a str, name: &str) -> Vec<&'a str> {
        out.lines()
            .map(str::split_whitespace)
            .map(Iterator::collect::<Vec<_>>)
            .find(|cells| cells.first() == Some(&name))
            .unwrap_or_default()
    }

    /// A restored edge keeps the lock's binding, so its row shows the kept version in both From
    /// and To instead of a move backwards from the re-resolve's transient binding, which the
    /// reason names instead.
    #[test]
    fn a_restored_edge_row_shows_the_kept_binding_both_ways() {
        let out = render_upgrade_of(&[restored_edge_item(
            "itertools",
            "0.14.0",
            "0.11.0",
            "prost-derive",
        )]);

        assert_eq!(
            row_cells(&out, "itertools"),
            [
                "itertools",
                "0.11.0",
                "0.11.0",
                "restored",
                "kept",
                "0.11.0",
                "for",
                "prost-derive",
                "0.14.6",
                "(crates.io);",
                "the",
                "re-resolve",
                "had",
                "rebound",
                "it",
                "to",
                "0.14.0",
            ],
            "{out}"
        );
    }

    /// A collapsed group of restorations reads the same way, naming every dependent it kept.
    #[test]
    fn a_restored_edge_group_row_shows_the_kept_binding_both_ways() {
        let out = render_upgrade_of(&[
            restored_edge_item("windows-sys", "0.59.0", "0.52.0", "fd-lock"),
            restored_edge_item("windows-sys", "0.59.0", "0.52.0", "rustix"),
        ]);

        assert_eq!(
            row_cells(&out, "windows-sys"),
            [
                "windows-sys",
                "0.52.0",
                "0.52.0",
                "restored",
                "kept",
                "0.52.0",
                "for",
                "2",
                "dependents",
                "(fd-lock",
                "0.14.6",
                "(crates.io),",
                "rustix",
                "0.14.6",
                "(crates.io));",
                "the",
                "re-resolve",
                "had",
                "rebound",
                "them",
                "to",
                "0.59.0",
            ],
            "{out}"
        );
    }

    /// Members whose name is the given string and whose path is `path/<name>`.
    fn members(names: &[&str]) -> Vec<MemberRef> {
        names
            .iter()
            .map(|name| MemberRef {
                name: (*name).to_string(),
                path: format!("path/{name}"),
            })
            .collect()
    }

    #[test]
    fn cooldown_cell_shows_age_over_window_then_falls_back_to_bare_window() {
        use super::cooldown_cell;
        use crate::Window;

        let window = |clamped_by: Option<&str>| Window {
            min_age_days: 14.0,
            source: "default".into(),
            clamped_by: clamped_by.map(str::to_string),
            shortened_by: None,
        };

        // A newer candidate reads as `age/window` — 13 days into a 14-day cooldown.
        assert_eq!(cooldown_cell(&window(None), Some(13.0), None), "13d/14d");
        assert_eq!(cooldown_cell(&window(None), Some(0.02), None), "0d/14d");
        assert_eq!(cooldown_cell(&window(None), Some(1.5), None), "2d/14d");
        // No newer candidate (up to date, commit pin) → just the policy window.
        assert_eq!(cooldown_cell(&window(None), None, None), "14d");
        // A stricter native/registry clamp is appended either way.
        assert_eq!(
            cooldown_cell(&window(Some("native")), Some(2.0), None),
            "2d/14d (≥native)"
        );
        assert_eq!(
            cooldown_cell(&window(Some("native")), None, None),
            "14d (≥native)"
        );
        let shortened = Window {
            min_age_days: 1.0,
            source: "advisories".into(),
            clamped_by: None,
            shortened_by: Some("GHSA-wcg3-cvx6-7396".into()),
        };
        assert_eq!(
            cooldown_cell(&shortened, Some(2.0), None),
            "2d/1d (security GHSA-wcg3-cvx6-7396)"
        );
        // Under `--countdown soonest` the cooldown refers to a version no other column names, so it
        // is appended in parentheses (after any clamp).
        assert_eq!(
            cooldown_cell(&window(None), Some(4.0), Some("0.15.17")),
            "4d/14d (0.15.17)"
        );
        assert_eq!(
            cooldown_cell(&window(Some("native")), Some(4.0), Some("0.15.17")),
            "4d/14d (≥native) (0.15.17)"
        );
    }

    #[test]
    fn check_cooldown_cell_always_shows_age_over_window() {
        let window = |clamped_by: Option<&str>| Window {
            min_age_days: 14.0,
            source: "default".into(),
            clamped_by: clamped_by.map(str::to_string),
            shortened_by: None,
        };

        assert_eq!(check_cooldown_cell(&window(None), Some(0.02)), "0d/14d");
        assert_eq!(check_cooldown_cell(&window(None), None), "?/14d");
        assert_eq!(
            check_cooldown_cell(&window(Some("native")), Some(2.0)),
            "2d/14d (≥native)"
        );
        let shortened = Window {
            min_age_days: 1.0,
            source: "advisories".into(),
            clamped_by: Some("org-floor".into()),
            shortened_by: Some("GHSA-wcg3-cvx6-7396".into()),
        };
        assert_eq!(
            check_cooldown_cell(&shortened, Some(2.0)),
            "2d/1d (≥org-floor) (security GHSA-wcg3-cvx6-7396)"
        );
    }

    #[test]
    fn members_cell_blank_when_unattributed() {
        assert_eq!(members_cell(&[], false, false, true), "");
        assert_eq!(members_cell(&[], true, true, false), "");
    }

    #[test]
    fn members_cell_shows_shortest_name_first_then_count() {
        // The shortest label leads (keeps the column narrow); alphabetical breaks length ties.
        assert_eq!(
            members_cell(&members(&["solo"]), false, false, true),
            "solo"
        );
        assert_eq!(
            members_cell(&members(&["bbb", "aa"]), false, false, true),
            "aa (+1 other)"
        );
        assert_eq!(
            members_cell(
                &members(&["apps/admin", "zz", "apps/web"]),
                false,
                false,
                true
            ),
            "zz (+2 others)"
        );
    }

    #[test]
    fn members_cell_transitive_is_prefixed_via() {
        // A transitive dep is attributed to the members that pull it in, prefixed `via`.
        assert_eq!(
            members_cell(&members(&["bbb", "aa"]), false, false, false),
            "via aa (+1 other)"
        );
        // An unattributed transitive is still blank.
        assert_eq!(members_cell(&[], false, false, false), "");
    }

    #[test]
    fn members_cell_lists_all_sorted_on_separate_lines() {
        assert_eq!(
            members_cell(&members(&["b", "a", "c"]), true, false, true),
            indoc! {"
                a
                b
                c"}
        );
    }

    #[test]
    fn members_cell_paths_mode_uses_path() {
        assert_eq!(
            members_cell(&members(&["pkg"]), false, true, true),
            "path/pkg"
        );
    }

    #[test]
    fn path_label_renders_root_as_dot_slash() {
        assert_eq!(path_label("."), "./");
        assert_eq!(path_label("apps/admin"), "apps/admin");
    }

    #[test]
    fn distinct_project_only_hides_actual_root_path() {
        assert!(!has_distinct_project(&["."], |path| *path));
        assert!(has_distinct_project(&["root"], |path| *path));
    }

    #[test]
    fn stale_project_summary_uses_singular_and_plural_words() {
        assert_eq!(stale_project_word(1), "project");
        assert_eq!(stale_project_word(0), "projects");
        assert_eq!(stale_project_word(2), "projects");
    }

    #[test]
    fn check_table_uses_single_cooldown_column() {
        let out = render_check(
            &CheckMeta {
                scope: "lockfile-graph".into(),
                artifact_scope: "environment".into(),
                unjudged: Vec::new(),
            },
            &CheckSummary {
                checked: 1,
                direct: 1,
                exempt: 0,
                acknowledged: 0,
                allowed: 0,
                unknown_age: 0,
                errors: 0,
                violations: 1,
                security_relevant: 0,
                skipped_stale_projects: 0,
            },
            &[CheckItem {
                name: "github.com/example/pkg".into(),
                tool: "go".into(),
                project: ".".into(),
                members: Vec::new(),
                registry: Some("proxy.golang.org".into()),
                direct: true,
                current: "v1.2.3".into(),
                published_at: None,
                age_days: Some(13.0),
                window: Window {
                    min_age_days: 14.0,
                    source: "default".into(),
                    clamped_by: None,
                    shortened_by: None,
                },
                status: CheckStatus::Violation,
                graph_held: false,
                graph_floor: None,
                security: None,
                error: None,
            }],
            &[],
            &[],
            &RenderOptions::default(),
        );

        assert!(out.contains("Cooldown"));
        assert!(!out.contains(" Age "));
        assert!(!out.contains(" Window "));
        assert!(out.contains("13d/14d"));
    }

    /// The summary keeps the violation tally even at zero and ends before the first diagnostic.
    #[test]
    fn check_summary_omits_zero_counts_except_violations() {
        let out = render_check(
            &CheckMeta {
                scope: "lockfile-graph".into(),
                artifact_scope: "environment".into(),
                unjudged: vec![crate::UnjudgedItem {
                    name: "kit".into(),
                    tool: "cargo".into(),
                    project: ".".into(),
                    version: None,
                    source: "git+https://git.example/kit".into(),
                }],
            },
            &CheckSummary {
                checked: 3,
                direct: 3,
                exempt: 1,
                acknowledged: 0,
                allowed: 0,
                unknown_age: 0,
                errors: 0,
                violations: 0,
                security_relevant: 2,
                skipped_stale_projects: 0,
            },
            &[],
            &[Diagnostic::new(
                DiagnosticKind::AdvisorySourceUnavailable,
                "advisory source `osv` is unavailable",
            )],
            &[],
            &RenderOptions::default(),
        );

        let summary_line = out
            .lines()
            .find(|line| line.contains("checked 3"))
            .expect("the summary line");
        assert_eq!(
            summary_line,
            "checked 3 (3 direct) · 0 violations · 1 exempt · 2 security-relevant · 1 not judged"
        );
        assert!(out.contains("advisory source `osv` is unavailable"));
    }

    #[test]
    fn outdated_cooldown_cell_labels_a_non_latest_countdown() {
        // The ruff `--countdown soonest` row: the cooldown counts down to 0.15.17, which no other
        // column names, so the cell labels it — `4d/7d (0.15.17)`.
        let summary = OutdatedSummary {
            total: 1,
            adoptable: 1,
            blocked: 0,
            in_cooldown: 0,
            up_to_date: 0,
            exempt: 0,
            held: 0,
            unknown_age: 0,
            errors: 0,
            skipped_stale_projects: 0,
        };
        let item = OutdatedItem {
            name: "ruff".into(),
            tool: "uv".into(),
            project: ".".into(),
            registry: None,
            direct: true,
            current: "0.15.15".into(),
            members: Vec::new(),
            window: Window {
                min_age_days: 7.0,
                source: "default".into(),
                clamped_by: None,
                shortened_by: None,
            },
            candidate_age_days: Some(4.0),
            cooldown_version: Some("0.15.17".into()),
            status: OutdatedStatus::Adoptable,
            adoptable_target: Some("0.15.16".into()),
            blocked_by: None,
            blocked_reason: None,
            held_by: None,
            latest: Some(LatestInfo {
                version: "0.15.18".into(),
                published_at: None,
                age_days: None,
            }),
            security: None,
            error: None,
        };
        let out = render_outdated(&summary, &[item], &[], &[], &RenderOptions::default());
        assert!(
            out.contains("4d/7d (0.15.17)"),
            "cooldown cell should label the soonest version: {out}"
        );
    }

    /// `explain` leads with the decision: the verdict line per resolved version (with the reason
    /// behind a blocked one) and every member's declaration, excluded members marked, ahead of
    /// the window trace.
    #[test]
    fn explain_renders_the_verdict_its_reason_and_the_declarations() {
        let mut blocked = project_outdated_item("zustand", ".");
        blocked.status = OutdatedStatus::Blocked;
        blocked.current = "5.0.14".into();
        blocked.adoptable_target = Some("5.0.15".into());
        blocked.candidate_age_days = Some(22.0);
        blocked.window.min_age_days = 14.0;
        blocked.blocked_reason = Some("the resolve landed 5.0.15 in 1 of 2 importers".into());
        // A newer release still cooling beyond the adoptable target, which the versions alone
        // would not show.
        blocked.latest = Some(LatestInfo {
            version: "5.1.0".into(),
            published_at: Some("2026-06-10T00:00:00Z".into()),
            age_days: Some(7.0),
        });
        let meta = ExplainMeta {
            project: ".".into(),
            registry: Some("npm".into()),
            effective: EffectiveInfo {
                min_age_days: 14.0,
                decided_by: "repo:cooldown.toml".into(),
            },
            excluded_members: vec![MemberRef {
                name: "@x/legacy".into(),
                path: "packages/legacy".into(),
            }],
            verdicts: vec![blocked],
            declarations: vec![
                ExplainDeclaration {
                    member: MemberRef {
                        name: "@x/viewer".into(),
                        path: "packages/viewer".into(),
                    },
                    range: Some("^5.0.14".into()),
                    resolved: Some("5.0.14".into()),
                    fields: vec!["dependencies".into()],
                    excluded: false,
                },
                ExplainDeclaration {
                    member: MemberRef {
                        name: "@x/legacy".into(),
                        path: "packages/legacy".into(),
                    },
                    range: Some("^5.0.0".into()),
                    resolved: None,
                    fields: vec!["peerDependencies".into()],
                    excluded: true,
                },
            ],
        };

        let out = render_explain(&meta, &[], &[], &[], false);

        assert!(
            out.contains("verdict: 5.0.14 → 5.0.15 blocked (latest 5.1.0, cooldown 22d/14d)\n"),
            "{out}"
        );
        assert!(
            out.contains("  reason: the resolve landed 5.0.15 in 1 of 2 importers\n"),
            "{out}"
        );
        assert!(
            out.contains(indoc! {"
                    declared by:
                      @x/viewer (packages/viewer): ^5.0.14 → 5.0.14 [dependencies]
                      @x/legacy (packages/legacy): ^5.0.0 [peerDependencies] (excluded)
                "}),
            "{out}"
        );
        // The verdict precedes the window, which is what the reader came for second.
        assert!(
            out.find("verdict:").unwrap_or(usize::MAX) < out.find("effective window:").unwrap_or(0)
                || out.starts_with("effective window:"),
            "{out}"
        );
    }

    /// `--why` prints each blocked row's reason below the table; without it the status cell alone
    /// carries the verdict, since the reasons are sentences the column cannot hold.
    #[test]
    fn outdated_why_lists_each_blocked_rows_reason() {
        let summary = OutdatedSummary {
            total: 2,
            skipped_stale_projects: 0,
            adoptable: 0,
            blocked: 2,
            in_cooldown: 0,
            up_to_date: 0,
            exempt: 0,
            held: 0,
            unknown_age: 0,
            errors: 0,
        };
        let mut named = project_outdated_item("zustand", ".");
        named.status = OutdatedStatus::Blocked;
        named.current = "5.0.14".into();
        named.adoptable_target = Some("5.0.15".into());
        named.blocked_reason = Some(
            "the resolve landed 5.0.15 in 1 of 2 importers (@x/viewer) and left @x/viewer-solid at 5.0.14; rolled back rather than split zustand across importers".into(),
        );
        let mut blamed = project_outdated_item("typescript", ".");
        blamed.status = OutdatedStatus::Blocked;
        blamed.blocked_by = Some("eslint-config-next".into());
        blamed.blocked_reason = Some("held: conflicts with eslint-config-next".into());
        let items = [named, blamed];

        let plain = render_outdated(&summary, &items, &[], &[], &RenderOptions::default());
        assert!(
            !plain.contains("why blocked:") && !plain.contains("rolled back"),
            "the reasons stay opt-in: {plain}"
        );
        assert!(
            plain.contains("blocked by eslint-config-next"),
            "the status cell keeps naming the blocker: {plain}"
        );

        let why = render_outdated(
            &summary,
            &items,
            &[],
            &[],
            &RenderOptions {
                why: true,
                ..RenderOptions::default()
            },
        );
        let block = why
            .split("why blocked:\n")
            .nth(1)
            .expect("the why block follows the table");
        // One line per blocked row, in table order, each with its versions and the full reason.
        assert!(
            block.starts_with(
                "  zustand 5.0.14 → 5.0.15: the resolve landed 5.0.15 in 1 of 2 importers"
            ),
            "{why}"
        );
        assert!(block.contains("  typescript "), "{why}");
        assert!(
            block.contains(": held: conflicts with eslint-config-next\n"),
            "{why}"
        );
    }

    /// The report says why its rows failed, and says once what failed several rows of a project,
    /// whether or not each of them names its package.
    #[test]
    fn outdated_names_each_failure_of_its_rows_once() {
        let failure = |project: &str, message: &str| {
            Diagnostic::new(DiagnosticKind::Config, message).with_project(project)
        };
        let failed = |name: &str, project: &str, error: Diagnostic| OutdatedItem {
            status: OutdatedStatus::Error,
            error: Some(error),
            ..project_outdated_item(name, project)
        };
        let disk = || failure("app", "the disk is full");
        let items = [
            failed("a", "app", disk().with_package("a")),
            failed("b", "app", disk().with_package("b")),
            failed(
                "c",
                "app",
                failure("app", "no such package").with_package("c"),
            ),
            failed("d", "web", failure("web", "no manifest")),
            failed("e", "web", failure("web", "no manifest")),
            // At another version, so that the rows alone tell the two projects apart
            OutdatedItem {
                current: "2.0.0".to_string(),
                ..failed("c", "web", failure("web", "not found").with_package("c"))
            },
        ];
        let summary = OutdatedSummary {
            total: 6,
            skipped_stale_projects: 0,
            adoptable: 0,
            blocked: 0,
            in_cooldown: 0,
            up_to_date: 0,
            exempt: 0,
            held: 0,
            unknown_age: 0,
            errors: 6,
        };
        let reported = [failure("web", "no manifest")];

        let out = render_outdated(&summary, &items, &[], &reported, &RenderOptions::default());

        let failures: Vec<&str> = out
            .lines()
            .filter(|line| line.starts_with("error"))
            .collect();
        assert_eq!(
            failures,
            [
                "error [config] web no manifest",
                "error [config] app the disk is full",
                "error [config] c in app no such package",
                "error [config] c in web not found",
            ]
        );
        // Rows failed in more than one project, so each says which is its own.
        assert!(out.contains("Project"), "{out}");
    }

    #[test]
    fn outdated_up_to_date_shows_current_age_over_window() {
        // An up-to-date dep has no upgrade candidate, but its cooldown cell still reads `age/window`
        // (the current pin's age, always older than the window) instead of a bare window — `latest`
        // is the current version when up to date, so its age is the pin's.
        let summary = OutdatedSummary {
            total: 1,
            adoptable: 0,
            blocked: 0,
            in_cooldown: 0,
            up_to_date: 1,
            exempt: 0,
            held: 0,
            unknown_age: 0,
            errors: 0,
            skipped_stale_projects: 0,
        };
        let item = OutdatedItem {
            name: "once_cell".into(),
            tool: "cargo".into(),
            project: ".".into(),
            registry: None,
            direct: true,
            current: "1.21.4".into(),
            members: Vec::new(),
            window: Window {
                min_age_days: 7.0,
                source: "default".into(),
                clamped_by: None,
                shortened_by: None,
            },
            candidate_age_days: None,
            cooldown_version: None,
            status: OutdatedStatus::UpToDate,
            adoptable_target: None,
            blocked_by: None,
            blocked_reason: None,
            held_by: None,
            latest: Some(LatestInfo {
                version: "1.21.4".into(),
                published_at: None,
                age_days: Some(102.0),
            }),
            security: None,
            error: None,
        };
        let out = render_outdated(&summary, &[item], &[], &[], &RenderOptions::default());
        assert!(
            out.contains("102d/7d"),
            "up-to-date cooldown should read age/window, not a bare window: {out}"
        );
    }

    /// An empty table says why it is empty.
    #[test]
    fn an_empty_outdated_table_says_why() {
        let first_line = |total: usize, up_to_date: usize, skipped_stale_projects: usize| {
            let summary = OutdatedSummary {
                total,
                skipped_stale_projects,
                up_to_date,
                ..two_adoptable_summary()
            };
            let out = render_outdated(&summary, &[], &[], &[], &RenderOptions::default());
            out.lines().next().unwrap_or_default().to_owned()
        };

        assert_eq!(first_line(0, 0, 0), "No dependencies to evaluate.");
        assert_eq!(first_line(0, 0, 1), "No dependencies could be evaluated.");
        assert_eq!(first_line(3, 3, 1), "Some projects could not be evaluated.");
        assert_eq!(first_line(3, 3, 0), "All dependencies are up to date.");
        assert_eq!(
            first_line(3, 2, 0),
            "No dependencies match the current display filters."
        );
    }

    fn project_outdated_item(name: &str, project: &str) -> OutdatedItem {
        OutdatedItem {
            name: name.into(),
            tool: "uv".into(),
            project: project.into(),
            registry: None,
            direct: true,
            current: "0.15.15".into(),
            members: Vec::new(),
            window: Window {
                min_age_days: 7.0,
                source: "default".into(),
                clamped_by: None,
                shortened_by: None,
            },
            candidate_age_days: Some(4.0),
            cooldown_version: None,
            status: OutdatedStatus::Adoptable,
            adoptable_target: Some("0.15.16".into()),
            blocked_by: None,
            blocked_reason: None,
            held_by: None,
            latest: None,
            security: None,
            error: None,
        }
    }

    #[test]
    fn held_status_cell_shows_the_typed_reason() {
        let mut item = project_outdated_item("typescript", ".");
        item.status = OutdatedStatus::Held;
        item.held_by = Some(cooldown_core::HeldReason::DeclaredBound(">=5 <6".to_string()).into());
        assert_eq!(outdated_status_cell(&item), "bound >=5 <6");

        item.held_by = Some(cooldown_core::HeldReason::MaxMajor(5).into());
        assert_eq!(outdated_status_cell(&item), "max-major 5");
    }

    /// A security-relevant row is annotated in place — on the outdated Status cell, in the
    /// check Notes (plus "applied" when the security window replaced the ordinary one), and in
    /// the check summary tally.
    #[test]
    fn security_relevant_rows_are_annotated_everywhere() {
        let security = SecurityInfo {
            version: "0.2.23".into(),
            fixes: vec!["GHSA-wcg3-cvx6-7396".into(), "CVE-2020-26235".into()],
            severity: cooldown_core::AdvisorySeverity::Moderate,
            source: cooldown_core::AdvisorySourceId("osv"),
            applied: false,
        };

        let mut item = project_outdated_item("time", ".");
        item.status = OutdatedStatus::InCooldown;
        item.adoptable_target = None;
        // The row's cooldown column displays the fix itself, so the note stays un-versioned.
        item.cooldown_version = Some("0.2.23".into());
        item.security = Some(security.clone());
        assert_eq!(
            outdated_status_cell(&item),
            "in cooldown ⚠ fixes GHSA-wcg3-cvx6-7396, CVE-2020-26235 (moderate)"
        );

        let mut check_item = CheckItem {
            name: "time".into(),
            tool: "cargo".into(),
            project: ".".into(),
            members: Vec::new(),
            registry: None,
            direct: true,
            current: "0.2.23".into(),
            published_at: None,
            age_days: Some(0.5),
            window: Window {
                min_age_days: 1.0,
                source: "default".into(),
                clamped_by: None,
                shortened_by: Some("GHSA-wcg3-cvx6-7396".into()),
            },
            status: CheckStatus::Allowed,
            graph_held: false,
            graph_floor: None,
            security: Some(SecurityInfo {
                applied: true,
                ..security
            }),
            error: None,
        };
        assert!(check_notes_cell(&check_item).contains("security window applied"));
        if let Some(security) = check_item.security.as_mut() {
            security.applied = false;
        }
        assert!(!check_notes_cell(&check_item).contains("security window applied"));
        assert!(check_notes_cell(&check_item).contains("⚠ fixes"));
    }

    /// With a mature routine target and a newer, still-cooling exact fix, the security block
    /// belongs to the fix — a different version than the adoptable target — so the status cell
    /// must name it: a bare `adoptable ⚠ fixes GHSA-…` would claim the adoptable target fixes
    /// the advisory.
    #[test]
    fn a_security_note_for_another_version_names_it() {
        let mut item = project_outdated_item("time", ".");
        item.status = OutdatedStatus::Adoptable;
        item.adoptable_target = Some("0.15.16".into());
        item.security = Some(SecurityInfo {
            version: "0.16.0".into(),
            fixes: vec!["GHSA-wcg3-cvx6-7396".into()],
            severity: cooldown_core::AdvisorySeverity::High,
            source: cooldown_core::AdvisorySourceId("osv"),
            applied: true,
        });
        assert_eq!(
            outdated_status_cell(&item),
            "adoptable ⚠ 0.16.0 fixes GHSA-wcg3-cvx6-7396 (high)"
        );

        // The plain form is untouched when the note describes the row's own target.
        if let Some(security) = item.security.as_mut() {
            security.version = "0.15.16".into();
        }
        assert_eq!(
            outdated_status_cell(&item),
            "adoptable ⚠ fixes GHSA-wcg3-cvx6-7396 (high)"
        );
    }

    /// An `upgrade` row explains its own security provenance: which advisories the adopted
    /// target fixes, and whether the security window is what let it land before its ordinary
    /// cooldown — otherwise a fast-tracked adoption is indistinguishable from a routine one.
    #[test]
    fn a_fast_tracked_upgrade_row_says_what_earned_it() {
        let mut item = applied_item("time", "0.2.22", "0.2.23", false);
        item.security = Some(SecurityInfo {
            version: "0.2.23".into(),
            fixes: vec!["GHSA-wcg3-cvx6-7396".into()],
            severity: cooldown_core::AdvisorySeverity::High,
            source: cooldown_core::AdvisorySourceId("osv"),
            applied: true,
        });
        let reason = mutation_status(&item, true).reason;
        assert_eq!(
            reason,
            "⚠ fixes GHSA-wcg3-cvx6-7396 (high); adopted on the security window"
        );
        assert!(render_upgrade_of(&[item.clone()]).contains("⚠ fixes GHSA-wcg3-cvx6-7396"));

        // Merely annotated: the row still names the advisory, without claiming a fast-track.
        if let Some(security) = item.security.as_mut() {
            security.applied = false;
        }
        assert_eq!(
            mutation_status(&item, true).reason,
            "⚠ fixes GHSA-wcg3-cvx6-7396 (high)"
        );

        // A skip keeps its own reason and gains the annotation, rather than losing either.
        let mut skipped = needs_major_item("time", "0.2.22", "1.0.0", UpdateKind::Major, ".");
        skipped.security.clone_from(&item.security);
        assert_eq!(
            mutation_status(&skipped, true).reason,
            "needs --major; ⚠ fixes GHSA-wcg3-cvx6-7396 (high)"
        );
    }

    /// `SecurityInfo::applied` says the security window made the target *eligible*, not that the
    /// mutation landed — so a row the graph gate rejected must not claim it was adopted.
    #[test]
    fn a_rejected_fast_track_says_eligible_not_adopted() {
        let fast_tracked = SecurityInfo {
            version: "0.2.23".into(),
            fixes: vec!["GHSA-wcg3-cvx6-7396".into()],
            severity: cooldown_core::AdvisorySeverity::High,
            source: cooldown_core::AdvisorySourceId("osv"),
            applied: true,
        };

        let mut skipped = applied_item("time", "0.2.22", "0.2.23", false);
        skipped.applied = false;
        skipped.skipped = Some(SkippedInfo {
            reason: SkipReason::TransitiveInCooldown,
            message: "would introduce a fresh transitive".into(),
            offending: None,
        });
        skipped.security = Some(fast_tracked.clone());
        let reason = mutation_status(&skipped, true).reason;
        assert!(
            reason.ends_with("; eligible on the security window"),
            "{reason}"
        );
        assert!(!reason.contains("adopted"), "{reason}");

        // The adopted wording is reserved for a row that actually landed.
        let mut landed = applied_item("time", "0.2.22", "0.2.23", false);
        landed.security = Some(fast_tracked);
        assert!(
            mutation_status(&landed, true)
                .reason
                .ends_with("; adopted on the security window")
        );
        // A `--dry-run` row carries the outcome the real run *would* have produced, and says so
        // rather than claiming an adoption beside "lock untouched".
        assert!(
            mutation_status(&landed, false)
                .reason
                .ends_with("; would adopt on the security window")
        );
    }

    /// A real run can end before the final lock verification (a failed edge normalization
    /// terminates it after a batch already committed), leaving the lock status absent — a state
    /// a dry run also reports.
    /// The two must not read alike: `committed` comes from the explicit dry-run flag, so the
    /// terminated run's landed rows still say adopted, and its lock line says "not verified"
    /// rather than "untouched".
    #[test]
    fn a_terminated_real_run_does_not_read_as_a_dry_run() {
        let mut item = applied_item("time", "0.2.22", "0.2.23", false);
        item.security = Some(SecurityInfo {
            version: "0.2.23".into(),
            fixes: vec!["GHSA-wcg3-cvx6-7396".into()],
            severity: cooldown_core::AdvisorySeverity::High,
            source: cooldown_core::AdvisorySourceId("osv"),
            applied: true,
        });
        let meta = |dry_run| UpgradeMeta {
            applied: true,
            dry_run,
            lock_status: None,
            build: BuildInfo {
                requested: false,
                ok: None,
            },
        };
        let render = |dry_run| {
            render_upgrade(
                &meta(dry_run),
                &UpgradeSummary {
                    applied: 1,
                    added: 0,
                    removed: 0,
                    skipped: 0,
                    errors: 0,
                    edges_corrected: 0,
                    edges_rebound: 0,
                    edges_held: 0,
                    edges_unaddressable: 0,
                },
                &changes(std::slice::from_ref(&item)),
                &[],
                &[],
                &RenderOptions::default(),
            )
        };

        let terminated = render(false);
        assert!(
            terminated.contains("adopted on the security window"),
            "the committed row must not turn conditional: {terminated}"
        );
        assert!(
            terminated.contains("lock not verified"),
            "a real run's absent lock status is unverified, not untouched: {terminated}"
        );

        let dry = render(true);
        assert!(dry.contains("would adopt on the security window"), "{dry}");
        assert!(dry.contains("dry-run (lock untouched)"), "{dry}");
    }

    fn two_adoptable_summary() -> OutdatedSummary {
        OutdatedSummary {
            total: 2,
            adoptable: 2,
            blocked: 0,
            in_cooldown: 0,
            up_to_date: 0,
            exempt: 0,
            held: 0,
            unknown_age: 0,
            errors: 0,
            skipped_stale_projects: 0,
        }
    }

    #[test]
    fn outdated_project_column_automatically_disambiguates_identical_rows() {
        // Both dependencies have the same visible cells, so hiding their project paths would make
        // two distinct findings look like an accidental duplicate.
        let items = [
            project_outdated_item("ruff", "maintenance/rag"),
            project_outdated_item("ruff", "packages/api"),
        ];
        let out = render_outdated(
            &two_adoptable_summary(),
            &items,
            &[],
            &[],
            &RenderOptions::default(),
        );

        assert!(
            out.contains("Project"),
            "Project column should distinguish identical rows: {out}"
        );
        assert!(out.contains("maintenance/rag"));
        assert!(out.contains("packages/api"));
        assert_eq!(
            out.matches("ruff").count(),
            2,
            "both rows must remain: {out}"
        );
    }

    #[test]
    fn outdated_shows_used_by_only_for_distinct_members() {
        let summary = two_adoptable_summary();
        let mut items = [
            project_outdated_item("ruff", "."),
            project_outdated_item("uvicorn", "."),
        ];
        items[0].members = members(&["app"]);
        items[1].members = items[0].members.clone();
        items[1].direct = false;
        let render = |items: &[OutdatedItem]| {
            render_outdated(&summary, items, &[], &[], &RenderOptions::default())
        };

        assert!(!render(&items).contains("Used by"));

        items[1].members = members(&["worker"]);
        let output = render(&items);
        assert!(output.contains("Used by"), "{output}");
        assert!(output.contains("worker"), "{output}");

        items[1].members.clear();
        assert!(!render(&items).contains("Used by"));

        items[1].members = items[0].members.clone();
        items[1].project = "projects/worker".into();
        let output = render(&items);
        assert!(output.contains("Used by"), "{output}");
        assert!(output.contains("via app"), "{output}");
    }

    #[test]
    fn outdated_project_column_stays_hidden_for_distinct_rows_unless_requested() {
        let summary = two_adoptable_summary();
        let items = [
            project_outdated_item("ruff", "maintenance/rag"),
            project_outdated_item("uvicorn", "packages/api"),
        ];

        // The package names already distinguish these rows, so project paths remain noise by
        // default.
        let hidden = render_outdated(&summary, &items, &[], &[], &RenderOptions::default());
        assert!(
            !hidden.contains("Project"),
            "Project column should be hidden by default: {hidden}"
        );
        assert!(!hidden.contains("maintenance/rag"));

        // `--show-projects` still forces attribution for distinguishable rows.
        let shown = render_outdated(
            &summary,
            &items,
            &[],
            &[],
            &RenderOptions {
                why: false,
                show_projects: true,
                ..RenderOptions::default()
            },
        );
        assert!(
            shown.contains("Project"),
            "Project column should appear under --show-projects: {shown}"
        );
        assert!(shown.contains("maintenance/rag"));
    }

    #[test]
    fn empty_filtered_outdated_table_does_not_claim_up_to_date() {
        let summary = OutdatedSummary {
            total: 6,
            adoptable: 0,
            blocked: 0,
            in_cooldown: 0,
            up_to_date: 0,
            exempt: 0,
            held: 6,
            unknown_age: 0,
            errors: 0,
            skipped_stale_projects: 0,
        };

        let out = render_outdated(
            &summary,
            &[],
            &[],
            &[],
            &RenderOptions {
                why: false,
                use_color: false,
                list_packages: false,
                paths: false,
                show_projects: false,
                no_suggestions: false,
            },
        );

        assert!(out.starts_with("No dependencies match the current display filters."));
    }

    /// An `upgrade` item for `name` held back by the major gate (`needs --major`).
    fn needs_major_item(
        name: &str,
        from: &str,
        to: &str,
        kind: UpdateKind,
        project: &str,
    ) -> UpgradeItem {
        UpgradeItem {
            index: None,
            name: name.into(),
            tool: "cargo".into(),
            project: project.into(),
            direct: true,
            downgrade: false,
            members: Vec::new(),
            registry: None,
            from: from.into(),
            to: to.into(),
            kind,
            applied: false,
            skipped: Some(SkippedInfo {
                reason: SkipReason::NeedsMajor,
                message: SkipReason::NeedsMajor.message().to_string(),
                offending: None,
            }),
            error: None,
            edge: None,
            security: None,
            made_room_for: None,
        }
    }

    fn render_upgrade_of(items: &[UpgradeItem]) -> String {
        render_rows(&changes(items))
    }

    /// The `upgrade` report of `rows`, its summary counting their additions and removals.
    fn render_rows(rows: &[UpgradeRow]) -> String {
        let added = rows
            .iter()
            .filter(|row| matches!(row, UpgradeRow::Added(_)))
            .count();
        let removed = rows
            .iter()
            .filter(|row| matches!(row, UpgradeRow::Removed(_)))
            .count();
        render_upgrade(
            &UpgradeMeta {
                applied: false,
                dry_run: false,
                lock_status: None,
                build: BuildInfo {
                    requested: false,
                    ok: None,
                },
            },
            &UpgradeSummary {
                applied: 0,
                added,
                removed,
                skipped: 0,
                errors: 0,
                edges_corrected: 0,
                edges_rebound: 0,
                edges_held: 0,
                edges_unaddressable: 0,
            },
            rows,
            &[],
            &[],
            &RenderOptions::default(),
        )
    }

    fn applied_item(name: &str, from: &str, to: &str, downgrade: bool) -> UpgradeItem {
        UpgradeItem {
            index: None,
            name: name.into(),
            tool: "cargo".into(),
            project: ".".into(),
            direct: true,
            downgrade,
            members: Vec::new(),
            registry: None,
            from: from.into(),
            to: to.into(),
            kind: UpdateKind::Minor,
            applied: true,
            skipped: None,
            error: None,
            edge: None,
            security: None,
            made_room_for: None,
        }
    }

    /// An addition and a removal show `—` for the end they lack and say `added` or `removed`, the
    /// summary counts them beside the applied version changes, and a source other than a public
    /// registry shows as its label, which holds no credential or path, so a release that switched
    /// source at one version reads as two releases.
    #[test]
    fn additions_and_removals_show_their_one_end_and_count_in_the_summary() {
        let entry = |name: &str, version: &str, registry: Option<&str>| LockEntry {
            name: name.into(),
            tool: "cargo".into(),
            project: ".".into(),
            registry: registry.map(str::to_owned),
            version: version.into(),
        };
        let rows = [
            UpgradeRow::Change(Box::new(applied_item("clap", "4.1.0", "4.6.1", false))),
            UpgradeRow::Added(entry("anstream", "0.6.21", Some("crates.io"))),
            UpgradeRow::Removed(entry("os_str_bytes", "6.6.1", Some("crates.io"))),
            UpgradeRow::Removed(entry("fork", "1.0.0", Some("git:git.example.com"))),
            UpgradeRow::Added(entry("fork", "1.0.0", Some("sparse:index.example.com"))),
            UpgradeRow::Added(entry("vendored", "0.1.0", None)),
        ];

        let out = render_rows(&rows);

        // Cells: the missing end is an em dash, and only a non-public source shows its label.
        assert_eq!(
            row_cells(&out, "anstream"),
            ["anstream", "—", "0.6.21", "added"]
        );
        assert_eq!(
            row_cells(&out, "os_str_bytes"),
            ["os_str_bytes", "6.6.1", "—", "removed"]
        );
        assert_eq!(
            row_cells(&out, "vendored"),
            ["vendored", "—", "0.1.0", "added"]
        );
        assert!(
            out.lines()
                .any(|line| line.contains("removed") && line.contains("git:git.example.com")),
            "{out}"
        );
        assert!(
            out.lines()
                .any(|line| line.contains("added") && line.contains("sparse:index.example.com")),
            "{out}"
        );

        // Summary
        assert!(
            out.contains("0 applied · 3 added · 2 removed · 0 skipped · 0 errors"),
            "{out}"
        );
        // Without additions or removals the summary names neither.
        let plain = render_upgrade_of(&[applied_item("clap", "4.1.0", "4.6.1", false)]);
        assert!(
            !plain.contains("added") && !plain.contains("removed"),
            "{plain}"
        );
    }

    #[test]
    fn applied_status_word_is_per_item_direction() {
        // A too-fresh pin an `upgrade` rolls back is a downgrade, not an upgrade, even though the
        // command is `upgrade` — so both words can appear in one report.
        let items = [
            applied_item("fs4", "0.13.1", "1.1.0", false),
            applied_item("insta", "1.48.0", "1.47.2", true),
        ];
        let out = render_upgrade_of(&items);
        assert!(
            out.contains("upgraded"),
            "forward move says upgraded: {out}"
        );
        assert!(
            out.contains("downgraded"),
            "rollback says downgraded: {out}"
        );
    }

    #[test]
    fn upgrade_renders_held_back_majors_as_needs_major_rows_with_a_command() {
        // The dogfooding scenario: a default (major-off) upgrade holds back two cross-major updates.
        // They render as `skipped` rows whose Result is `needs --major`, are broken out in the
        // summary, and the exact command to adopt them is offered in the suggestion card.
        let items = [
            needs_major_item("fs4", "0.13.1", "1.1.0", UpdateKind::Major, "."),
            needs_major_item(
                "toml_edit",
                "0.23.10+spec-1.0.0",
                "0.25.12+spec-1.1.0",
                UpdateKind::Minor,
                ".",
            ),
        ];
        let out = render_upgrade_of(&items);
        assert!(
            out.contains("needs --major"),
            "Result detail missing: {out}"
        );
        assert!(
            out.contains("2 need --major"),
            "summary breakout missing: {out}"
        );
        assert!(out.contains("fs4") && out.contains("1.1.0"), "{out}");
        // The card offers the plain `--major` command, which adopts both held-back majors at once.
        assert!(
            out.contains("cooldown upgrade --major"),
            "suggestion command missing: {out}"
        );
    }

    /// An update held by the major of another package names that package, and the card does not call
    /// it a major update.
    #[test]
    fn an_update_held_by_another_packages_major_says_so() {
        let mut item = needs_major_item("click", "8.1.7", "8.5.1", UpdateKind::Minor, ".");
        let held = item.skipped.as_mut().expect("held");
        held.message = "needs --major: would move numpy to another major".to_string();
        held.offending = Some("numpy".to_string());

        let out = render_upgrade_of(&[item]);

        assert!(out.contains("would move numpy to another major"), "{out}");
        assert!(out.contains("1 need --major"), "{out}");
        assert!(!out.contains("major update available"), "{out}");
    }

    #[test]
    fn no_suggestions_hides_the_tip_but_keeps_the_rows_and_tally() {
        let items = [needs_major_item(
            "fs4",
            "0.13.1",
            "1.1.0",
            UpdateKind::Major,
            ".",
        )];
        let out = render_upgrade(
            &UpgradeMeta {
                applied: false,
                dry_run: false,
                lock_status: None,
                build: BuildInfo {
                    requested: false,
                    ok: None,
                },
            },
            &UpgradeSummary {
                applied: 0,
                added: 0,
                removed: 0,
                skipped: 0,
                errors: 0,
                edges_corrected: 0,
                edges_rebound: 0,
                edges_held: 0,
                edges_unaddressable: 0,
            },
            &changes(&items),
            &[],
            &[],
            &RenderOptions {
                why: false,
                no_suggestions: true,
                ..RenderOptions::default()
            },
        );
        // The row and the tally still appear — only the suggestion card is suppressed.
        assert!(out.contains("needs --major"), "{out}");
        assert!(out.contains("1 need --major"), "{out}");
        assert!(
            !out.contains("cooldown upgrade --major"),
            "the suggestion card must be hidden under --no-suggestions: {out}"
        );
        assert!(
            !out.contains("major update available"),
            "the card text must be hidden too: {out}"
        );
    }

    #[test]
    fn mutation_project_column_automatically_disambiguates_identical_rows() {
        let items = [
            needs_major_item("widget", "1.0.0", "2.0.0", UpdateKind::Major, "apps/a"),
            needs_major_item("widget", "1.0.0", "2.0.0", UpdateKind::Major, "apps/b"),
        ];
        let out = render_upgrade_of(&items);

        assert!(
            out.contains("Project"),
            "Project column should distinguish identical mutation rows: {out}"
        );
        assert!(out.contains("apps/a"));
        assert!(out.contains("apps/b"));
    }

    #[test]
    fn major_command_dedups_a_package_held_back_in_several_projects() {
        // The same package held back in two projects counts twice in the tally but is ONE distinct
        // name — so the card's subject says "1 package", not "2".
        let items = [
            needs_major_item("widget", "1.0.0", "2.0.0", UpdateKind::Major, "apps/a"),
            needs_major_item("widget", "1.0.0", "2.0.0", UpdateKind::Major, "apps/b"),
        ];
        let out = render_upgrade_of(&items);
        assert!(out.contains("2 need --major"), "{out}");
        assert!(out.contains("cooldown upgrade --major"), "{out}");
        assert!(
            out.contains("1 package has a major update available"),
            "the card subject must dedup the package name: {out}"
        );
    }

    #[test]
    fn suggestion_card_is_titled_and_colored_when_color_is_on() {
        let items = [needs_major_item(
            "fs4",
            "0.13.1",
            "1.1.0",
            UpdateKind::Major,
            ".",
        )];
        let out = render_upgrade(
            &UpgradeMeta {
                applied: false,
                dry_run: false,
                lock_status: None,
                build: BuildInfo {
                    requested: false,
                    ok: None,
                },
            },
            &UpgradeSummary {
                applied: 0,
                added: 0,
                removed: 0,
                skipped: 1,
                errors: 0,
                edges_corrected: 0,
                edges_rebound: 0,
                edges_held: 0,
                edges_unaddressable: 0,
            },
            &changes(&items),
            &[],
            &[],
            &RenderOptions {
                why: false,
                use_color: true,
                ..RenderOptions::default()
            },
        );
        // The border and the title are separated by color escapes, so check them independently.
        assert!(
            out.contains('╭') && out.contains("Tip"),
            "titled rounded box missing: {out}"
        );
        assert!(
            out.contains("cooldown upgrade --major"),
            "command missing: {out}"
        );
        assert!(
            out.contains('\u{1b}'),
            "the card should carry color when use_color is on: {out}"
        );
    }

    /// A run whose lock may have changed without a row says so, and not that it had nothing to do,
    /// also below rows that did not land.
    #[test]
    fn a_fix_says_that_it_cannot_list_lock_changes() {
        let landed = applied_item("landed", "1.0.0", "2.0.0", false);
        let mut held = applied_item("held", "1.0.0", "2.0.0", false);
        held.applied = false;
        let report = |applied, items: &[UpgradeRow]| {
            render_fix(
                &UpgradeMeta {
                    applied,
                    dry_run: false,
                    lock_status: Some(cooldown_core::LockStatus::Current),
                    build: BuildInfo {
                        requested: false,
                        ok: None,
                    },
                },
                &UpgradeSummary {
                    applied: 0,
                    added: 0,
                    removed: 0,
                    skipped: 0,
                    errors: 0,
                    edges_corrected: 0,
                    edges_rebound: 0,
                    edges_held: 0,
                    edges_unaddressable: 0,
                },
                items,
                &[],
                &[],
                &RenderOptions::default(),
            )
        };
        let unlisted = "Changes to the lock could not be listed.\n";

        assert!(report(false, &[]).starts_with("Nothing to fix.\n"));
        assert!(report(true, &[]).starts_with(unlisted));
        let rows = [UpgradeRow::Change(Box::new(held))];
        assert!(!report(false, &rows).contains(unlisted));
        let below = report(true, &rows);
        assert!(
            below.contains("held") && below.contains(unlisted),
            "{below}"
        );
        let rows = [UpgradeRow::Change(Box::new(landed))];
        assert!(!report(true, &rows).contains(unlisted));
    }

    #[test]
    fn empty_outdated_table_with_errors_does_not_claim_up_to_date() {
        let errors = [Diagnostic::new(
            DiagnosticKind::LockfileUnreadable,
            "lock unreadable",
        )];
        let report = |total| {
            let summary = OutdatedSummary {
                total,
                up_to_date: total,
                adoptable: 0,
                ..two_adoptable_summary()
            };
            render_outdated(&summary, &[], &[], &errors, &RenderOptions::default())
        };

        assert!(report(0).starts_with("No dependencies could be evaluated."));
        assert!(report(1).starts_with("Some projects could not be evaluated."));
    }
}
