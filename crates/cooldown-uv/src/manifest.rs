//! Format-preserving version-constraint rewrites for uv `pyproject.toml` manifests.
//!
//! `uv lock --upgrade-package` can only move the lock *within* a project's declared requirement, so a
//! bump past the constraint (a capped range, or a cross-major past an upper bound) needs the
//! `pyproject.toml` requirement itself rewritten. PEP 621 dependencies are PEP 508 requirement
//! strings in TOML arrays (`[project.dependencies]`, `[project.optional-dependencies]`, and PEP 735
//! `[dependency-groups]`); this rewrites just the version specifier of the matching entry via
//! `toml_edit`, preserving its name, extras, environment marker, and the array's own formatting.

use crate::native;
use toml_edit::{Array, DocumentMut, Formatted, Item, TableLike, TomlError, Value};

/// Widen a PEP 621 *dependency* requirement on `crate_name` so it admits `target`, across every
/// dependency array (`[project.dependencies]`, `[project.optional-dependencies]`, and PEP 735
/// `[dependency-groups]`). Deliberately does **not** touch `[build-system].requires`: the build
/// backend is an independent surface raised by [`widen_build_requirement`], so a runtime-dependency
/// upgrade never silently bumps a same-named build-backend floor as a side effect.
///
/// Returns the rewritten `manifest` text, or `None` when nothing changed: the dependency was
/// declared with no version specifier (a bare name or path/URL source) or is not declared in this
/// manifest — there was nothing to widen, so a lock-only move is the only available action.
///
/// # Errors
///
/// Returns the parse error when `manifest` is not valid TOML.
pub fn widen_dependency_constraint(
    manifest: &str,
    crate_name: &str,
    target: &str,
) -> Result<Option<String>, TomlError> {
    widen_in(manifest, crate_name, target, rewrite_dependency_sections)
}

/// Widen the `[build-system].requires` floor on `crate_name` so it admits `target`. uv resolves the
/// PEP 517 build backend in an isolated environment and never records it in `uv.lock`, so raising the
/// floor here is the only way to adopt a newer build backend (mirroring Dependabot). Touches only the
/// build-system table, never PEP 621 dependency arrays.
///
/// Returns the rewritten `manifest` text, or `None` when the floor already admits `target` or
/// carries no rewritable specifier.
///
/// # Errors
///
/// Returns the parse error when `manifest` is not valid TOML.
pub fn widen_build_requirement(
    manifest: &str,
    crate_name: &str,
    target: &str,
) -> Result<Option<String>, TomlError> {
    widen_in(manifest, crate_name, target, rewrite_build_requires)
}

/// Parse the manifest, apply `rewrite` (a section-scoped requirement rewriter), and return the
/// rewritten text only when something changed.
fn widen_in(
    manifest: &str,
    crate_name: &str,
    target: &str,
    rewrite: impl Fn(&mut DocumentMut, &str, &str) -> bool,
) -> Result<Option<String>, TomlError> {
    let mut doc = manifest.parse::<DocumentMut>()?;
    let normalized = native::normalize_name(crate_name);
    Ok(rewrite(&mut doc, &normalized, target).then(|| doc.to_string()))
}

fn rewrite_dependency_sections(doc: &mut DocumentMut, name: &str, target: &str) -> bool {
    let mut changed = false;
    if let Some(array) = doc
        .get_mut("project")
        .and_then(|project| project.get_mut("dependencies"))
        .and_then(Item::as_array_mut)
    {
        changed |= rewrite_array(array, name, target);
    }
    changed |= rewrite_group_tables(doc, &["project", "optional-dependencies"], name, target);
    changed |= rewrite_group_tables(doc, &["dependency-groups"], name, target);
    changed
}

fn rewrite_build_requires(doc: &mut DocumentMut, name: &str, target: &str) -> bool {
    doc.get_mut("build-system")
        .and_then(|table| table.get_mut("requires"))
        .and_then(Item::as_array_mut)
        .is_some_and(|array| rewrite_array(array, name, target))
}

/// Rewrite the matching entry in every requirement array of a table-of-arrays section
/// (`[project.optional-dependencies]`, `[dependency-groups]`).
fn rewrite_group_tables(doc: &mut DocumentMut, path: &[&str], name: &str, target: &str) -> bool {
    let Some(table) = navigate_mut(doc, path) else {
        return false;
    };
    let keys: Vec<String> = table.iter().map(|(key, _)| key.to_string()).collect();
    let mut changed = false;
    for key in keys {
        if let Some(array) = table.get_mut(&key).and_then(Item::as_array_mut) {
            changed |= rewrite_array(array, name, target);
        }
    }
    changed
}

fn rewrite_array(array: &mut Array, name: &str, target: &str) -> bool {
    let mut changed = false;
    for value in array.iter_mut() {
        let Some(requirement) = value.as_str() else {
            continue;
        };
        if native::requirement_name(requirement).as_deref() != Some(name) {
            continue;
        }
        if let Some(rewritten) = bump_requirement(requirement, target) {
            // Only count a rewrite that actually changes the string. An idempotent rewrite (the
            // requirement already admits `target`) reports no change, so a build-backend floor the
            // resolve cannot move never loops the `Auto` widen pass forever.
            let differs = rewritten != requirement;
            if differs {
                set_string_preserving_decor(value, rewritten);
                changed = true;
            }
        }
    }
    changed
}

fn navigate_mut<'doc>(
    doc: &'doc mut DocumentMut,
    path: &[&str],
) -> Option<&'doc mut dyn TableLike> {
    let mut table: &mut dyn TableLike = doc.as_table_mut();
    for key in path {
        table = table.get_mut(key)?.as_table_like_mut()?;
    }
    Some(table)
}

/// Replace an array element's string while keeping its surrounding whitespace and comments, so a
/// one-requirement-per-line array keeps its formatting.
fn set_string_preserving_decor(value: &mut Value, new: String) {
    if let Value::String(formatted) = value {
        let decor = formatted.decor().clone();
        let mut replacement = Formatted::new(new);
        *replacement.decor_mut() = decor;
        *formatted = replacement;
    }
}

/// Rewrite a PEP 508 requirement's version specifier to admit `target`, preserving the package name,
/// any extras, and a trailing environment marker. Returns `None` when there is no version specifier
/// to widen (a bare name or a path/URL source).
fn bump_requirement(requirement: &str, target: &str) -> Option<String> {
    // A specifier with no package name is not a rewritable requirement.
    let parsed = crate::requirement::parse(requirement)?;
    if parsed.specifier.is_empty() {
        return None; // bare name / path source: no version specifier to widen
    }
    let mut rewritten = parsed.name.to_string();
    if let Some(extras) = parsed.extras {
        rewritten.push('[');
        rewritten.push_str(extras);
        rewritten.push(']');
    }
    rewritten.push_str(&bump_specifier(parsed.specifier, target));
    if let Some(marker) = parsed.marker {
        rewritten.push_str("; ");
        rewritten.push_str(marker);
    }
    Some(rewritten)
}

/// Produce a PEP 440 specifier admitting `target`, preserving safe leading operators. A strict
/// lower bound becomes inclusive (`>1` → `>=target`). A compound, upper-bound-only, or not-equal
/// specifier widens to `>=target`, the least-surprising default that actually admits the target;
/// `==`/`===` pins never reach here (they are held and skipped before apply).
fn bump_specifier(specifier: &str, target: &str) -> String {
    let specifier = specifier.trim();
    // PEP 440 permits local builds only in exact pins and exclusions.
    let target = if specifier.starts_with("==") && !specifier.contains(',') {
        target
    } else {
        target.split_once('+').map_or(target, |(public, _)| public)
    };
    if specifier.contains(',') || specifier.starts_with('<') || specifier.starts_with("!=") {
        return format!(">={target}");
    }
    if specifier.starts_with('>') {
        return format!(">={target}");
    }
    for op in ["===", "==", "~="] {
        if specifier.starts_with(op) {
            return format!("{op}{target}");
        }
    }
    format!(">={target}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::indoc;

    #[test]
    fn only_exact_pins_keep_a_local_build() {
        for (requirement, expected) in [
            ("torch>=2", "torch>=2.15.0"),
            ("torch~=2.6", "torch~=2.15.0"),
            ("torch==2.6.0+cpu", "torch==2.15.0+cpu"),
        ] {
            assert_eq!(
                bump_requirement(requirement, "2.15.0+cpu").as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn bump_requirement_preserves_name_extras_and_marker() {
        assert_eq!(
            bump_requirement("httpx>=0.27", "0.30.0").as_deref(),
            Some("httpx>=0.30.0")
        );
        assert_eq!(
            bump_requirement("httpx[http2]>=0.27", "0.30.0").as_deref(),
            Some("httpx[http2]>=0.30.0")
        );
        assert_eq!(
            bump_requirement("httpx>=0.27 ; python_version < '3.13'", "0.30.0").as_deref(),
            Some("httpx>=0.30.0; python_version < '3.13'")
        );
        assert_eq!(bump_requirement(">=1,<2", "2.0.0"), None); // no name
        assert_eq!(bump_requirement("proto-shared", "1.0.0"), None); // bare, nothing to widen
        assert_eq!(
            bump_requirement("httpx~=0.27", "0.30.0").as_deref(),
            Some("httpx~=0.30.0")
        );
        assert_eq!(
            bump_requirement("httpx>=0.1,<0.3", "0.30.0").as_deref(),
            Some("httpx>=0.30.0")
        );
        assert_eq!(
            bump_requirement("httpx<0.30.0", "0.30.0").as_deref(),
            Some("httpx>=0.30.0")
        );
        assert_eq!(
            bump_requirement("httpx!=0.30.0", "0.30.0").as_deref(),
            Some("httpx>=0.30.0")
        );
        assert_eq!(
            bump_requirement("httpx>0.27", "0.30.0").as_deref(),
            Some("httpx>=0.30.0")
        );
    }

    #[test]
    fn rewrites_across_all_pep621_sections_preserving_layout() {
        let manifest = indoc! {r#"
            [project]
            dependencies = [
              # keep me
              "httpx>=0.27",
              "protobuf==6.0",
            ]

            [project.optional-dependencies]
            grpc = ["httpx>=0.27"]

            [dependency-groups]
            dev = ["ruff>=0.1", "httpx>=0.27"]
        "#};

        let after = widen_dependency_constraint(manifest, "httpx", "0.30.0")
            .expect("widen")
            .expect("changed");
        assert_eq!(
            after.matches("httpx>=0.30.0").count(),
            3,
            "all three entries widened: {after}"
        );
        assert!(after.contains("# keep me"), "array comment kept: {after}");
        assert!(
            after.contains("protobuf==6.0"),
            "other deps untouched: {after}"
        );
        assert!(after.contains("ruff>=0.1"), "other deps untouched: {after}");
    }

    #[test]
    fn rewrites_build_system_requires_floor() {
        let manifest = indoc! {r#"
            [project]
            dependencies = ["httpx>=0.27"]

            [build-system]
            requires = ["hatchling>=1.28.0"]
            build-backend = "hatchling.build"
        "#};

        let after = widen_build_requirement(manifest, "hatchling", "1.30.1")
            .expect("widen")
            .expect("changed");
        assert!(
            after.contains("hatchling>=1.30.1"),
            "build-backend floor raised: {after}"
        );
        assert!(
            after.contains(r#"build-backend = "hatchling.build""#),
            "the build-backend key is untouched: {after}"
        );

        // A second widen to the same target is a no-op: the floor already admits it.
        assert!(
            widen_build_requirement(&after, "hatchling", "1.30.1")
                .expect("idempotent widen")
                .is_none(),
            "an already-current floor reports no change"
        );
    }

    #[test]
    fn dependency_and_build_requirement_widens_stay_in_their_own_section() {
        // A package declared as BOTH a runtime dependency and the build backend, each with its own
        // floor. Widening one surface must never touch the other — they are independent constraints.
        let manifest_text = indoc! {r#"
            [project]
            dependencies = ["setuptools>=60"]

            [build-system]
            requires = ["setuptools>=70"]
            build-backend = "setuptools.build_meta"
        "#};

        let after = widen_dependency_constraint(manifest_text, "setuptools", "75.0")
            .expect("widen dep")
            .expect("changed");
        assert!(
            after.contains("setuptools>=75.0"),
            "runtime floor raised: {after}"
        );
        assert!(
            after.contains("setuptools>=70"),
            "build-backend floor untouched by a dependency widen: {after}"
        );

        let after = widen_build_requirement(manifest_text, "setuptools", "75.0")
            .expect("widen build")
            .expect("changed");
        assert!(
            after.contains("setuptools>=75.0"),
            "build floor raised: {after}"
        );
        assert!(
            after.contains("setuptools>=60"),
            "dependency floor untouched by a build-requirement widen: {after}"
        );
    }

    #[test]
    fn unconstrained_or_absent_dependency_reports_no_change() {
        let manifest = indoc! {r#"
            [project]
            dependencies = ["proto-shared", "httpx>=0.27"]
        "#};
        // A bare workspace dep has no specifier to widen.
        assert!(
            widen_dependency_constraint(manifest, "proto-shared", "1.0.0")
                .expect("widen")
                .is_none()
        );
        // A dependency declared nowhere here.
        assert!(
            widen_dependency_constraint(manifest, "tokio", "1.0.0")
                .expect("widen")
                .is_none()
        );
    }
}
