//! The parts of a `go.mod` that the Go adapter reads: the module's path, the `go` directive, every
//! `require` with its `// indirect` marker, and every `exclude` and `replace` rule.
//!
//! The facts come from `go mod edit -json`, Go's own parse of the file, rather than from reading the
//! text here.
//! `go.mod` tokens may be Go string literals with any `strconv.Unquote` escape, replacement
//! directories may contain spaces inside quotes, and the indirect marker has field-level rules, so
//! only Go's parser classifies every directive the way the resolver does.

use crate::semver;
use camino::Utf8Path;
use cooldown_core::CoreError;
use serde::Deserialize;
use std::collections::HashMap;

/// One `require` directive of a `go.mod`.
pub(crate) struct Require {
    /// The required version.
    pub(crate) version: String,
    /// Whether the directive carries Go's `// indirect` marker.
    pub(crate) indirect: bool,
}

/// The directives that determine the graph and the versions Go lists.
#[derive(Default)]
pub(crate) struct GoModFacts {
    /// The path of the module itself.
    pub(crate) path: String,
    /// The `go` directive's version, or `None` when the file has none.
    go_version: Option<String>,
    pub(crate) requires: HashMap<String, Require>,
    pub(crate) excludes: Vec<ModuleVersion>,
    pub(crate) replaces: Vec<ReplaceJson>,
}

impl GoModFacts {
    /// Whether the module's `go.mod` requires every module that provides a package to its build.
    ///
    /// From `go 1.17` on, the module graph is pruned, and `go.mod` then lists every module providing
    /// a package that a package or test of the main module imports, directly or transitively.
    /// Below that, or without a `go` directive, which Go reads as `go 1.16`, a transitively imported
    /// module may be required only by the module that imports it.
    pub(crate) fn requires_every_build_module(&self) -> bool {
        self.go_version
            .as_deref()
            .is_some_and(|version| language_at_least(version, 17))
    }

    /// The replacement that serves `path` at `version`, as Go selects it: a rule for exactly that
    /// version, else a rule for every version, else none.
    pub(crate) fn effective_replacement(
        &self,
        path: &str,
        version: &str,
    ) -> Option<&ModuleVersion> {
        let rule_for = |wanted: Option<&str>| {
            self.replaces
                .iter()
                .find(|rule| rule.old.path == path && rule.old.version.as_deref() == wanted)
        };
        rule_for(Some(version))
            .or_else(|| rule_for(None))
            .map(|rule| &rule.new)
    }

    /// The directories that `replace` rules name.
    pub(crate) fn replacement_directories(&self) -> impl Iterator<Item = &Utf8Path> {
        self.replaces.iter().filter_map(|rule| rule.new.directory())
    }

    /// Whether the same `replace` rule target serves `path` at both versions, so changing the
    /// required version between them leaves the module's source where it was.
    /// Without a replacement the required version itself selects the source, so this is `false`.
    pub(crate) fn same_replacement(&self, path: &str, from: &str, to: &str) -> bool {
        self.effective_replacement(path, from)
            .is_some_and(|replacement| self.effective_replacement(path, to) == Some(replacement))
    }
}

/// The JSON `go mod edit -json` prints, reduced to the fields read here.
/// Go prints `null` for a section the file does not have.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct GoModJson {
    #[serde(default)]
    module: Option<ModuleVersion>,
    #[serde(default)]
    go: Option<String>,
    #[serde(default)]
    require: Option<Vec<RequireJson>>,
    #[serde(default)]
    replace: Option<Vec<ReplaceJson>>,
    exclude: Option<Vec<ModuleVersion>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RequireJson {
    path: String,
    version: String,
    #[serde(default)]
    indirect: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ReplaceJson {
    pub(crate) old: ModuleVersion,
    pub(crate) new: ModuleVersion,
}

/// A module path with an optional version, as `go mod edit -json` prints both sides of a `replace`.
/// A replacement directory has no version.
#[derive(Deserialize, serde::Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ModuleVersion {
    pub(crate) path: String,
    #[serde(default)]
    pub(crate) version: Option<String>,
}

impl ModuleVersion {
    /// The replacement directory, or `None` for a module.
    pub(crate) fn directory(&self) -> Option<&Utf8Path> {
        let directory = self.version.is_none();
        directory.then(|| Utf8Path::new(&self.path))
    }
}

/// Reads the facts from the output of `go mod edit -json`.
///
/// # Errors
///
/// Returns [`CoreError::LockUnreadable`] if `json` is not the shape `go mod edit -json` prints.
pub(crate) fn from_json(json: &str) -> Result<GoModFacts, CoreError> {
    let parsed: GoModJson = serde_json::from_str(json)
        .map_err(|err| CoreError::LockUnreadable(format!("go mod edit -json output: {err}")))?;
    let requires = parsed
        .require
        .unwrap_or_default()
        .into_iter()
        .map(|require| {
            (
                require.path,
                Require {
                    version: require.version,
                    indirect: require.indirect,
                },
            )
        })
        .collect();
    Ok(GoModFacts {
        path: parsed.module.map(|module| module.path).unwrap_or_default(),
        go_version: parsed.go,
        requires,
        replaces: parsed.replace.unwrap_or_default(),
        excludes: parsed.exclude.unwrap_or_default(),
    })
}

/// The path the `module` directive of the `go.mod` text `content` declares.
///
/// The result only ever excludes a version, so the reading is deliberately narrow: it returns a
/// path only for exactly one `module` line holding one bare or double-quoted path, optionally
/// followed by a `//` comment, and `None` for anything else, which keeps the version.
pub(crate) fn declared_module_path(content: &str) -> Option<&str> {
    let mut declared = None;
    let mut in_block = false;
    for line in content.lines() {
        let line = line.split_once("//").map_or(line, |(code, _)| code).trim();
        // A `require (` block can hold a line that starts with `module`, so blocks are skipped.
        if in_block {
            in_block = line != ")";
            continue;
        }
        if line.ends_with('(') && !line.starts_with("module") {
            in_block = true;
            continue;
        }
        let Some(argument) = line.strip_prefix("module") else {
            continue;
        };
        if !argument.starts_with([' ', '\t']) {
            continue;
        }
        if declared.is_some() {
            return None;
        }
        let argument = argument.trim();
        let path = match argument.strip_prefix('"') {
            Some(quoted) => quoted.strip_suffix('"')?,
            None => argument,
        };
        let plain = !path.is_empty()
            && !path.contains(|c: char| c.is_whitespace() || r#""`()\"#.contains(c));
        if !plain {
            return None;
        }
        declared = Some(path);
    }
    declared
}

/// The versions from `low` to `high`, which a module's author withdrew.
pub(crate) struct Retraction {
    low: String,
    high: String,
}

impl Retraction {
    pub(crate) fn covers(&self, version: &str) -> bool {
        semver::compare(version, &self.low).is_ge() && semver::compare(version, &self.high).is_le()
    }
}

/// The `retract` directives of the `go.mod` text `content`, read as leniently as Go reads those of a
/// dependency.
pub(crate) fn retractions(content: &str) -> Vec<Retraction> {
    let mut retractions = Vec::new();
    let mut in_block = false;
    for line in content.lines() {
        let line = line.split_once("//").map_or(line, |(code, _)| code).trim();
        let argument = if in_block {
            line
        } else if let Some(argument) = line.strip_prefix("retract")
            && argument.starts_with([' ', '\t', '(', '['])
        {
            argument.trim()
        } else {
            continue;
        };
        match argument {
            "(" => in_block = true,
            ")" => in_block = false,
            _ => {
                let mut versions = argument
                    .split([' ', '\t', '[', ',', ']'])
                    .map(|version| version.trim_matches(['"', '`']))
                    .filter(|version| !version.is_empty());
                let low = versions.next();
                let high = if argument.starts_with('[') {
                    versions.next()
                } else {
                    low
                };
                if let (Some(low), Some(high)) = (low, high)
                    && semver::is_valid(low)
                    && semver::is_valid(high)
                {
                    retractions.push(Retraction {
                        low: low.to_owned(),
                        high: high.to_owned(),
                    });
                }
            }
        }
    }
    retractions
}

/// Whether the Go language version `version` (`1.21`, `1.21.3`, `1.21rc1`) is at least `1.<minor>`.
/// A version that does not parse is treated as older.
fn language_at_least(version: &str, minor: u32) -> bool {
    let mut parts = version.split('.');
    let major = parts.next().and_then(|major| major.parse::<u32>().ok());
    let release = parts.next().and_then(|release| {
        let digits = release
            .find(|c: char| !c.is_ascii_digit())
            .map_or(release, |end| release.get(..end).unwrap_or_default());
        digits.parse::<u32>().ok()
    });
    match (major, release) {
        (Some(major), _) if major > 1 => true,
        (Some(1), Some(release)) => release >= minor,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::{formatdoc, indoc};

    #[test]
    fn retractions_are_read_in_every_form() {
        let retractions = retractions(indoc! {r#"
            module example.com/fern // retract v0.1.0
            require (
                retract.example/moss v1.0.0
            )
            retract v1.1.0 // broken
            retract [v1.3.0, v1.4.9]
            retract [latest, v1.2.0]
            retract (
                // lost data
                "v1.6.0"
                [ v1.8.0 , "v1.8.5" ]
            )
            exclude example.com/moss v2.0.0
        "#});
        let retracted = [
            "v0.1.0", "v1.0.0", "v1.1.0", "v1.2.0", "v1.3.0", "v1.4.5", "v1.4.9", "v1.5.0",
            "v1.6.0", "v1.7.0", "v1.8.0", "v1.8.5", "v1.8.6", "v2.0.0",
        ]
        .into_iter()
        .filter(|version| retractions.iter().any(|range| range.covers(version)));
        assert_eq!(
            retracted.collect::<Vec<_>>(),
            [
                "v1.1.0", "v1.3.0", "v1.4.5", "v1.4.9", "v1.6.0", "v1.8.0", "v1.8.5"
            ]
        );
    }

    const PINNED: &str = "v0.0.0-20240101000000-aaaaaaaaaaaa";
    const OTHER_COMMIT: &str = "v0.0.0-20250101000000-bbbbbbbbbbbb";

    #[test]
    fn from_json_reads_requires_with_their_indirect_marker() -> color_eyre::eyre::Result<()> {
        // `Indirect` is omitted for a direct requirement, as `go mod edit -json` prints it.
        let facts = from_json(indoc::indoc! {r#"
            {
                "Module": {"Path": "example.com/demo"},
                "Go": "1.24",
                "Require": [
                    {"Path": "example.com/direct", "Version": "v1.4.0"},
                    {"Path": "example.com/transitive", "Version": "v0.9.1", "Indirect": true}
                ],
                "Exclude": null,
                "Replace": null,
                "Retract": null
            }
        "#})?;
        let direct = facts.requires.get("example.com/direct");
        assert_eq!(
            direct.map(|require| require.version.as_str()),
            Some("v1.4.0")
        );
        assert_eq!(direct.map(|require| require.indirect), Some(false));
        assert_eq!(
            facts
                .requires
                .get("example.com/transitive")
                .map(|require| require.indirect),
            Some(true)
        );
        Ok(())
    }

    #[test]
    fn a_version_qualified_replacement_wins_over_an_unversioned_one() -> color_eyre::eyre::Result<()>
    {
        let facts = from_json(&formatdoc! {r#"
            {{
                "Require": [{{"Path": "example.com/both", "Version": "{PINNED}"}}],
                "Replace": [
                    {{"Old": {{"Path": "example.com/both"}}, "New": {{"Path": "../default"}}}},
                    {{"Old": {{"Path": "example.com/both", "Version": "{PINNED}"}},
                      "New": {{"Path": "../pinned fork"}}}},
                    {{"Old": {{"Path": "example.com/local"}}, "New": {{"Path": "../local"}}}}
                ]
            }}
        "#})?;
        // Moving off the exactly replaced version switches the source to the unversioned rule.
        assert!(!facts.same_replacement("example.com/both", PINNED, OTHER_COMMIT));
        // An unversioned rule alone serves every version.
        assert!(facts.same_replacement("example.com/local", PINNED, OTHER_COMMIT));
        // Without a rule the required version selects the source.
        assert!(!facts.same_replacement("example.com/none", PINNED, OTHER_COMMIT));
        Ok(())
    }

    #[test]
    fn a_pruned_go_directive_requires_every_build_module() -> color_eyre::eyre::Result<()> {
        let requires_all = |go: &str| -> color_eyre::eyre::Result<bool> {
            Ok(from_json(&format!(r#"{{"Go": {go}}}"#))?.requires_every_build_module())
        };
        // Graph pruning starts at `go 1.17`, whatever the patch or prerelease suffix.
        assert!(requires_all(r#""1.17""#)?);
        assert!(requires_all(r#""1.21.3""#)?);
        assert!(requires_all(r#""1.27rc1""#)?);
        // An older or missing directive, or one that does not parse, keeps the unpruned layout.
        assert!(!requires_all(r#""1.16""#)?);
        assert!(!requires_all("null")?);
        assert!(!requires_all(r#""go1.21""#)?);
        Ok(())
    }

    #[test]
    fn the_module_directive_names_the_declared_path() {
        // Comments, other directives and a quoted path all read the same declaration.
        let declared = declared_module_path(indoc::indoc! {r#"
            // Deprecated: use cel.dev/expr instead.
            module "cel.dev/cel-go" // moved

            go 1.22
            require example.com/modulefoo v1.0.0
        "#});
        assert_eq!(declared, Some("cel.dev/cel-go"));
        assert_eq!(
            declared_module_path(indoc! {"
                go 1.21
                module\texample.com/m/v2
            "}),
            Some("example.com/m/v2")
        );
    }

    #[test]
    fn an_unusual_module_directive_declares_nothing() {
        // Anything but one plain path keeps the version, so the apply has the last word on it.
        for content in [
            "",
            "go 1.21\n",
            indoc! {"
                module (
                \texample.com/m
                )
            "},
            "module \"example.com/\\u006d\"\n",
            "module example.com/a example.com/b\n",
            indoc! {"
                module example.com/a
                module example.com/b
            "},
            indoc! {"
                require (
                \tmodule v1.0.0
                )
            "},
        ] {
            assert_eq!(declared_module_path(content), None, "{content:?}");
        }
    }

    #[test]
    fn output_that_is_not_go_mod_json_is_unreadable() {
        assert!(matches!(
            from_json("go: errors parsing go.mod"),
            Err(CoreError::LockUnreadable(_))
        ));
    }
}
