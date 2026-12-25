//! Parsing `gradle.lockfile`, the fully resolved graph from Gradle's dependency-locking feature.
//!
//! Coordinates are normalised to `group:artifact`, which is how the Maven Central registry and the
//! cooldown [`PackageId`](cooldown_core::PackageId) name them.

use std::collections::BTreeSet;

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
    fn a_lock_line_names_a_module_and_its_version() {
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
    }
}
