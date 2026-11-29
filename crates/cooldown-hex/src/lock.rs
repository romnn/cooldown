//! Parsing `mix.lock` (the resolved graph) and `mix.exs` (the direct deps).
//!
//! `mix.lock` is an Elixir map literal with one entry per line, keyed by the app name Mix gives the
//! dependency.
//! A Hex entry is the tuple `{:hex, :package, "version", "inner checksum", [managers], [deps],
//! "repo", "outer checksum"}`, whose package differs from the app name for an aliased dependency
//! (`{:parsec, "~> 1.2", hex: :nimble_parsec}`).
//! `mix.lock` does not record which deps are direct, so that split is recovered from the `deps`
//! list in `mix.exs`.

use std::collections::{BTreeMap, HashMap};

/// The Hex release a `mix.lock` entry locks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HexPin {
    /// The Hex package, which an aliased dependency names apart from its app name.
    pub package: String,
    /// The locked version.
    pub version: String,
    /// The repository the release comes from: `hexpm` for the public hex.pm, `hexpm:<org>` for an
    /// organization's private packages, or another configured repository.
    /// It is `None` for an old-format entry that does not record its repository.
    pub repo: Option<String>,
}

impl HexPin {
    /// Whether the release comes from the public hex.pm, the repository whose release history
    /// cooldown reads and whose packages OSV's `Hex` ecosystem describes.
    ///
    /// A private repository's package merely shares the name, and an old-format entry names no
    /// repository at all, so neither is one.
    #[must_use]
    pub fn is_hexpm(&self) -> bool {
        self.repo.as_deref() == Some(crate::registry::HEXPM)
    }
}

/// Every entry of a `mix.lock`, keyed by the app name Mix gives the dependency, with the Hex
/// release it locks, or `None` for a Git or other non-Hex source.
///
/// A line that is not an entry, such as the map's braces, is skipped.
#[must_use]
pub fn parse(content: &str) -> BTreeMap<String, Option<HexPin>> {
    content.lines().filter_map(parse_entry).collect()
}

/// Parses one lock line `"app": {…},` into its app name and the Hex release it locks.
fn parse_entry(line: &str) -> Option<(String, Option<HexPin>)> {
    let (app, rest) = line.trim().strip_prefix('"')?.split_once("\":")?;
    let elements = tuple_elements(rest.trim_start())?;
    let hex = match elements.as_slice() {
        [":hex", package, version, rest @ ..] => Some(HexPin {
            package: package.trim_start_matches(':').to_owned(),
            version: unquote(version)?.to_owned(),
            // The repository is the seventh element, after the checksum, the managers and the
            // dependencies.
            repo: rest
                .get(3)
                .and_then(|repo| unquote(repo))
                .map(str::to_owned),
        }),
        _ => None,
    };
    Some((app.to_owned(), hex))
}

/// The top-level elements, trimmed, of the tuple that `text` opens with.
///
/// Commas inside a nested list, tuple or string do not separate elements.
fn tuple_elements(text: &str) -> Option<Vec<&str>> {
    elements(text, '{', '}')
}

/// The top-level elements, trimmed, of the list that `text` opens with.
fn list_elements(text: &str) -> Option<Vec<&str>> {
    elements(text, '[', ']')
}

/// The top-level elements, trimmed, of the `open`…`close` collection that `text` opens with.
fn elements(text: &str, open: char, close: char) -> Option<Vec<&str>> {
    let body = text.strip_prefix(open)?;
    let mut elements = Vec::new();
    let mut depth = 0_usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut start = 0;
    for (index, character) in body.char_indices() {
        if in_string {
            match character {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match character {
            '"' => in_string = true,
            '{' | '[' => depth += 1,
            character if character == close && depth == 0 => {
                let last = body.get(start..index)?.trim();
                // A trailing comma leaves no element after it.
                if !last.is_empty() || elements.is_empty() {
                    elements.push(last);
                }
                return Some(elements);
            }
            '}' | ']' => depth = depth.checked_sub(1)?,
            ',' if depth == 0 => {
                elements.push(body.get(start..index)?.trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    None
}

/// The contents of the Elixir string literal `element`.
fn unquote(element: &str) -> Option<&str> {
    element.strip_prefix('"')?.strip_suffix('"')
}

/// One exact dependency edge of a `mix.lock` entry: the entry's release requires its
/// dependency at exactly `version`, which caps that dependency there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExactEdge {
    /// The app name of the entry that requires the dependency.
    pub requirer: String,
    /// The version the lock holds of the requirer.
    pub requirer_version: String,
    /// The requirement as the lock records it, such as `== 1.1.2` or `1.1.2`.
    pub requirement: String,
    /// The one version the requirement admits.
    pub version: String,
}

/// Every exact dependency edge of `mix.lock`, keyed by the dependency's app name.
///
/// Each Hex entry lists its release's requirements, `[{:dep, "requirement", [hex: :dep, …]}, …]`,
/// and Hex resolves one version per app, so an exact requirement caps the dependency at the
/// version it names.
/// A range or a compound requirement caps nothing.
#[must_use]
pub fn exact_edges(content: &str) -> HashMap<String, Vec<ExactEdge>> {
    let mut edges: HashMap<String, Vec<ExactEdge>> = HashMap::new();
    for line in content.lines() {
        let Some((requirer, rest)) = line
            .trim()
            .strip_prefix('"')
            .and_then(|line| line.split_once("\":"))
        else {
            continue;
        };
        let Some(elements) = tuple_elements(rest.trim_start()) else {
            continue;
        };
        let [":hex", _, requirer_version, _, _, dependencies, ..] = elements.as_slice() else {
            continue;
        };
        let (Some(requirer_version), Some(dependencies)) =
            (unquote(requirer_version), list_elements(dependencies))
        else {
            continue;
        };
        for dependency in dependencies {
            let Some(parts) = tuple_elements(dependency) else {
                continue;
            };
            let [name, requirement, ..] = parts.as_slice() else {
                continue;
            };
            let (Some(name), Some(requirement)) = (name.strip_prefix(':'), unquote(requirement))
            else {
                continue;
            };
            if let Some(version) = exact_requirement(requirement) {
                edges.entry(name.to_owned()).or_default().push(ExactEdge {
                    requirer: requirer.to_owned(),
                    requirer_version: requirer_version.to_owned(),
                    requirement: requirement.to_owned(),
                    version: version.to_owned(),
                });
            }
        }
    }
    edges
}

/// The version from a lone exact Hex requirement, `== X` or a bare `X`, or `None` for a range
/// (`~> 1.0`, `>= 1`), a compound requirement (`>= 1 and < 2`, `1 or 2`), or a wildcard.
fn exact_requirement(requirement: &str) -> Option<&str> {
    let requirement = requirement.trim();
    if requirement.contains(" and ") || requirement.contains(" or ") || requirement.contains(',') {
        return None;
    }
    let version = requirement
        .strip_prefix("==")
        .map_or(requirement, str::trim);
    crate::version::parse(version).is_some().then_some(version)
}

/// The dependencies `mix.exs` declares in its `deps` function, each with its requirement when the
/// declaration spells it as a string literal, `{:name, "~> 1.1", …}`.
///
/// Each declaration is a tuple of the literal list the function returns; a comment is no
/// declaration, and an app declared twice has no single requirement.
/// A requirement that is not a literal, such as a `path:` or `git:` source or a module attribute,
/// is `None`.
#[must_use]
pub fn direct_requirements(manifest: &str) -> HashMap<String, Option<String>> {
    let mut out: HashMap<String, Option<String>> = HashMap::new();
    let Some(block) = deps_block(manifest) else {
        return out;
    };
    let code = without_comments(block);
    let Some(list) = code
        .find('[')
        .and_then(|start| list_elements(&code[start..]))
    else {
        return out;
    };
    for declaration in list {
        let Some(parts) = tuple_elements(declaration) else {
            continue;
        };
        let Some(app) = parts.first().and_then(|name| name.strip_prefix(':')) else {
            continue;
        };
        let requirement = parts
            .get(1)
            .and_then(|requirement| unquote(requirement))
            .map(str::to_owned);
        out.entry(app.to_owned())
            .and_modify(|seen| *seen = None)
            .or_insert(requirement);
    }
    out
}

/// `code` with every `#` comment removed, a `#` inside a string kept.
fn without_comments(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    for line in code.lines() {
        let mut in_string = false;
        let mut escaped = false;
        for character in line.chars() {
            if in_string {
                match character {
                    _ if escaped => escaped = false,
                    '\\' => escaped = true,
                    '"' => in_string = false,
                    _ => {}
                }
            } else if character == '#' {
                break;
            } else if character == '"' {
                in_string = true;
            }
            out.push(character);
        }
        out.push('\n');
    }
    out
}

/// Extracts the body of the `deps` function: the text between `deps do` and the function's closing
/// `end`. Returns `None` if no such function is found.
fn deps_block(src: &str) -> Option<&str> {
    let start = src.find("deps do")?;
    let after = &src[start..];
    let end = after
        .find("\n  end")
        .or_else(|| after.find("\nend"))
        .unwrap_or(after.len());
    Some(&after[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::indoc;

    const MIX_EXS: &str = "defmodule Demo.MixProject do\n  use Mix.Project\n  def project do\n    [app: :demo, deps: deps()]\n  end\n  defp deps do\n    [\n      {:jason, \"~> 1.4\"},\n      {:plug, \"~> 1.14\"}\n    ]\n  end\nend\n";

    fn hex(package: &str, version: &str, repo: Option<&str>) -> HexPin {
        HexPin {
            package: package.to_owned(),
            version: version.to_owned(),
            repo: repo.map(str::to_owned),
        }
    }

    /// Each entry is keyed by its app name and read by tuple position, so an alias keeps its
    /// package apart from its app name, a requirement string is never taken for the repository,
    /// and an entry from a private repository, an old-format entry and a Git checkout are told
    /// apart from a hex.pm release.
    #[test]
    fn entries_are_read_by_tuple_position() {
        let lock = indoc! {r#"
            %{
              "parsec": {:hex, :nimble_parsec, "1.4.0", "abc", [:mix], [], "hexpm", "def"},
              "plug": {:hex, :plug, "1.14.0", "ghi", [:mix], [{:mime, "~> 1.0", [hex: :mime, repo: "hexpm", optional: false]}], "hexpm", "jkl"},
              "private": {:hex, :private, "0.1.0", "abc", [:mix], [], "hexpm:acme", "def"},
              "legacy": {:hex, :legacy, "0.2.0", "abc", [:mix], [{:mime, "~> 1.0", [hex: :mime]}]},
              "local": {:git, "https://example.com/local.git", "0123abc", []},
            }
        "#};

        let entries = parse(lock);

        assert_eq!(
            entries,
            BTreeMap::from([
                (
                    "parsec".to_owned(),
                    Some(hex("nimble_parsec", "1.4.0", Some("hexpm")))
                ),
                (
                    "plug".to_owned(),
                    Some(hex("plug", "1.14.0", Some("hexpm")))
                ),
                (
                    "private".to_owned(),
                    Some(hex("private", "0.1.0", Some("hexpm:acme")))
                ),
                ("legacy".to_owned(), Some(hex("legacy", "0.2.0", None))),
                ("local".to_owned(), None),
            ])
        );
        // Only the public hex.pm's releases count as hex.pm packages.
        let hexpm: Vec<&str> = entries
            .iter()
            .filter(|(_, pin)| pin.as_ref().is_some_and(HexPin::is_hexpm))
            .map(|(app, _)| app.as_str())
            .collect();
        assert_eq!(hexpm, ["parsec", "plug"]);
    }

    #[test]
    fn direct_reads_deps_function() {
        let direct = direct_requirements(MIX_EXS);
        assert_eq!(direct.get("jason"), Some(&Some("~> 1.4".to_owned())));
        assert_eq!(direct.get("plug"), Some(&Some("~> 1.14".to_owned())));
        assert!(!direct.contains_key("mime")); // only inside the lock as a transitive
    }

    /// Only the declarations of the list `deps` returns count, each with its literal requirement:
    /// a commented-out tuple is none, a multiline one is read whole, a non-literal requirement
    /// is none, and an app declared twice has no single requirement.
    #[test]
    fn direct_requirements_read_the_literal_list_alone() {
        let manifest = indoc! {r#"
            defmodule Demo.MixProject do
              use Mix.Project
              def project do
                [app: :demo, deps: deps()]
              end
              defp deps do
                [
                  {:makeup, "~> 1.0"},
                  # {:makeup, "1.1.0"},
                  {:jason,
                   "1.4.1",
                   only: :test},
                  {:local, path: "../local"},
                  {:twice, "~> 1.0"},
                  {:twice, "~> 2.0", only: :dev}
                ]
              end
            end
        "#};
        let direct = direct_requirements(manifest);
        assert_eq!(direct.get("makeup"), Some(&Some("~> 1.0".to_owned())));
        assert_eq!(direct.get("jason"), Some(&Some("1.4.1".to_owned())));
        assert_eq!(direct.get("local"), Some(&None));
        assert_eq!(direct.get("twice"), Some(&None));
        assert_eq!(direct.len(), 4);
    }

    /// Each exact edge, `== X` or a bare `X`, names its requirer and the version the lock holds of
    /// it; a range or a compound requirement is no edge.
    #[test]
    fn exact_edges_name_their_requirer() {
        let lock = "%{\n  \"app\": {:hex, :app, \"1.0.0\", \"h1\", [:mix], [{:protobuf, \"== 6.33.5\", [hex: :protobuf]}, {:mime, \"~> 1.0\", [hex: :mime]}, {:makeup, \"1.1.2\", [hex: :makeup, repo: \"hexpm\", optional: false]}], \"hexpm\", \"h2\"},\n  \"plug\": {:hex, :plug, \"1.14.0\", \"g\", [:mix], [{:cowboy, \">= 2.7 and < 3.0\", [hex: :cowboy]}], \"hexpm\", \"j\"},\n}\n";
        let edges = exact_edges(lock);
        let edge = |name: &str| edges.get(name).map(Vec::as_slice);
        assert_eq!(
            edge("protobuf"),
            Some(
                [ExactEdge {
                    requirer: "app".to_owned(),
                    requirer_version: "1.0.0".to_owned(),
                    requirement: "== 6.33.5".to_owned(),
                    version: "6.33.5".to_owned(),
                }]
                .as_slice()
            )
        );
        assert_eq!(
            edge("makeup").map(|edges| edges[0].version.as_str()),
            Some("1.1.2")
        );
        assert_eq!(edge("mime"), None); // `~> 1.0` is a range
        assert_eq!(edge("cowboy"), None); // compound requirement
        assert_eq!(edges.len(), 2);
    }

    #[test]
    fn exact_requirement_recognises_a_lone_exact_version() {
        assert_eq!(exact_requirement("== 6.33.5"), Some("6.33.5"));
        assert_eq!(exact_requirement("==6.33.5"), Some("6.33.5"));
        assert_eq!(exact_requirement("6.33.5"), Some("6.33.5"));
        assert_eq!(exact_requirement("~> 1.0"), None);
        assert_eq!(exact_requirement(">= 1.0"), None);
        assert_eq!(exact_requirement(">= 1.0 and < 2.0"), None);
        assert_eq!(exact_requirement("1.0.0 or 1.0.1"), None);
    }
}
