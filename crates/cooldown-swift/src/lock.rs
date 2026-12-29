//! Parsing `Package.resolved` — `SwiftPM`'s pin file. It records the fully resolved dependency graph
//! as a list of pins, each a git `location` plus a resolved `state.version`. cooldown only reasons
//! about version-pinned, GitHub-hosted dependencies (the publish-time source); branch/revision pins
//! and non-GitHub remotes are skipped. Both the current (v2/v3, top-level `pins`) and legacy (v1,
//! nested `object.pins` with `repositoryURL`) shapes are handled.

use cooldown_core::{CoreError, Result};
use std::collections::HashSet;

#[derive(serde::Deserialize)]
struct Resolved {
    #[serde(default)]
    pins: Vec<Pin>,
    #[serde(default)]
    object: Option<LegacyObject>,
}

#[derive(serde::Deserialize)]
struct LegacyObject {
    #[serde(default)]
    pins: Vec<Pin>,
}

#[derive(serde::Deserialize)]
struct Pin {
    #[serde(default)]
    identity: Option<String>,
    #[serde(default)]
    location: Option<String>,
    #[serde(default, rename = "repositoryURL")]
    repository_url: Option<String>,
    #[serde(default)]
    state: Option<PinState>,
}

#[derive(serde::Deserialize)]
struct PinState {
    #[serde(default)]
    version: Option<String>,
}

/// A pin of a version of a package on GitHub.
#[derive(Debug, PartialEq, Eq)]
pub struct GithubPin {
    /// The name Swift knows the package by, which a mirror of the repository can change.
    pub identity: String,
    /// The repository, as `owner/repo`.
    pub repo: String,
    /// The pinned version.
    pub version: String,
}

/// Parses `Package.resolved` into the version pins of GitHub-hosted dependencies.
///
/// # Errors
///
/// Returns a [`CoreError`] if the file is not valid JSON.
pub fn parse_resolved(content: &str) -> Result<Vec<GithubPin>> {
    let pins = pins(content)?;
    let mut out = Vec::new();
    for pin in pins {
        let location = pin.location.or(pin.repository_url);
        let version = pin.state.and_then(|s| s.version);
        if let (Some(loc), Some(ver)) = (location, version)
            && let Some(repo) = github_repo(&loc)
        {
            // The legacy format leaves out the identity, which Swift takes from the URL.
            let identity = pin.identity.unwrap_or_else(|| {
                let name = repo.rsplit('/').next().unwrap_or(&repo);
                name.to_lowercase()
            });
            out.push(GithubPin {
                identity,
                repo,
                version: ver,
            });
        }
    }
    Ok(out)
}

/// Extracts `owner/repo` from a GitHub git URL (`https://github.com/apple/swift-log.git`,
/// `git@github.com:apple/swift-log.git`), or `None` for a non-GitHub remote.
/// Every pin of the pin file `content`, in either format.
fn pins(content: &str) -> Result<Vec<Pin>> {
    let doc: Resolved = serde_json::from_str(content)
        .map_err(|e| CoreError::Parse(format!("Package.resolved: {e}")))?;
    Ok(if doc.pins.is_empty() {
        doc.object.map(|o| o.pins).unwrap_or_default()
    } else {
        doc.pins
    })
}

/// The first pin of `content` that [`parse_resolved`] leaves out, such as a registry pin or a
/// branch or revision pin, which cooldown never evaluates, by its location.
///
/// # Errors
///
/// Returns [`CoreError::Parse`] when `content` is not a pin file.
pub fn unread_pin(content: &str) -> Result<Option<String>> {
    Ok(pins(content)?.into_iter().find_map(|pin| {
        let location = pin.location.or(pin.repository_url).unwrap_or_default();
        let versioned = pin.state.and_then(|state| state.version).is_some();
        (!versioned || github_repo(&location).is_none()).then(|| {
            if location.is_empty() {
                "a pin without a location".to_owned()
            } else {
                location
            }
        })
    }))
}

/// The `owner/repo` that `url` names on GitHub, if both are names GitHub allows, since they become
/// part of the requests to its API.
pub(crate) fn github_repo(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("http://github.com/"))
        .or_else(|| url.strip_prefix("git@github.com:"))?;
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let (owner, repo) = rest.split_once('/')?;
    let is_name = |name: &str| {
        let allowed = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
        !matches!(name, "" | "." | "..") && name.chars().all(allowed)
    };
    (is_name(owner) && is_name(repo)).then(|| format!("{owner}/{repo}"))
}

/// The `owner/repo` of each GitHub dependency declared *directly* in a `Package.swift` manifest (its
/// `.package(url: "…")` entries), used to mark which `Package.resolved` pins are direct — the lock
/// itself does not say. A best-effort source scan: every `url:` field's quoted value is run through
/// the same GitHub-URL parser as the lock, so only version-pinnable GitHub deps are returned.
#[must_use]
pub fn direct_repos(package_swift: &str) -> HashSet<String> {
    let mut repos = HashSet::new();
    for segment in package_swift.split("url:").skip(1) {
        let Some(start) = segment.find('"') else {
            continue;
        };
        let after = &segment[start + 1..];
        let Some(end) = after.find('"') else {
            continue;
        };
        if let Some(repo) = github_repo(&after[..end]) {
            // SwiftPM/GitHub identities are case-insensitive, and the manifest URL and the resolved
            // file's URL are independent — lower-case so `Apple/swift-log` matches `apple/swift-log`.
            repos.insert(repo.to_lowercase());
        }
    }
    repos
}

#[cfg(test)]
mod tests {

    /// A registry pin, a branch pin and a pin outside GitHub are left unread, a versioned GitHub
    /// pin is not.
    #[test]
    fn unread_pins_are_the_ones_cooldown_does_not_evaluate() {
        let pin = |location: &str, state: &str| {
            format!(
                r#"{{"pins":[{{"identity":"x","kind":"k","location":"{location}","state":{state}}}],"version":2}}"#
            )
        };
        let versioned = r#"{"revision":"abc","version":"1.0.0"}"#;
        let branch = r#"{"branch":"main","revision":"abc"}"#;
        assert_eq!(
            unread_pin(&pin("https://github.com/a/b", versioned)).unwrap(),
            None
        );
        assert_eq!(
            unread_pin(&pin("https://github.com/a/b", branch))
                .unwrap()
                .as_deref(),
            Some("https://github.com/a/b")
        );
        assert_eq!(
            unread_pin(&pin("https://gitlab.com/a/b", versioned))
                .unwrap()
                .as_deref(),
            Some("https://gitlab.com/a/b")
        );
        // Text that would change a request to GitHub's API is no repository name.
        for location in [
            "https://github.com/a/b?per_page=100#",
            "https://github.com/../user",
        ] {
            assert_eq!(
                unread_pin(&pin(location, versioned)).unwrap().as_deref(),
                Some(location)
            );
        }
        assert_eq!(
            unread_pin(&pin("", versioned)).unwrap().as_deref(),
            Some("a pin without a location")
        );
    }

    use super::*;
    use indoc::indoc;

    #[test]
    fn parses_v3_pins_and_skips_non_github() {
        let resolved = indoc! {r#"
            {
                "pins": [
                    {
                        "identity": "argument-parser-mirror",
                        "kind": "remoteSourceControl",
                        "location": "https://github.com/apple/swift-argument-parser.git",
                        "state": { "version": "1.2.0" }
                    },
                    {
                        "identity": "internal",
                        "kind": "remoteSourceControl",
                        "location": "https://gitlab.example.com/team/internal.git",
                        "state": { "version": "0.1.0" }
                    },
                    {
                        "identity": "branchpin",
                        "kind": "remoteSourceControl",
                        "location": "https://github.com/apple/swift-nio.git",
                        "state": { "branch": "main", "revision": "abc" }
                    }
                ],
                "version": 3
            }"#};
        assert_eq!(
            parse_resolved(resolved).unwrap(),
            vec![GithubPin {
                identity: "argument-parser-mirror".to_string(),
                repo: "apple/swift-argument-parser".to_string(),
                version: "1.2.0".to_string(),
            }]
        );
    }

    #[test]
    fn parses_legacy_v1_object() {
        let resolved = indoc! {r#"
            {
                "object": {
                    "pins": [
                        {
                            "package": "Alamofire",
                            "repositoryURL": "https://github.com/Alamofire/Alamofire.git",
                            "state": { "version": "5.6.0" }
                        }
                    ]
                },
                "version": 1
            }"#};
        assert_eq!(
            parse_resolved(resolved).unwrap(),
            vec![GithubPin {
                identity: "alamofire".to_string(),
                repo: "Alamofire/Alamofire".to_string(),
                version: "5.6.0".to_string(),
            }]
        );
    }

    #[test]
    fn direct_repos_extracts_declared_github_packages() {
        let manifest = indoc! {r#"
            // swift-tools-version:5.9
            let package = Package(
                name: "App",
                dependencies: [
                    .package(url: "https://github.com/Apple/Swift-Log.git", from: "1.0.0"),
                    .package(url: "https://github.com/apple/swift-nio", .upToNextMajor(from: "2.0.0")),
                    .package(path: "../Local"),
                    .package(url: "https://example.com/private/repo.git", from: "1.0.0"),
                ]
            )
        "#};
        let repos = direct_repos(manifest);
        // Lower-cased so a mixed-case manifest URL still matches the resolved file's identity.
        assert!(repos.contains("apple/swift-log"));
        assert!(repos.contains("apple/swift-nio"));
        // A local path dep (no `url:`) and a non-GitHub remote are not direct GitHub deps.
        assert_eq!(repos.len(), 2);
    }
}
