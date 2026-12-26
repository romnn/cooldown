//! Which releases of a crate Cargo passes over for the workspace's `rust-version`.
//!
//! With resolver 3, or `resolver.incompatible-rust-versions = "fallback"`, Cargo prefers the
//! release that supports the most of the `rust-version`s the workspace members declare, and only
//! then the newest one.
//! A precise pin skips that choice, so cooldown makes it when it picks a target.

use crate::cargocmd::{ResolvedGraph, RustVersion, parse_rust_version};
use crate::publish_age::{CargoEnvironment, ResolverSettings};
use cooldown_core::{Project, Release, Result, Version};
use cooldown_toml_util::read_toml_file;

/// The `rust-version`s Cargo heeds when it resolves `project`, one per member that declares one.
///
/// Empty when its resolver ignores them.
/// Cargo heeds the installed `rustc` where no member declares a `rust-version`; cooldown goes only
/// by what the project declares, so its plan does not depend on the machine.
pub(crate) fn heeded(
    project: &Project,
    graph: &ResolvedGraph,
    env: &CargoEnvironment,
) -> Result<Vec<RustVersion>> {
    let settings = ResolverSettings::discover(&project.root, env)?;
    let prefers_supported = match settings.prefers_supported_rust()? {
        Some(configured) => configured,
        None => {
            read_toml_file::<toml::Value>(&graph.workspace_root.join("Cargo.toml"), "Cargo.toml")?
                .is_some_and(|manifest| uses_resolver_3(&manifest))
        }
    };
    Ok(if prefers_supported {
        graph.member_rust_versions.clone()
    } else {
        Vec::new()
    })
}

/// Whether the workspace of the root `manifest` resolves with version 3 of Cargo's resolver: the
/// version it names, or the default of its root package's edition.
///
/// A virtual workspace has no edition, so it uses version 1 unless it names another.
fn uses_resolver_3(manifest: &toml::Value) -> bool {
    let workspace = manifest.get("workspace");
    let package = manifest.get("package");
    let named = [workspace, package]
        .into_iter()
        .flatten()
        .find_map(|table| table.get("resolver"));
    if let Some(resolver) = named {
        return resolver.as_str() == Some("3");
    }
    let edition = package
        .and_then(|package| package.get("edition"))
        .and_then(|edition| {
            // `edition.workspace = true`
            if edition.is_table() {
                workspace?.get("package")?.get("edition")
            } else {
                Some(edition)
            }
        })
        .and_then(toml::Value::as_str);
    !matches!(edition, None | Some("2015" | "2018" | "2021"))
}

/// Clears [`Release::needs_rust`] on every release of a crate locked at `current`, except those
/// that support fewer of the `heeded` Rust versions than the locked release does.
///
/// A crate already locked past the project's Rust version may keep moving, since holding it where it
/// is wins no support back.
pub(crate) fn keep_unsupported(
    heeded: &[RustVersion],
    current: &Version,
    releases: &mut [Release],
) {
    let supported = |release: &Release| {
        release
            .needs_rust
            .as_deref()
            .and_then(parse_rust_version)
            .map_or(heeded.len(), |needed| {
                heeded.iter().filter(|version| needed <= **version).count()
            })
    };
    let locked = releases
        .iter()
        .find(|release| release.version == *current)
        .map_or(0, supported);
    for release in releases {
        if supported(release) >= locked {
            release.needs_rust = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{heeded, keep_unsupported, uses_resolver_3};
    use crate::cargocmd::{Cargo, RustVersion};
    use crate::publish_age::CargoEnvironment;
    use crate::tool::build_releases;
    use camino::Utf8Path;
    use color_eyre::eyre;
    use cooldown_core::{Project, RawRelease, Version};
    use indoc::indoc;

    #[test]
    fn the_manifest_names_the_resolver_or_its_edition_does() -> eyre::Result<()> {
        for (manifest, expected) in [
            (r#"package = { edition = "2024" }"#, true),
            (r#"package = { edition = "2021" }"#, false),
            ("package = {}", false),
            (r#"package = { edition = "2021", resolver = "3" }"#, true),
            (r#"package = { edition = "2024", resolver = "2" }"#, false),
            (r#"workspace = { resolver = "3" }"#, true),
            (r#"workspace = { package = { edition = "2024" } }"#, false),
            (
                indoc! {r#"
                    package = { edition = { workspace = true } }
                    workspace = { package = { edition = "2024" } }
                "#},
                true,
            ),
        ] {
            let parsed: toml::Value = toml::from_str(manifest)?;
            assert_eq!(uses_resolver_3(&parsed), expected, "{manifest}");
        }
        Ok(())
    }

    /// Cargo reads the resolver version from the workspace's root manifest, also for a project that
    /// is one of its members.
    #[test]
    fn a_member_resolves_as_its_workspace_does() -> eyre::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = Utf8Path::from_path(temp.path()).ok_or_else(|| eyre::eyre!("utf8 root"))?;
        let member = root.join("member");
        std::fs::create_dir(&member)?;
        std::fs::write(
            member.join("Cargo.toml"),
            "package = { name = \"member\" }\n",
        )?;
        let metadata = serde_json::json!({
            "packages": [{
                "id": "member", "name": "member", "version": "0.1.0", "source": null,
                "rust_version": "1.75", "manifest_path": member.join("Cargo.toml"),
                "dependencies": [], "targets": [],
            }],
            "workspace_members": ["member"], "workspace_root": root, "resolve": null,
        });
        let graph = Cargo::build_graph_from_json(&metadata.to_string());
        let project = Project::detected(member.clone(), crate::CARGO_ID, member.join("Cargo.toml"));
        for (resolver, expected) in [("2", vec![]), ("3", vec![RustVersion::new(1, 75, 0)])] {
            let manifest = format!("workspace = {{ resolver = \"{resolver}\" }}\n");
            std::fs::write(root.join("Cargo.toml"), manifest)?;
            let heeded = heeded(&project, &graph, &CargoEnvironment::default())?;
            assert_eq!(heeded, expected, "resolver {resolver}");
        }
        Ok(())
    }

    /// The versions of a crate locked at `current` that keep the Rust version they need.
    fn unsupported(heeded: &[RustVersion], current: &str) -> Vec<String> {
        let listed = [
            ("1.0.0", None),
            ("1.1.0", Some("1.70")),
            ("1.2.0", Some("1.80")),
            ("1.3.0", Some("1.88.1")),
        ];
        let raw = listed.map(|(version, _)| RawRelease {
            version: Version::new(version),
            published_at: None,
            yanked: false,
            artifacts: Vec::new(),
        });
        let mut releases = build_releases(current, raw.into());
        for (release, (_, needed)) in releases.iter_mut().zip(listed) {
            release.needs_rust = needed.map(str::to_owned);
        }
        keep_unsupported(heeded, &Version::new(current), &mut releases);
        releases
            .into_iter()
            .filter(|release| release.needs_rust.is_some())
            .map(|release| release.version.to_string())
            .collect()
    }

    /// A release is passed over when it supports fewer members than the locked one, so a workspace
    /// without a heeded version passes over none, and a crate locked past it keeps moving.
    #[test]
    fn a_release_that_drops_a_supported_rust_is_passed_over() {
        let old = RustVersion::new(1, 75, 0);
        let new = RustVersion::new(1, 85, 0);
        assert_eq!(unsupported(&[], "1.0.0"), [""; 0]);
        assert_eq!(unsupported(&[old], "1.0.0"), ["1.2.0", "1.3.0"]);
        assert_eq!(unsupported(&[old, new], "1.1.0"), ["1.2.0", "1.3.0"]);
        assert_eq!(unsupported(&[old, new], "1.2.0"), ["1.3.0"]);
        assert_eq!(unsupported(&[old], "1.2.0"), [""; 0]);
    }
}
