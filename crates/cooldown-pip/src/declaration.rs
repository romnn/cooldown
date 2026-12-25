//! The version constraints a Poetry `pyproject.toml` declares, read and edited in place.
//!
//! A package may be declared in several places at once: as a PEP 508 requirement in
//! `project.dependencies`, an extra or a PEP 735 group, and as an entry of a `[tool.poetry]`
//! dependency table.
//! An edit replaces the constraint alone, so the source, extras, markers, comments and layout of a
//! declaration stay as their author wrote them.

use crate::lock::normalize;
use cooldown_core::CoreError;
use cooldown_uv::{requirement, version};
use std::collections::HashMap;
use toml_edit::{DocumentMut, Item, TableLike, Value};

/// One version constraint a manifest declares.
pub(crate) struct Declared<'a> {
    /// The declared distribution's PEP 503-normalized name.
    pub(crate) name: &'a str,
    /// The constraint as written, such as `^1.2` or `>=1,<2`, and empty for a bare requirement.
    pub(crate) constraint: &'a str,
}

/// Returns `manifest` with every version constraint `edit` returns a replacement for replaced.
///
/// A declaration without a version, such as a Git or path dependency, is not visited.
///
/// # Errors
///
/// Returns [`CoreError::Parse`] if `manifest` is not TOML.
pub(crate) fn rewrite(
    manifest: &str,
    mut edit: impl FnMut(Declared<'_>) -> Option<String>,
) -> Result<String, CoreError> {
    let mut document: DocumentMut = manifest
        .parse()
        .map_err(|err| CoreError::Parse(format!("pyproject.toml: {err}")))?;

    // The PEP 508 requirement lists
    if let Some(project) = child(document.as_table_mut(), "project") {
        if let Some(requirements) = project.get_mut("dependencies") {
            rewrite_requirements(requirements, &mut edit);
        }
        rewrite_requirement_groups(project, "optional-dependencies", &mut edit);
    }
    rewrite_requirement_groups(document.as_table_mut(), "dependency-groups", &mut edit);

    // Poetry's own dependency tables
    if let Some(poetry) =
        child(document.as_table_mut(), "tool").and_then(|tool| child(tool, "poetry"))
    {
        for table in ["dependencies", "dev-dependencies"] {
            rewrite_table(poetry, table, &mut edit);
        }
        if let Some(groups) = child(poetry, "group") {
            for (_, group) in groups.iter_mut() {
                if let Some(group) = group.as_table_like_mut() {
                    rewrite_table(group, "dependencies", &mut edit);
                }
            }
        }
    }
    Ok(document.to_string())
}

/// The constraints `manifest` declares, by normalized distribution name.
///
/// # Errors
///
/// Returns [`CoreError::Parse`] if `manifest` is not TOML.
pub(crate) fn constraints(manifest: &str) -> Result<HashMap<String, Vec<String>>, CoreError> {
    let mut constraints: HashMap<String, Vec<String>> = HashMap::new();
    rewrite(manifest, |Declared { name, constraint }| {
        constraints
            .entry(name.to_string())
            .or_default()
            .push(constraint.to_string());
        None
    })?;
    Ok(constraints)
}

/// `constraint` moved to admit `target` under the operator its author chose.
///
/// A constraint no single operator describes, such as a compound range, becomes `>=target`.
pub(crate) fn widen(constraint: &str, target: &str) -> String {
    for operator in ["^", "~"] {
        if constraint
            .strip_prefix(operator)
            .is_some_and(|release| version::parse(release.trim()).is_some())
        {
            return format!("{operator}{target}");
        }
    }
    cooldown_uv::bump_specifier(constraint, target)
}

/// Whether `constraint` admits one version alone, as Poetry's bare `1.2.3` and `==1.2.3` do.
pub(crate) fn is_exact(constraint: &str) -> bool {
    version::parse(constraint.trim_start_matches('=').trim()).is_some()
}

fn child<'a>(table: &'a mut dyn TableLike, key: &str) -> Option<&'a mut dyn TableLike> {
    table.get_mut(key)?.as_table_like_mut()
}

/// Edits the requirement lists of the groups in `table`'s `key`.
fn rewrite_requirement_groups(
    table: &mut dyn TableLike,
    key: &str,
    edit: &mut impl FnMut(Declared<'_>) -> Option<String>,
) {
    if let Some(groups) = child(table, key) {
        for (_, requirements) in groups.iter_mut() {
            rewrite_requirements(requirements, edit);
        }
    }
}

fn rewrite_requirements(
    requirements: &mut Item,
    edit: &mut impl FnMut(Declared<'_>) -> Option<String>,
) {
    for value in requirements
        .as_array_mut()
        .into_iter()
        .flat_map(|requirements| requirements.iter_mut())
    {
        let rewritten = value
            .as_str()
            .and_then(|requirement| rewrite_requirement(requirement, edit));
        if let Some(rewritten) = rewritten {
            replace(value, rewritten);
        }
    }
}

/// The PEP 508 `requirement` with the replacement `edit` returns for its version specifier.
fn rewrite_requirement(
    requirement: &str,
    edit: &mut impl FnMut(Declared<'_>) -> Option<String>,
) -> Option<String> {
    let parsed = requirement::parse(requirement)?;
    if parsed.specifier.starts_with('@') {
        return None;
    }
    // Poetry writes the specifier in parentheses, which stay around the replacement.
    let constraint = parsed
        .specifier
        .strip_prefix('(')
        .and_then(|specifier| specifier.strip_suffix(')'))
        .unwrap_or(parsed.specifier)
        .trim();
    let replacement = edit(Declared {
        name: &normalize(parsed.name),
        constraint,
    })?;
    if constraint.is_empty() {
        let head = requirement
            .split(';')
            .next()
            .unwrap_or(requirement)
            .trim_end();
        let marker = requirement.get(head.len()..)?;
        return Some(format!("{head}{replacement}{marker}"));
    }
    // A specifier starts with an operator, which neither a name nor an extra can hold.
    Some(requirement.replacen(constraint, &replacement, 1))
}

/// Edits the entries of the Poetry dependency table that `parent` holds under `key`.
///
/// An entry is a constraint, a table that may hold one as its `version`, or a list of such tables
/// for different environments.
fn rewrite_table(
    parent: &mut dyn TableLike,
    key: &str,
    edit: &mut impl FnMut(Declared<'_>) -> Option<String>,
) {
    let Some(dependencies) = child(parent, key) else {
        return;
    };
    for (name, entry) in dependencies.iter_mut() {
        let name = normalize(name.get());
        if let Some(alternatives) = entry.as_array_mut() {
            for alternative in alternatives.iter_mut() {
                let version = alternative
                    .as_inline_table_mut()
                    .and_then(|alternative| alternative.get_mut("version"));
                rewrite_value(&name, version, edit);
            }
        } else if let Some(entry) = entry.as_table_like_mut() {
            let version = entry.get_mut("version").and_then(Item::as_value_mut);
            rewrite_value(&name, version, edit);
        } else {
            rewrite_value(&name, entry.as_value_mut(), edit);
        }
    }
}

fn rewrite_value(
    name: &str,
    value: Option<&mut Value>,
    edit: &mut impl FnMut(Declared<'_>) -> Option<String>,
) {
    let Some(value) = value else { return };
    let replacement = value
        .as_str()
        .and_then(|constraint| edit(Declared { name, constraint }));
    if let Some(replacement) = replacement {
        replace(value, replacement);
    }
}

/// Replaces `value`, keeping the spacing and comments around it.
fn replace(value: &mut Value, replacement: String) {
    let decor = value.decor().clone();
    *value = replacement.into();
    *value.decor_mut() = decor;
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre;
    use indoc::indoc;

    /// A move replaces the version of every declaration of the package, wherever it stands, and
    /// nothing else of the manifest.
    #[test]
    fn a_rewrite_touches_the_constraint_alone() -> eyre::Result<()> {
        let manifest = indoc! {r#"
            [project]
            dependencies = [
              # Proxies need SOCKS
              "Requests[socks] (>=2.28,<3); python_version >= '3.10'",
              "requests ; extra == 'plain'",
              "requests @ https://example.com/requests.whl",
              "requests-oauthlib>=1",
            ]
            optional-dependencies = { net = ["requests~=2.28"] }

            [dependency-groups]
            dev = ["requests>=2", { include-group = "lint" }]

            [tool.poetry.dependencies]
            python = ">=3.10"
            requests = { version = "^2.28", source = "corp", extras = ["socks"] }  # keep

            [tool.poetry.dev-dependencies]
            requests = [
              { version = "~2.28", python = "<3.12" },
              { git = "https://example.com/requests.git", python = ">=3.12" },
            ]

            [tool.poetry.group.test.dependencies.requests]
            version = "2.*"
            optional = true
        "#};

        let rewritten = rewrite(manifest, |Declared { name, .. }| {
            (name == "requests").then(|| "==2.31.0".to_string())
        })?;

        assert_eq!(
            rewritten,
            manifest
                .replace("(>=2.28,<3)", "(==2.31.0)")
                .replace("requests ;", "requests==2.31.0 ;")
                .replace("~=2.28", "==2.31.0")
                .replace("requests>=2\"", "requests==2.31.0\"")
                .replace("^2.28", "==2.31.0")
                .replace("~2.28", "==2.31.0")
                .replace("2.*", "==2.31.0")
        );
        // Without a replacement, the manifest is untouched
        assert_eq!(rewrite(manifest, |_| None)?, manifest);
        Ok(())
    }

    /// A range moves under its own operator, so a caret stays a caret.
    #[test]
    fn widening_keeps_the_operator() {
        for (constraint, widened) in [
            ("^2.28", "^3.1.0"),
            ("~2.28", "~3.1.0"),
            ("~=2.28", "~=3.1.0"),
            (">=2.28", ">=3.1.0"),
            // No one operator describes these
            (">=2.28,<3", ">=3.1.0"),
            ("^2.28,!=2.30", ">=3.1.0"),
            ("^1 || ^2", ">=3.1.0"),
        ] {
            assert_eq!(widen(constraint, "3.1.0"), widened, "{constraint}");
        }
    }

    #[test]
    fn a_bare_version_is_an_exact_pin() {
        for exact in ["2.28.0", "==2.28.0", "=== 2.28.0"] {
            assert!(is_exact(exact), "{exact}");
        }
        for range in [
            "", "*", "2.*", "==2.*", "^2.28", "~2.28", ">=2.28", ">=2,<3",
        ] {
            assert!(!is_exact(range), "{range}");
        }
    }
}
