//! Parsing `mix.lock` (the resolved graph) and `mix.exs` (the direct deps).
//!
//! `mix.lock` is an Elixir map literal with one entry per line, keyed by the app name Mix gives the
//! dependency.
//! A Hex entry is the tuple `{:hex, :package, "version", "inner checksum", [managers], [deps],
//! "repo", "outer checksum"}`, whose package differs from the app name for an aliased dependency
//! (`{:parsec, "~> 1.2", hex: :nimble_parsec}`).
//! `mix.lock` does not record which deps are direct, so that split is recovered from the `deps`
//! list in `mix.exs`, as far as its text shows it.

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

/// The app name and the tuple elements of one lock line `"app": {…},`.
fn entry(line: &str) -> Option<(&str, Vec<&str>)> {
    let (app, rest) = line.trim().strip_prefix('"')?.split_once(r#"":"#)?;
    Some((app, tuple_elements(rest.trim_start())?))
}

/// Parses one lock line `"app": {…},` into its app name and the Hex release it locks.
fn parse_entry(line: &str) -> Option<(String, Option<HexPin>)> {
    let (app, elements) = entry(line)?;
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
    elements(text, '{', '}').map(|(elements, _)| elements)
}

/// The top-level elements, trimmed, of the tuple `text` is, with nothing after it.
fn whole_tuple(text: &str) -> Option<Vec<&str>> {
    elements(text, '{', '}').and_then(|(elements, rest)| rest.trim().is_empty().then_some(elements))
}

/// The top-level elements, trimmed, of the list that `text` opens with.
fn list_elements(text: &str) -> Option<Vec<&str>> {
    elements(text, '[', ']').map(|(elements, _)| elements)
}

/// The top-level elements, trimmed, of the list `text` is, with nothing after it.
fn whole_list(text: &str) -> Option<Vec<&str>> {
    elements(text, '[', ']').and_then(|(elements, rest)| rest.trim().is_empty().then_some(elements))
}

/// The top-level elements, trimmed, of the `open`…`close` collection that `text` opens with, and
/// the text after it.
fn elements(text: &str, open: char, close: char) -> Option<(Vec<&str>, &str)> {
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
                return Some((elements, body.get(index + close.len_utf8()..)?));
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

/// One dependency edge of a `mix.lock` entry: the entry's release requires `dependency`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LockEdge {
    /// The app name of the entry that requires the dependency.
    pub requirer: String,
    /// The version the lock holds of the requirer.
    pub requirer_version: String,
    /// The app name of the required dependency.
    pub dependency: String,
    /// The requirement as the lock records it, such as `~> 1.0` or a bare `1.1.2`.
    pub requirement: String,
}

/// Every dependency edge of the Hex entries of `mix.lock`.
///
/// Each Hex entry lists its release's requirements, `[{:dep, "requirement", [hex: :dep, …]}, …]`.
pub(crate) fn lock_edges(content: &str) -> Vec<LockEdge> {
    let mut edges = Vec::new();
    for line in content.lines() {
        let Some((requirer, elements)) = entry(line) else {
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
            if let (Some(name), Some(requirement)) = (name.strip_prefix(':'), unquote(requirement))
            {
                edges.push(LockEdge {
                    requirer: requirer.to_owned(),
                    requirer_version: requirer_version.to_owned(),
                    dependency: name.to_owned(),
                    requirement: requirement.to_owned(),
                });
            }
        }
    }
    edges
}

/// One dependency `mix.exs` declares.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Declared {
    /// The requirement, when the declaration spells it as a string literal.
    pub requirement: Option<String>,
    /// The declaration sets `override: true`, so Hex ignores every other requirement on the app.
    pub overrides: bool,
    /// The declaration names a path, Git or sibling-app source rather than Hex.
    pub local: bool,
}

/// Whether the root `manifest` makes its project an umbrella, which names its `apps_path`.
pub(crate) fn is_umbrella(manifest: &str) -> bool {
    without_comments(manifest).contains("apps_path:")
}

/// The dependencies one `mix.exs` declares, as far as its text shows them.
#[derive(Debug, Default)]
pub(crate) struct ManifestDeps {
    /// What the manifest says of each app it names.
    pub apps: HashMap<String, Declared>,
    /// `apps` holds every dependency the manifest declares, so any other app is a transitive one.
    pub complete: bool,
}

/// The dependencies `mix.exs` declares in its `deps` function.
///
/// Only a function that returns one literal list is read, since anything else, such as a list
/// chosen by `Mix.env()`, may return other declarations than the ones written first; an app
/// declared twice has no single requirement.
/// The list is complete when it holds nothing but declarations and the project takes its
/// dependencies from nowhere else.
pub(crate) fn manifest_deps(manifest: &str) -> ManifestDeps {
    let code = without_comments(manifest);
    let Some(list) = deps_body(&code).and_then(|body| whole_list(body.trim())) else {
        return ManifestDeps::default();
    };
    let mut deps = ManifestDeps {
        apps: HashMap::new(),
        complete: takes_deps_alone(&code),
    };
    for declaration in list.into_iter().filter(|element| !element.is_empty()) {
        // A declaration piped or passed through a function call may come out with another
        // requirement, so only a tuple and nothing else carries one.
        let parts = whole_tuple(declaration).unwrap_or_default();
        let Some(app) = parts.first().and_then(|name| name.strip_prefix(':')) else {
            deps.complete = false;
            continue;
        };
        let declared = Declared {
            requirement: parts
                .get(1)
                .and_then(|requirement| unquote(requirement))
                .map(str::to_owned),
            overrides: parts.contains(&"override: true"),
            local: is_local(&parts),
        };
        deps.apps
            .entry(app.to_owned())
            .and_modify(|seen| {
                seen.requirement = None;
                // An app is local only when no declaration of it names Hex.
                seen.local &= declared.local;
            })
            .or_insert(declared);
    }
    deps
}

/// Whether the project's `deps:` is what the `deps` function returns and nothing more.
fn takes_deps_alone(code: &str) -> bool {
    code.split_once("deps: deps").is_some_and(|(before, rest)| {
        let other_key = before.ends_with(|last: char| last.is_alphanumeric() || last == '_');
        let rest = rest.strip_prefix("()").unwrap_or(rest).trim_start();
        !other_key && rest.starts_with([',', ']'])
    })
}

/// Whether the elements of a dependency tuple name a path, Git or sibling-app source, in options
/// written bare or as a bracketed keyword list.
fn is_local(parts: &[&str]) -> bool {
    parts
        .iter()
        .skip(1)
        .flat_map(|part| list_elements(part).unwrap_or_else(|| vec![*part]))
        .any(|option| {
            ["path:", "git:", "github:", "in_umbrella:"]
                .iter()
                .any(|source| option.starts_with(source))
        })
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

/// Extracts the body of the `deps` function: the text between its head and its closing `end`.
/// Returns `None` if no such function is found.
fn deps_body(code: &str) -> Option<&str> {
    let (_, after) = [
        "def deps do",
        "defp deps do",
        "def deps() do",
        "defp deps() do",
    ]
    .iter()
    .find_map(|head| code.split_once(head))?;
    let end = after
        .find("\n  end")
        .or_else(|| after.find("\nend"))
        .unwrap_or(after.len());
    after.get(..end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::{formatdoc, indoc};

    const MIX_EXS: &str = indoc! {r#"
        defmodule Demo.MixProject do
          use Mix.Project
          def project do
            [app: :demo, deps: deps()]
          end
          defp deps do
            [
              {:jason, "~> 1.4"},
              {:plug, "~> 1.14"}
            ]
          end
        end
    "#};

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

    fn requirement(direct: &HashMap<String, Declared>, app: &str) -> Option<String> {
        direct
            .get(app)
            .and_then(|declared| declared.requirement.clone())
    }

    #[test]
    fn direct_reads_deps_function() {
        let deps = manifest_deps(MIX_EXS);
        assert!(deps.complete);
        let direct = deps.apps;
        assert_eq!(requirement(&direct, "jason").as_deref(), Some("~> 1.4"));
        assert_eq!(requirement(&direct, "plug").as_deref(), Some("~> 1.14"));
        assert!(!direct.contains_key("mime")); // only inside the lock as a transitive
    }

    /// A function returning one literal list gives each declaration's requirement and override:
    /// a commented-out tuple is none, a multiline one is read whole, a non-literal requirement
    /// is none, and an app declared twice has no single requirement.
    #[test]
    fn requirements_are_read_from_the_literal_list_alone() {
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
                  {:child, "~> 1.1", override: true},
                  {:twice, "~> 1.0"},
                  {:twice, "~> 2.0", only: :dev}
                ]
              end
            end
        "#};
        let direct = manifest_deps(manifest).apps;
        assert_eq!(requirement(&direct, "makeup").as_deref(), Some("~> 1.0"));
        assert_eq!(requirement(&direct, "jason").as_deref(), Some("1.4.1"));
        assert_eq!(requirement(&direct, "local"), None);
        assert_eq!(requirement(&direct, "twice"), None);
        assert!(direct["child"].overrides);
        assert!(!direct["makeup"].overrides);
        assert_eq!(direct.len(), 5);
    }

    /// The list is complete only when every dependency the project takes is a literal in it, and
    /// what a readable literal says is known either way.
    #[test]
    fn a_list_with_a_part_that_cannot_be_read_is_not_complete() {
        let complete = |project: &str, function: &str, list: &str| {
            let manifest = formatdoc! {"
                defmodule Demo.MixProject do
                  use Mix.Project
                  def project do
                    [app: :demo, {project}]
                  end
                  {function} do
                    {list}
                  end
                end
            "};
            let ManifestDeps { apps, complete } = manifest_deps(&manifest);
            (complete, requirement(&apps, "a"))
        };
        let one = r#"[{:a, "~> 1.0"}]"#;
        let read = Some("~> 1.0".to_owned());

        for (project, function, list, expected) in [
            ("deps: deps()", "defp deps()", one, (true, read.clone())),
            ("deps: deps", "def deps", "[]", (true, None)),
            // Another list beside the function's, another key's list, and an element that is no
            // literal
            (
                "deps: deps() ++ more()",
                "defp deps",
                one,
                (false, read.clone()),
            ),
            (
                "test_deps: deps(), deps: []",
                "defp deps",
                one,
                (false, read.clone()),
            ),
            (
                "deps: deps()",
                "defp deps",
                r#"[{:a, "~> 1.0"}, dep(:b)]"#,
                (false, read),
            ),
            // No single literal list, and no such function
            (
                "deps: deps()",
                "defp deps",
                r#"[{:a, "~> 1.0"}] ++ [{:b, "1.0.0"}]"#,
                (false, None),
            ),
            ("deps: []", "defp test_deps", one, (false, None)),
        ] {
            assert_eq!(
                complete(project, function, list),
                expected,
                "{project} {function} {list}"
            );
        }
    }

    /// Every edge of a Hex entry names its requirer, the version the lock holds of it, and the
    /// requirement as recorded.
    #[test]
    fn lock_edges_name_their_requirer() {
        let lock = indoc! {r#"
            %{
              "app": {:hex, :app, "1.0.0", "h1", [:mix], [{:protobuf, "== 6.33.5", [hex: :protobuf]}, {:makeup, "1.1.2", [hex: :makeup, repo: "hexpm", optional: false]}], "hexpm", "h2"},
              "leaf": {:hex, :leaf, "0.1.0", "g", [:mix], [], "hexpm", "j"},
            }
        "#};
        let edges = lock_edges(lock);
        assert_eq!(
            edges,
            [
                LockEdge {
                    requirer: "app".to_owned(),
                    requirer_version: "1.0.0".to_owned(),
                    dependency: "protobuf".to_owned(),
                    requirement: "== 6.33.5".to_owned(),
                },
                LockEdge {
                    requirer: "app".to_owned(),
                    requirer_version: "1.0.0".to_owned(),
                    dependency: "makeup".to_owned(),
                    requirement: "1.1.2".to_owned(),
                },
            ]
        );
    }
}
