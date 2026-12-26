//! Parsing `Gemfile.lock`. Bundler's lock is an indented, section-based text format: the `GEM`
//! section's `specs:` block lists every resolved gem as `    name (version)` (with its own
//! dependencies indented further), and the top-level `DEPENDENCIES` section names the gems the
//! `Gemfile` declares directly, each with its requirement.

use std::collections::{HashMap, HashSet};

/// A gem and the exact version a `Gemfile.lock` `specs:` line resolves it to.
#[derive(Debug, PartialEq)]
pub struct ResolvedPin {
    /// The gem name.
    pub name: String,
    /// The resolved version, with any platform suffix dropped.
    pub version: String,
    /// The remotes of the gem's section.
    pub remotes: Vec<String>,
}

impl ResolvedPin {
    /// Whether the gem's section is served by the public rubygems.org remote — the registry
    /// behind OSV's `RubyGems` ecosystem.
    ///
    /// It is not for a private/alternate `GEM` remote and for `GIT`/`PATH` sections, whose gems
    /// merely share a name with the public one.
    /// A section provably serves from rubygems.org only when every one of its remotes is it: the
    /// lock does not say which remote served which gem.
    #[must_use]
    pub fn is_rubygems(&self) -> bool {
        !self.remotes.is_empty() && self.remotes.iter().all(|remote| is_rubygems_remote(remote))
    }
}

/// Returns the [`ResolvedPin`] of every gem in a `specs:` block, once for all the platforms that
/// lock it at the same version.
///
/// Nested lines (a gem's own dependencies, indented past four spaces) are skipped, as are non-spec
/// lines.
#[must_use]
pub fn parse_resolved(content: &str) -> Vec<ResolvedPin> {
    let mut out = Vec::new();
    let mut in_specs = false;
    // The `remote:` lines of the current top-level section, seen before its `specs:` block.
    let mut remotes: Vec<String> = Vec::new();
    for line in content.lines() {
        if line.starts_with("  specs:") {
            in_specs = true;
            continue;
        }
        // Any non-indented, non-blank line starts a new top-level section, ending the specs block.
        if !line.starts_with(' ') && !line.trim().is_empty() {
            in_specs = false;
            remotes.clear();
        }
        if let Some(remote) = line.strip_prefix("  remote: ") {
            remotes.push(remote.trim().to_string());
        }
        if !in_specs {
            continue;
        }
        if let Some(rest) = line.strip_prefix("    ") {
            if rest.starts_with(' ') {
                continue; // a gem's own dependency, indented further
            }
            if let Some(spec) = parse_spec(rest) {
                let remotes = remotes.clone();
                let pin = ResolvedPin { remotes, ..spec };
                if !out.contains(&pin) {
                    out.push(pin);
                }
            }
        }
    }
    out
}

/// Whether `remote` is the public rubygems.org registry.
fn is_rubygems_remote(remote: &str) -> bool {
    remote
        .trim_end_matches('/')
        .eq_ignore_ascii_case("https://rubygems.org")
}

/// Parses a single `name (version)` spec line, dropping any platform suffix on the version
/// (`1.2.3-x86_64-linux` → `1.2.3`).
fn parse_spec(line: &str) -> Option<ResolvedPin> {
    let line = line.trim_end();
    let open = line.find(" (")?;
    let name = &line[..open];
    let version = line.get(open + 2..)?.strip_suffix(')')?;
    // A native-extension gem records `version-platform`; cooldown reasons about the version alone.
    let version = version.split('-').next().unwrap_or(version);
    Some(ResolvedPin {
        name: name.to_string(),
        version: version.to_string(),
        // Provenance is a section-level fact the caller stamps; a lone spec line proves nothing.
        remotes: Vec::new(),
    })
}

/// The graph ceiling for each gem some *requirer* pins exactly in the `specs:` block: a nested
/// `dependency (= X)` line caps that gem at `X` — the upgrade-direction mirror of a floor. Bundler
/// resolves one version per gem, so a name-keyed map suffices. Only a lone `= X` names a ceiling;
/// ranges (`~> 1.4`, `>= 1`, `< 2`) and compound requirements impose none and are skipped. Direct
/// `Gemfile` pins live in the `DEPENDENCIES` section, not here, and [`parse_direct`] reads them.
#[must_use]
pub fn graph_ceilings(content: &str) -> HashMap<String, String> {
    let mut ceilings = HashMap::new();
    let mut in_specs = false;
    for line in content.lines() {
        if line.starts_with("  specs:") {
            in_specs = true;
            continue;
        }
        if !line.starts_with(' ') && !line.trim().is_empty() {
            in_specs = false;
        }
        if !in_specs {
            continue;
        }
        // A gem's own dependency edge is indented past the 4-space spec indent: `      dep (= X)`.
        let Some(rest) = line.strip_prefix("    ") else {
            continue;
        };
        if !rest.starts_with(' ') {
            continue; // the spec line itself (the requirer), not one of its dependency edges
        }
        if let Some(pin) = exact_dep_pin(rest.trim()) {
            ceilings.insert(pin.name.to_string(), pin.version.to_string());
        }
    }
    ceilings
}

/// An exactly pinned (`= X`) gem dependency edge, borrowing from its lock line.
#[derive(Debug, PartialEq)]
struct ExactDepPin<'a> {
    /// The dependency's gem name.
    name: &'a str,
    /// The version the requirer pins the gem to.
    version: &'a str,
}

/// The [`ExactDepPin`] of a gem dependency edge that pins exactly — `foo (= 1.2.3)` — or `None` for
/// an unconstrained edge (`foo`), a range (`foo (~> 1.4)`, `foo (>= 1, < 2)`), or a malformed line.
fn exact_dep_pin(line: &str) -> Option<ExactDepPin<'_>> {
    let open = line.find(" (")?;
    let name = &line[..open];
    let requirement = line.get(open + 2..)?.strip_suffix(')')?;
    if requirement.contains(',') {
        return None; // a compound requirement (`>= 1, < 2`) is not an exact pin
    }
    let version = requirement.trim().strip_prefix('=')?.trim();
    (!version.is_empty()).then_some(ExactDepPin { name, version })
}

/// A gem the `Gemfile` declares directly, as the lock's `DEPENDENCIES` section records it.
#[derive(Debug, PartialEq)]
pub struct DirectGem {
    /// The `Gemfile` requirement, verbatim from the lock (`~> 1.8.0`, `>= 1.0, < 2`), or `>= 0`
    /// for a bare row, which declares none.
    pub requirement: String,
    /// Whether an `OVERRIDES` version override replaces the requirement when Bundler resolves, so
    /// the recorded requirement does not bind the resolution.
    pub overridden: bool,
}

/// Returns the gems declared directly in the `Gemfile`, keyed by name, read from the lock's
/// `DEPENDENCIES` section.
///
/// A trailing `!` (a gem pinned to a git/path source) is stripped.
/// Bundler 4.1 and later records each `Gemfile` `override` in an `OVERRIDES` section; a
/// `"name", version: …` line marks that gem [`overridden`](DirectGem::overridden).
/// Every other line marks nothing: an `:all` override cannot name `version:` (Bundler's DSL
/// refuses it), and a `with: …, in: …` line rewrites another gem's dependencies, not a `Gemfile`
/// requirement.
#[must_use]
pub fn parse_direct(content: &str) -> HashMap<String, DirectGem> {
    let mut direct = HashMap::new();
    let mut overridden = HashSet::new();
    let mut section = "";
    for line in content.lines() {
        if !line.starts_with(' ') && !line.trim().is_empty() {
            section = line;
            continue;
        }
        let Some(row) = line.strip_prefix("  ").filter(|row| !row.starts_with(' ')) else {
            continue;
        };
        let row = row.trim_end();
        match section {
            "DEPENDENCIES" => {
                let row = row.strip_suffix('!').unwrap_or(row);
                let (name, requirement) = match row.split_once(" (") {
                    Some((name, rest)) => (name, rest.strip_suffix(')').unwrap_or(rest)),
                    None => (row, ">= 0"),
                };
                if !name.is_empty() {
                    direct.insert(
                        name.to_string(),
                        DirectGem {
                            requirement: requirement.to_string(),
                            overridden: false,
                        },
                    );
                }
            }
            "OVERRIDES" => {
                let Some((target, fields)) = row.split_once(", ") else {
                    continue;
                };
                if !fields.starts_with("version: ") {
                    continue;
                }
                if let Some(name) = target
                    .strip_prefix('"')
                    .and_then(|name| name.strip_suffix('"'))
                {
                    overridden.insert(name.to_string());
                }
            }
            _ => {}
        }
    }
    for (name, gem) in &mut direct {
        gem.overridden = overridden.contains(name);
    }
    direct
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::indoc;

    const LOCK: &str = indoc! {"
        GEM
          remote: https://rubygems.org/
          specs:
            nokogiri (1.13.0)
              racc (~> 1.4)
            racc (1.6.0)
            rake (13.0.6)

        PLATFORMS
          ruby

        DEPENDENCIES
          nokogiri
          rake (~> 13.0)

        BUNDLED WITH
           2.3.0
    "};

    fn pin(name: &str, version: &str) -> ResolvedPin {
        ResolvedPin {
            name: name.to_string(),
            version: version.to_string(),
            remotes: vec!["https://rubygems.org/".to_string()],
        }
    }

    #[test]
    fn resolved_skips_nested_deps() {
        let mut got = parse_resolved(LOCK);
        got.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(
            got,
            vec![
                pin("nokogiri", "1.13.0"),
                pin("racc", "1.6.0"),
                pin("rake", "13.0.6"),
            ]
        );
    }

    /// A gem with native code is locked once per platform and is still one gem, while a platform
    /// locked at another version is a release of its own.
    #[test]
    fn a_gem_is_listed_once_for_all_its_platforms() {
        let lock = indoc! {"
            GEM
              remote: https://rubygems.org/
              specs:
                nokogiri (1.15.0-x86-mswin32)
                nokogiri (1.16.0)
                  racc (~> 1.4)
                nokogiri (1.16.0-aarch64-linux)
                  racc (~> 1.4)
                nokogiri (1.16.0-x86_64-darwin)
                  racc (~> 1.4)
                racc (1.7.3)
        "};
        assert_eq!(
            parse_resolved(lock),
            [
                pin("nokogiri", "1.15.0"),
                pin("nokogiri", "1.16.0"),
                pin("racc", "1.7.3"),
            ]
        );
    }

    fn declared(requirement: &str) -> DirectGem {
        DirectGem {
            requirement: requirement.to_string(),
            overridden: false,
        }
    }

    #[test]
    fn direct_reads_dependencies_section() {
        let direct = parse_direct(LOCK);
        assert_eq!(direct.get("nokogiri"), Some(&declared(">= 0")));
        assert_eq!(direct.get("rake"), Some(&declared("~> 13.0")));
        assert!(!direct.contains_key("racc")); // transitive only
    }

    /// Each row keeps its requirement verbatim, without the `!` source marker.
    #[test]
    fn direct_reads_each_requirement() {
        let lock = indoc! {"
            DEPENDENCIES
              exact (= 1.2.3)
              ranged (>= 1.0, < 2)
              sourced (~> 7.1)!
              bare!

            BUNDLED WITH
               4.1.1
        "};
        let direct = parse_direct(lock);
        assert_eq!(direct.get("exact"), Some(&declared("= 1.2.3")));
        assert_eq!(direct.get("ranged"), Some(&declared(">= 1.0, < 2")));
        assert_eq!(direct.get("sourced"), Some(&declared("~> 7.1")));
        assert_eq!(direct.get("bare"), Some(&declared(">= 0")));
        assert_eq!(direct.len(), 4);
    }

    /// A version override marks only the gem it names; neither a dependency rewrite
    /// (`with:`/`in:`) nor an `:all` override of another field marks any.
    #[test]
    fn direct_marks_gems_with_a_version_override() {
        let lock = indoc! {r#"
            DEPENDENCIES
              loose (~> 1.8.0)
              ignored (< 2)
              rewritten (~> 3.0)
              plain (~> 4.0)

            OVERRIDES
              "ignored", version: :ignore_upper
              "loose", version: nil
              "rewritten", with: "other", in: "parent", version: ">= 1, < 2"
              :all, required_ruby_version: :ignore_upper
        "#};
        let direct = parse_direct(lock);
        let overridden = |name: &str| direct.get(name).map(|gem| gem.overridden);
        assert_eq!(overridden("loose"), Some(true));
        assert_eq!(overridden("ignored"), Some(true));
        assert_eq!(overridden("rewritten"), Some(false));
        assert_eq!(overridden("plain"), Some(false));
    }

    #[test]
    fn graph_ceilings_records_only_exact_nested_pins() {
        // `rails` pins `actioncable (= 7.0.0)` exactly (a ceiling) and `rake (~> 13.0)` as a range;
        // `racc` pins `nokogiri (>= 1.13, < 2.0)` as a compound range — neither names a ceiling.
        let lock = indoc! {"
            GEM
              remote: https://rubygems.org/
              specs:
                rails (7.0.0)
                  actioncable (= 7.0.0)
                  rake (~> 13.0)
                actioncable (7.0.0)
                racc (1.6.0)
                  nokogiri (>= 1.13, < 2.0)

            DEPENDENCIES
              rails
        "};
        let ceilings = graph_ceilings(lock);
        assert_eq!(
            ceilings.get("actioncable").map(String::as_str),
            Some("7.0.0")
        );
        assert_eq!(ceilings.get("rake"), None); // range, not exact
        assert_eq!(ceilings.get("nokogiri"), None); // compound range
        assert_eq!(ceilings.len(), 1);
    }

    #[test]
    fn exact_dep_pin_recognises_only_a_lone_equals() {
        assert_eq!(
            exact_dep_pin("foo (= 1.2.3)"),
            Some(ExactDepPin {
                name: "foo",
                version: "1.2.3"
            })
        );
        assert_eq!(exact_dep_pin("foo (~> 1.4)"), None);
        assert_eq!(exact_dep_pin("foo (>= 1.0)"), None);
        assert_eq!(exact_dep_pin("foo (>= 1, < 2)"), None);
        assert_eq!(exact_dep_pin("foo"), None);
    }
}
