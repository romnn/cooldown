//! The [Hex] registry [`PackageRegistry`]: the release list and per-release publish times from
//! `api/packages/<name>`, whose `releases` array carries each version's `inserted_at` instant and
//! whose `retirements` map names the versions their owner has withdrawn.
//!
//! [Hex]: https://github.com/hexpm/specifications/blob/main/apiary.apib

use async_trait::async_trait;
use cooldown_core::{ArtifactId, CoreError, PackageId, PackageRegistry, RawRelease, Version};
use cooldown_registry::SharedHttp;
use jiff::Timestamp;
use std::collections::HashMap;

const DEFAULT_BASE: &str = "https://hex.pm";

/// The registry name used to tag Hex-sourced [`PackageId`]s.
pub const HEXPM: &str = "hexpm";

/// A client for the [Hex] registry, implementing [`PackageRegistry`].
///
/// HTTP is shared and cached via [`SharedHttp`]; publish times pass through the store's monotonic
/// guard so a version's recorded time never moves backwards across runs.
///
/// [Hex]: https://github.com/hexpm/specifications/blob/main/apiary.apib
#[derive(Clone)]
pub struct Hex {
    http: SharedHttp,
    base: String,
}

#[derive(serde::Deserialize)]
struct Package {
    #[serde(default)]
    releases: Vec<HexRelease>,
    /// The retired versions, each with the owner's reason.
    #[serde(default)]
    #[expect(
        clippy::zero_sized_map_values,
        reason = "the registry sends a map, of which only the keys are needed"
    )]
    retirements: HashMap<String, serde::de::IgnoredAny>,
}

#[derive(serde::Deserialize)]
struct HexRelease {
    version: String,
    #[serde(default)]
    inserted_at: Option<String>,
}

impl Hex {
    /// Whether the run is `--offline`, which Mix must honor too.
    pub(crate) fn offline(&self) -> bool {
        self.http.options().offline
    }

    /// Creates a client against the public Hex instance (`https://hex.pm`).
    #[must_use]
    pub fn new(http: SharedHttp) -> Self {
        Hex {
            http,
            base: DEFAULT_BASE.to_string(),
        }
    }

    /// Returns this registry's name, [`HEXPM`], for tagging [`PackageId`]s.
    #[must_use]
    pub fn registry_name(&self) -> String {
        HEXPM.to_string()
    }

    fn guard(&self, name: &str, vers: &str, t: Option<Timestamp>) -> Option<Timestamp> {
        let t = t?;
        Some(
            self.http
                .publish_store()
                .guard(&format!("hexpm|{name}@{vers}"), t)
                .effective,
        )
    }

    async fn get_package(
        &self,
        name: &str,
        locked: &Version,
    ) -> Result<Option<Package>, CoreError> {
        let url = format!("{}/api/packages/{name}", self.base.trim_end_matches('/'));
        let parse = |body: &str| {
            serde_json::from_str(body).map_err(|e| CoreError::Parse(format!("{name}: {e}")))
        };
        let lists = |package: &Package| {
            let mut releases = package.releases.iter();
            releases.any(|release| release.version == locked.as_str())
        };
        self.http.get_listing(&url, parse, lists).await
    }
}

#[async_trait]
impl PackageRegistry for Hex {
    async fn releases(
        &self,
        package: &PackageId,
        locked: &Version,
    ) -> Result<Vec<RawRelease>, CoreError> {
        let Some(pkg) = self.get_package(&package.name, locked).await? else {
            return Err(CoreError::NotFound(package.name.clone()));
        };
        Ok(pkg
            .releases
            .into_iter()
            .map(|rel| {
                let published_at = self.guard(
                    &package.name,
                    &rel.version,
                    rel.inserted_at
                        .as_deref()
                        .and_then(|s| s.parse::<Timestamp>().ok()),
                );
                RawRelease {
                    yanked: pkg.retirements.contains_key(&rel.version),
                    version: Version::new(rel.version),
                    published_at,
                    artifacts: Vec::new(),
                }
            })
            .collect())
    }

    async fn published_at(
        &self,
        pkg: &PackageId,
        version: &Version,
        _artifacts: &[ArtifactId],
    ) -> Result<Option<Timestamp>, CoreError> {
        let Some(package) = self.get_package(&pkg.name, version).await? else {
            return Ok(None);
        };
        Ok(self.guard(
            &pkg.name,
            version.as_str(),
            package
                .releases
                .iter()
                .find(|rel| rel.version == version.as_str())
                .and_then(|rel| rel.inserted_at.as_deref())
                .and_then(|s| s.parse::<Timestamp>().ok()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cooldown_registry::{CacheEntry, HttpOptions};
    use indoc::indoc;

    /// The owner of a release can retire it but no longer delete it, so a retired one is Hex's
    /// yanked one.
    #[tokio::test]
    async fn a_retired_release_is_yanked() -> Result<(), CoreError> {
        let cache = tempfile::tempdir()?;
        cooldown_registry::cache::write_entry(
            cache.path(),
            "https://hex.pm/api/packages/kit",
            &CacheEntry {
                fetched_at: Timestamp::now().to_string(),
                etag: None,
                status: 200,
                body: indoc! {r#"
                    {
                      "releases": [
                        {"version": "1.2.0", "inserted_at": "2025-03-01T00:00:00Z"},
                        {"version": "1.1.0", "inserted_at": "2025-02-01T00:00:00Z"}
                      ],
                      "retirements": {"1.2.0": {"reason": "invalid", "message": "broken"}}
                    }
                "#}
                .to_string(),
                request_body: None,
                last_modified: None,
            },
        )?;
        let hex = Hex::new(SharedHttp::new(
            cache.path(),
            HttpOptions {
                offline: true,
                ..HttpOptions::default()
            },
        )?);

        let releases = hex
            .releases(
                &PackageId::new(cooldown_core::ToolId("hex"), "kit", None),
                &Version::new("1.0.0"),
            )
            .await?;

        let yanked: Vec<(&str, bool)> = releases
            .iter()
            .map(|release| (release.version.as_str(), release.yanked))
            .collect();
        assert_eq!(yanked, [("1.2.0", true), ("1.1.0", false)]);
        Ok(())
    }
}
