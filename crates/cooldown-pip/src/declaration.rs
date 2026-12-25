//! The version constraints a Poetry `pyproject.toml` declares, read and edited in place.
//!
//! A package may be declared in several places at once: as a PEP 508 requirement in
//! `project.dependencies`, an extra or a PEP 735 group, and as an entry of a `[tool.poetry]`
//! dependency table.
//! An edit replaces the value that holds the constraint, so the source, extras, markers, comments
//! and layout of a declaration stay as their author wrote them.
//!
//! Poetry adds `^1.2`, `~1.2`, a bare `1.2`, spaces for commas and `||` to the operators of PEP 440.

use crate::lock::normalize;
use cooldown_core::{CoreError, RewriteMode};
use cooldown_uv::{requirement, version};
use std::ops::Range;
use toml::Spanned;
use toml::de::{DeTable, DeValue};

/// One version constraint a manifest declares.
pub(crate) struct Declaration {
    /// The declared distribution's PEP 503-normalized name.
    pub(crate) name: String,
    /// The constraint as written, such as `^1.2` or `>=1,<2`, and empty for a bare requirement.
    pub(crate) constraint: String,
    /// What precedes the constraint in its value: the name and extras of a PEP 508 requirement.
    head: String,
    /// What follows the constraint in its value: the marker of a PEP 508 requirement.
    tail: String,
    /// Where the manifest holds the value.
    span: Range<usize>,
}

/// The version constraints `manifest` declares.
///
/// A declaration without a version, such as a Git or path dependency, is left out.
///
/// # Errors
///
/// Returns [`CoreError::Parse`] if `manifest` is not TOML.
pub(crate) fn declarations(manifest: &str) -> Result<Vec<Declaration>, CoreError> {
    let document = DeTable::parse(manifest)
        .map_err(|err| CoreError::Parse(format!("pyproject.toml: {err}")))?;
    let document = document.get_ref();
    let mut declarations = Vec::new();

    // The PEP 508 requirement lists
    if let Some(project) = child(document, "project") {
        let requirements = project.get("dependencies");
        declarations.extend(requirements.into_iter().flat_map(read_requirements));
        declarations.extend(read_requirement_groups(project, "optional-dependencies"));
    }
    declarations.extend(read_requirement_groups(document, "dependency-groups"));

    // Poetry's own dependency tables
    if let Some(poetry) = child(document, "tool").and_then(|tool| child(tool, "poetry")) {
        declarations.extend(read_table(poetry, "dependencies"));
        declarations.extend(read_table(poetry, "dev-dependencies"));
        let groups = child(poetry, "group").into_iter().flat_map(DeTable::values);
        for group in groups.filter_map(|group| group.get_ref().as_table()) {
            declarations.extend(read_table(group, "dependencies"));
        }
    }
    Ok(declarations)
}

/// Returns `manifest` with the constraint of each of its `declarations` replaced for which
/// `replacement` returns another one.
pub(crate) fn rewrite(
    manifest: &str,
    declarations: &[Declaration],
    mut replacement: impl FnMut(&Declaration) -> Option<String>,
) -> String {
    let mut edits: Vec<(Range<usize>, String)> = declarations
        .iter()
        .filter_map(|declaration| {
            let Declaration {
                head, tail, span, ..
            } = declaration;
            let value = format!("{head}{}{tail}", replacement(declaration)?);
            Some((span.clone(), toml::Value::String(value).to_string()))
        })
        .collect();

    // An edit leaves every offset before it as it was.
    edits.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
    let mut rewritten = manifest.to_string();
    for (span, value) in edits {
        rewritten.replace_range(span, &value);
    }
    rewritten
}

/// Whether `constraint` admits `target`.
///
/// One that Poetry would refuse admits nothing.
pub(crate) fn admits(constraint: &str, target: &str) -> bool {
    is_any(constraint)
        || alternatives(constraint)
            .any(|alternative| terms(alternative).iter().all(|term| term.admits(target)))
}

/// Whether `constraint` admits one version alone, as Poetry's bare `1.2.3` and `==1.2.3` do.
pub(crate) fn is_exact(constraint: &str) -> bool {
    version::parse(constraint.trim_start_matches('=').trim()).is_some()
}

/// The constraint a package keeps to unless `--rewrite` is given: all of `constraints` that name
/// more than a version to start from, such as `<2`, `>=1,<2`, `1.*` or `^1 || ^2`.
///
/// Exact pins are left out, since they hold whatever is given.
pub(crate) fn bound<'a>(constraints: impl IntoIterator<Item = &'a str>) -> Option<String> {
    constraints
        .into_iter()
        .filter(|constraint| {
            !is_any(constraint) && !is_exact(constraint) && raised_operator(constraint).is_none()
        })
        .map(str::to_string)
        .reduce(|left, right| {
            if left == right {
                return left;
            }
            // `||` binds looser than a comma, so each pair of alternatives is one of its own.
            let pairs: Vec<String> = alternatives(&left)
                .flat_map(|left| alternatives(&right).map(move |right| format!("{left},{right}")))
                .collect();
            pairs.join(" || ")
        })
}

/// The constraint that takes the place of `constraint` to land `target`, or `None` where
/// `constraint` stays.
///
/// A constraint that admits `target` stays unless `mode` raises it, and a raised one keeps its
/// operator.
/// One that no single operator describes stays wherever it can and becomes `>=target` where it
/// cannot, which only `--rewrite` plans, because it is a [`bound`].
pub(crate) fn raised(constraint: &str, target: &str, mode: RewriteMode) -> Option<String> {
    let operator = raised_operator(constraint);
    if admits(constraint, target) && (mode == RewriteMode::Auto || operator.is_none()) {
        return None;
    }
    Some(format!("{}{target}", operator.unwrap_or(">=")))
}

/// The operator `constraint` keeps when the version it starts from is raised, or `None` for a
/// constraint that says more than that.
fn raised_operator(constraint: &str) -> Option<&'static str> {
    let mut alternatives = alternatives(constraint);
    let (Some(only), None) = (alternatives.next(), alternatives.next()) else {
        return None;
    };
    match terms(only).as_slice() {
        [Term { operator, .. }] => match *operator {
            "^" => Some("^"),
            "~" => Some("~"),
            "~=" => Some("~="),
            ">" | ">=" => Some(">="),
            _ => None,
        },
        _ => None,
    }
}

fn is_any(constraint: &str) -> bool {
    matches!(constraint.trim(), "" | "*")
}

/// One comparison of a constraint.
struct Term<'a> {
    /// The operator, empty before a bare version.
    operator: &'a str,
    version: &'a str,
}

impl Term<'_> {
    fn admits(&self, target: &str) -> bool {
        let Term { operator, version } = *self;
        let specifier = match operator {
            "" | "=" => format!("=={version}"),
            "^" | "~" => match ceiling(operator, version) {
                Some(ceiling) => format!(">={version},<{ceiling}"),
                None => return false,
            },
            _ => format!("{operator}{version}"),
        };
        version::version_in_range(&specifier, target)
    }
}

/// The first release that the caret or tilde range from `version` leaves out, as Poetry reads it.
fn ceiling(operator: &str, version: &str) -> Option<String> {
    let version = version::parse(version)?;
    let release = version.release();
    let last = release.len().checked_sub(1)?;
    // A caret range ends before the next breaking release, and a tilde range before the next minor.
    let raised = match operator {
        "^" => release.iter().position(|part| *part != 0).unwrap_or(last),
        _ => last.min(1),
    };
    let mut parts: Vec<u64> = release.iter().copied().take(raised.min(2) + 1).collect();
    *parts.last_mut()? += 1;
    let parts: Vec<String> = parts.iter().map(u64::to_string).collect();
    Some(format!("{}!{}", version.epoch(), parts.join(".")))
}

/// The alternatives `constraint` joins with `||`.
fn alternatives(constraint: &str) -> impl Iterator<Item = &str> {
    constraint
        .split('|')
        .map(str::trim)
        .filter(|alternative| !alternative.is_empty())
}

/// The comparisons that hold together in `alternative`.
fn terms(alternative: &str) -> Vec<Term<'_>> {
    let mut terms = Vec::new();
    let mut pending = "";
    for word in alternative
        .split([',', ' ', '\t'])
        .filter(|word| !word.is_empty())
    {
        let version = word.trim_start_matches(['^', '~', '=', '<', '>', '!']);
        let operator = match word.strip_suffix(version).unwrap_or_default() {
            "" => std::mem::take(&mut pending),
            operator => operator,
        };
        if version.is_empty() {
            // Poetry allows a space between an operator and its version.
            pending = operator;
        } else {
            terms.push(Term { operator, version });
        }
    }
    terms
}

fn child<'a, 'i>(table: &'a DeTable<'i>, key: &str) -> Option<&'a DeTable<'i>> {
    table.get(key)?.get_ref().as_table()
}

/// The requirements of the groups in `table`'s `key`.
fn read_requirement_groups(table: &DeTable<'_>, key: &str) -> Vec<Declaration> {
    child(table, key)
        .into_iter()
        .flat_map(DeTable::values)
        .flat_map(read_requirements)
        .collect()
}

fn read_requirements(requirements: &Spanned<DeValue<'_>>) -> Vec<Declaration> {
    requirements
        .get_ref()
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(read_requirement)
        .collect()
}

/// The version constraint of a PEP 508 requirement.
fn read_requirement(value: &Spanned<DeValue<'_>>) -> Option<Declaration> {
    let text = value.get_ref().as_str()?;
    let parsed = requirement::parse(text)?;
    if parsed.specifier.starts_with('@') {
        return None;
    }
    // Poetry writes the specifier in parentheses, which stay around a replacement.
    let constraint = parsed
        .specifier
        .strip_prefix('(')
        .and_then(|specifier| specifier.strip_suffix(')'))
        .unwrap_or(parsed.specifier)
        .trim();
    let (head, tail) = if constraint.is_empty() {
        let head = text.split(';').next().unwrap_or(text).trim_end();
        (head, text.strip_prefix(head)?)
    } else {
        // A specifier starts with an operator, which neither a name nor an extra can hold.
        text.split_once(constraint)?
    };
    Some(Declaration {
        name: normalize(parsed.name),
        constraint: constraint.to_string(),
        head: head.to_string(),
        tail: tail.to_string(),
        span: value.span(),
    })
}

/// The constraints of the Poetry dependency table that `parent` holds under `key`.
///
/// An entry is a constraint, a table that may hold one as its `version`, or a list of such tables
/// for different environments.
fn read_table(parent: &DeTable<'_>, key: &str) -> Vec<Declaration> {
    let mut declarations = Vec::new();
    for (name, entry) in child(parent, key).into_iter().flatten() {
        let alternatives = match entry.get_ref() {
            DeValue::Array(alternatives) => alternatives.iter().collect(),
            _ => vec![entry],
        };
        for alternative in alternatives {
            let value = match alternative.get_ref() {
                DeValue::Table(table) => table.get("version"),
                _ => Some(alternative),
            };
            let Some(value) = value else { continue };
            let Some(constraint) = value.get_ref().as_str() else {
                continue;
            };
            declarations.push(Declaration {
                name: normalize(name.get_ref()),
                constraint: constraint.to_string(),
                head: String::new(),
                tail: String::new(),
                span: value.span(),
            });
        }
    }
    declarations
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre;
    use indoc::indoc;

    const MANIFEST: &str = indoc! {r#"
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

        [[tool.poetry.group.docs.dependencies.requests]]
        version = "2.28.0"

        [tool.poetry.group.test.dependencies.requests]
        version = "2.*"
        optional = true
    "#};

    /// A move replaces the version of every declaration of the package, wherever it stands, and
    /// nothing else of the manifest, not even its line endings or byte order mark.
    #[test]
    fn a_rewrite_touches_the_constraint_alone() -> eyre::Result<()> {
        let windows = format!("\u{feff}{}", MANIFEST.replace('\n', "\r\n"));
        for manifest in [MANIFEST, &windows] {
            let declarations = declarations(manifest)?;

            let rewritten = rewrite(manifest, &declarations, |declaration| {
                (declaration.name == "requests").then(|| "==2.31.0".to_string())
            });

            assert_eq!(
                rewritten,
                manifest
                    .replace("(>=2.28,<3)", "(==2.31.0)")
                    .replace("requests ;", "requests==2.31.0 ;")
                    .replace("~=2.28", "==2.31.0")
                    .replace("requests>=2\"", "requests==2.31.0\"")
                    .replace("^2.28", "==2.31.0")
                    .replace("~2.28", "==2.31.0")
                    .replace("\"2.28.0\"", "\"==2.31.0\"")
                    .replace("2.*", "==2.31.0")
            );
            // Without a replacement, the manifest is untouched
            assert_eq!(rewrite(manifest, &declarations, |_| None), manifest);
        }
        Ok(())
    }

    /// The constraint language is Poetry's own: the ranges of `^`, `~` and a wildcard, a space for
    /// a comma or after an operator, and `||`.
    #[test]
    fn a_constraint_admits_what_poetry_does() {
        for (constraint, admitted, refused) in [
            ("^1.2.3", "1.9", "2.0"),
            ("^0.2.3", "0.2.9", "0.3"),
            ("^0.0.3", "0.0.3", "0.0.4"),
            ("^0.0", "0.0.9", "0.1"),
            ("^0", "0.9", "1.0"),
            ("^1!2.3", "1!2.9", "2.3"),
            ("~1.2.3", "1.2.9", "1.3"),
            ("~1", "1.9", "2.0"),
            ("~=1.2", "1.9", "2.0"),
            ("1.2", "1.2.0", "1.2.1"),
            ("=1.2", "1.2.0", "1.2.1"),
            ("1.*", "1.9", "2.0"),
            ("!=1.4", "1.5", "1.4"),
            ("^1.2,<1.5", "1.4", "1.9"),
            (">=1 <2", "1.9", "2.0"),
            (">= 1, < 2", "1.9", "2.0"),
            ("^1 || >=3,<4", "3.5", "2.0"),
            ("<2", "1.9", "2.0rc1"),
        ] {
            assert!(admits(constraint, admitted), "{constraint} {admitted}");
            assert!(!admits(constraint, refused), "{constraint} {refused}");
        }
        for constraint in ["", "*"] {
            assert!(admits(constraint, "1.0"), "{constraint}");
        }
        assert!(!admits("1.0 - 2.0", "1.5"));
    }

    /// A constraint gives way only as far as it must: one that admits the target stays, a single
    /// operator is kept, and `--rewrite` raises every range and crosses the others.
    #[test]
    fn a_raised_constraint_keeps_its_operator() {
        for (constraint, target, auto, always) in [
            ("^2.28", "3.1.0", Some("^3.1.0"), Some("^3.1.0")),
            ("^2.28", "2.30.0", None, Some("^2.30.0")),
            ("~2.28", "3.1.0", Some("~3.1.0"), Some("~3.1.0")),
            ("~=2.28", "3.1.0", Some("~=3.1.0"), Some("~=3.1.0")),
            (">=2.28", "3.1.0", None, Some(">=3.1.0")),
            (">=2.28", "2.27.0", Some(">=2.27.0"), Some(">=2.27.0")),
            // These admit the target, so nothing they say is lost.
            ("", "3.1.0", None, None),
            ("*", "3.1.0", None, None),
            (">=2.28,<4", "3.1.0", None, None),
            ("^2 || ^3", "3.1.0", None, None),
        ] {
            for (mode, raises) in [(RewriteMode::Auto, auto), (RewriteMode::Always, always)] {
                let raised = raised(constraint, target, mode);
                assert_eq!(raised.as_deref(), raises, "{constraint} {target} {mode:?}");
            }
        }
        // Only `--rewrite` plans a target that these exclude.
        for constraint in [">=2.28,<3", "^2.28,!=2.30", "^1 || ^2", "2.*", "==2.*"] {
            assert_eq!(
                raised(constraint, "3.1.0", RewriteMode::Always).as_deref(),
                Some(">=3.1.0"),
                "{constraint}"
            );
        }
    }

    /// What a constraint says beyond a version to start from holds, in every declaration at once.
    #[test]
    fn a_bound_holds_for_every_declaration() {
        for free in [
            "", "*", "^1.2", "~1.2", "~=1.2", ">1.2", ">=1.2", "1.2", "==1.2",
        ] {
            assert_eq!(bound([free]), None, "{free}");
        }
        for held in [
            "<2",
            ">=1,<2",
            "^1.2,<1.5",
            ">=1 <2",
            "1.*",
            "!=1.4",
            "^1 || ^2",
        ] {
            assert_eq!(bound(["^1.2", held, held]).as_deref(), Some(held));
        }
        assert_eq!(
            bound(["^1 || >=3", "<4"]).as_deref(),
            Some("^1,<4 || >=3,<4")
        );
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
