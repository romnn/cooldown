//! Parsing Gradle's dependency surfaces: `gradle.lockfile`, the fully resolved graph from
//! Gradle's dependency-locking feature, and `build.gradle`, which supplies the direct/transitive
//! split.
//!
//! Coordinates are normalised to `group:artifact`, which is how the Maven Central registry and the
//! cooldown [`PackageId`](cooldown_core::PackageId) name them.

use std::collections::{BTreeSet, HashSet};

/// A dependency coordinate and the exact version a build file resolves it to.
#[derive(Debug, PartialEq)]
pub struct ResolvedPin {
    /// The `group:artifact` coordinate as recorded in the file.
    pub name: String,
    /// The exact version the file pins the coordinate to.
    pub version: String,
    /// The configurations the lock pins the coordinate at this version in; another line may pin
    /// it at another version in others.
    pub configurations: Vec<String>,
}

/// Parses a `gradle.lockfile` into resolved [`ResolvedPin`]s.
/// Each non-comment line is `group:artifact:version=configurations`; the trailing `empty=` line and
/// `#` comments are skipped.
#[must_use]
pub fn parse_gradle_lock(content: &str) -> Vec<ResolvedPin> {
    let mut out = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("empty=") {
            continue;
        }
        let (coord, configurations) = line.split_once('=').unwrap_or((line, ""));
        // coord == group:artifact:version — split the version off the right.
        if let Some((ga, version)) = coord.rsplit_once(':')
            && ga.contains(':')
            && !version.is_empty()
        {
            out.push(ResolvedPin {
                name: ga.to_string(),
                version: version.to_string(),
                configurations: names(configurations).map(str::to_owned).collect(),
            });
        }
    }
    out
}

/// Every configuration a `gradle.lockfile` locks, those its `empty=` line lists as locking
/// nothing included.
pub(crate) fn locked_configurations(content: &str) -> BTreeSet<String> {
    content
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .flat_map(|(_, configurations)| names(configurations))
        .map(str::to_owned)
        .collect()
}

/// The configuration names of a lock line's comma-separated list.
fn names(configurations: &str) -> impl Iterator<Item = &str> {
    configurations.split(',').filter(|name| !name.is_empty())
}

/// Returns the `group:artifact` coordinates declared directly in a `build.gradle(.kts)`: the
/// dependency-string literals (`'group:artifact:version'`) found in the build script.
#[must_use]
pub fn parse_gradle_direct(content: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    for literal in quoted_literals(content) {
        let mut parts = literal.splitn(3, ':');
        if let (Some(group), Some(artifact)) = (parts.next(), parts.next())
            && !group.is_empty()
            && !artifact.is_empty()
        {
            out.insert(format!("{group}:{artifact}"));
        }
    }
    out
}

/// Yields the contents of every single- or double-quoted string literal in `src`.
fn quoted_literals(src: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0;
    while let Some(&q) = bytes.get(i) {
        if (q == b'\'' || q == b'"')
            && let Some(rel) = src.get(i + 1..).and_then(|s| s.find(q as char))
        {
            if let Some(inner) = src.get(i + 1..i + 1 + rel) {
                out.push(inner);
            }
            i += rel + 2;
            continue;
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::indoc;

    fn pin(name: &str, version: &str) -> ResolvedPin {
        ResolvedPin {
            name: name.to_string(),
            version: version.to_string(),
            configurations: vec!["compileClasspath".to_string()],
        }
    }

    #[test]
    fn gradle_lock_and_direct() {
        let lock = indoc! {"
            # This is a Gradle generated file...
            com.google.code.gson:gson:2.8.0=compileClasspath
            org.slf4j:slf4j-api:1.7.30=compileClasspath
            empty=
        "};
        let mut got = parse_gradle_lock(lock);
        got.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(
            got,
            vec![
                pin("com.google.code.gson:gson", "2.8.0"),
                pin("org.slf4j:slf4j-api", "1.7.30"),
            ]
        );

        let build = indoc! {"
            dependencies {
              implementation 'com.google.code.gson:gson:2.8.0'
            }"};
        let direct = parse_gradle_direct(build);
        assert!(direct.contains("com.google.code.gson:gson"));
        assert!(!direct.contains("org.slf4j:slf4j-api"));
    }
}
