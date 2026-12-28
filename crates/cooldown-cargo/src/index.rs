//! The crates.io sparse-index [`PackageRegistry`]. The modern sparse index carries a `pubtime` per
//! version (RFC3339), so one fetch per crate yields versions + yanked + publish time — no API call
//! and no rate-limit gymnastics.

use async_trait::async_trait;
use cooldown_core::{ArtifactId, CoreError, PackageId, PackageRegistry, RawRelease, Version};
use cooldown_registry::SharedHttp;
use jiff::Timestamp;

const DEFAULT_INDEX: &str = "https://index.crates.io";

/// The registry name attached to crates.io [`PackageId`]s.
///
/// Used as the registry component of a [`PackageId`] so that releases resolved
/// here are unambiguously tagged as coming from crates.io.
pub const CRATES_IO: &str = "crates.io";

/// A crates.io sparse-index client over the shared HTTP layer.
#[derive(Clone)]
pub struct CratesIoIndex {
    http: SharedHttp,
    base: String,
}

#[derive(serde::Deserialize)]
struct IndexLine {
    vers: String,
    #[serde(default)]
    yanked: bool,
    #[serde(default)]
    pubtime: Option<String>,
    #[serde(default)]
    rust_version: Option<String>,
}

/// An index line with its release's dependency requirements, read only when a search asks which
/// releases admit a version ([`CratesIoIndex::releases_admitting`]), so the release listing does
/// not parse them.
#[derive(serde::Deserialize)]
struct IndexDepsLine {
    vers: String,
    #[serde(default)]
    deps: Vec<IndexDep>,
}

/// One dependency of an index line: its declaration key, the package it names when renamed, its
/// requirement, its kind (`normal` when absent), and the registry it comes from (this index when
/// absent).
#[derive(serde::Deserialize)]
struct IndexDep {
    name: String,
    req: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    package: Option<String>,
    #[serde(default)]
    registry: Option<String>,
}

impl IndexDep {
    /// Whether this entry is a normal or build dependency on the crates.io package `name`: a
    /// published crate's dev-dependencies never reach its consumers.
    fn requires(&self, name: &str) -> bool {
        self.kind.as_deref() != Some("dev")
            && self.registry.is_none()
            && self.package.as_deref().unwrap_or(&self.name) == name
    }
}

/// The releases among `lines` that admit `dependency` at `version`: an entry for it matches, or
/// none requires it.
fn admitting(lines: Vec<IndexDepsLine>, dependency: &str, version: &str) -> Vec<Version> {
    lines
        .into_iter()
        .filter(|line| {
            let mut entries = line
                .deps
                .iter()
                .filter(|dep| dep.requires(dependency))
                .peekable();
            entries.peek().is_none()
                || entries.any(|dep| crate::version::version_in_range(&dep.req, version))
        })
        .map(|line| Version::new(line.vers))
        .collect()
}

impl CratesIoIndex {
    /// Creates a client for the default crates.io sparse index over the shared HTTP layer.
    ///
    /// The base URL is `https://index.crates.io`; all fetches reuse the caching and
    /// rate-limiting of the supplied [`SharedHttp`].
    #[must_use]
    pub fn new(http: SharedHttp) -> Self {
        CratesIoIndex {
            http,
            base: DEFAULT_INDEX.to_string(),
        }
    }

    /// Returns the registry name ([`CRATES_IO`]) this index publishes under.
    #[must_use]
    pub fn registry_name(&self) -> String {
        CRATES_IO.to_string()
    }

    /// The sparse-index path for a crate name (lowercased): `1/a`, `2/ip`, `3/l/log`, `se/rd/serde`.
    fn index_path(name: &str) -> String {
        let n = name.to_lowercase();
        match n.len() {
            0 => n,
            1 => format!("1/{n}"),
            2 => format!("2/{n}"),
            3 => format!("3/{}/{n}", &n[0..1]),
            _ => format!("{}/{}/{n}", &n[0..2], &n[2..4]),
        }
    }

    /// The crate's index lines, each read as `T`.
    ///
    /// `Cargo.lock` says that the crate comes from crates.io, so an index that does not know it has
    /// lost it, and [`CoreError::NotFound`] says so.
    async fn fetch_lines<T: serde::de::DeserializeOwned>(
        &self,
        name: &str,
        lists: impl Fn(&Vec<T>) -> bool,
    ) -> Result<Vec<T>, CoreError> {
        let url = format!(
            "{}/{}",
            self.base.trim_end_matches('/'),
            Self::index_path(name)
        );
        let parse = |body: &str| {
            body.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(|line| {
                    serde_json::from_str(line)
                        .map_err(|e| CoreError::Parse(format!("{name} index line: {e}")))
                })
                .collect()
        };
        self.http
            .get_listing(&url, parse, lists)
            .await?
            .ok_or_else(|| CoreError::NotFound(name.to_string()))
    }

    /// The releases of `requirer` that admit `dependency` at `version`: those with a normal or
    /// build entry for it whose requirement matches, and those with no such entry, which leave the
    /// version to its other requirers.
    ///
    /// An entry whose requirement matches admits the version, whatever another entry for the same
    /// crate on another alias, target or feature says: the answer only proposes requirer versions,
    /// which Cargo's resolver then accepts or refuses.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] when the index cannot be read or a line does not parse.
    pub async fn releases_admitting(
        &self,
        requirer: &str,
        dependency: &str,
        version: &str,
    ) -> Result<Vec<Version>, CoreError> {
        let lines = self.fetch_lines(requirer, |_| true).await?;
        Ok(admitting(lines, dependency, version))
    }

    /// The releases of `package`, each with the `rust-version` it declares, `locked` among them if it
    /// was ever published.
    pub(crate) async fn releases_with_rust_version(
        &self,
        package: &PackageId,
        locked: &Version,
    ) -> Result<Vec<(RawRelease, Option<String>)>, CoreError> {
        let lines = self.fetch_versions(&package.name, locked).await?;
        Ok(lines
            .into_iter()
            .map(|l| {
                let published_at = l
                    .pubtime
                    .as_deref()
                    .and_then(|s| s.parse::<Timestamp>().ok());
                let release = RawRelease {
                    version: Version::new(l.vers),
                    published_at,
                    yanked: l.yanked,
                    artifacts: Vec::new(),
                };
                (release, l.rust_version)
            })
            .collect())
    }
}

impl CratesIoIndex {
    /// The index lines of every version of `name`, `locked` among them if it was ever published.
    async fn fetch_versions(
        &self,
        name: &str,
        locked: &Version,
    ) -> Result<Vec<IndexLine>, CoreError> {
        self.fetch_lines(name, |lines: &Vec<IndexLine>| {
            lines.iter().any(|line| line.vers == locked.as_str())
        })
        .await
    }
}

#[async_trait]
impl PackageRegistry for CratesIoIndex {
    async fn releases(
        &self,
        package: &PackageId,
        locked: &Version,
    ) -> Result<Vec<RawRelease>, CoreError> {
        let releases = self.releases_with_rust_version(package, locked).await?;
        Ok(releases.into_iter().map(|(release, _)| release).collect())
    }

    async fn published_at(
        &self,
        pkg: &PackageId,
        version: &Version,
        _artifacts: &[ArtifactId],
    ) -> Result<Option<Timestamp>, CoreError> {
        let lines = self.fetch_versions(&pkg.name, version).await?;
        Ok(lines
            .into_iter()
            .find(|l| l.vers == version.as_str())
            .and_then(|l| l.pubtime)
            .and_then(|s| s.parse::<Timestamp>().ok()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_path_layout() {
        assert_eq!(CratesIoIndex::index_path("a"), "1/a");
        assert_eq!(CratesIoIndex::index_path("ip"), "2/ip");
        assert_eq!(CratesIoIndex::index_path("log"), "3/l/log");
        assert_eq!(CratesIoIndex::index_path("serde"), "se/rd/serde");
        assert_eq!(CratesIoIndex::index_path("Serde"), "se/rd/serde"); // lowercased
    }

    /// A crate locked after its index file was cached is missing from that copy, so neither its age
    /// nor its candidates rest on the copy: the registry, unreachable here, is asked.
    #[tokio::test]
    async fn a_version_the_cached_index_lacks_is_looked_up_in_the_registry() -> Result<(), CoreError>
    {
        let cache = tempfile::tempdir()?;
        let index = CratesIoIndex {
            http: SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default())?,
            base: "http://127.0.0.1:1".to_string(),
        };
        cooldown_registry::cache::write_entry(
            cache.path(),
            "http://127.0.0.1:1/it/oa/itoa",
            &cooldown_registry::CacheEntry {
                fetched_at: Timestamp::now().to_string(),
                etag: None,
                status: 200,
                body: r#"{"name":"itoa","vers":"1.0.18","deps":[],"yanked":false,"pubtime":"2026-01-01T00:00:00Z"}"#
                    .to_string(),
                request_body: None,
                last_modified: None,
            },
        )?;
        let itoa = PackageId::new(crate::CARGO_ID, "itoa", None);
        let (cached, newer) = (Version::new("1.0.18"), Version::new("1.0.19"));

        assert_eq!(
            index.published_at(&itoa, &cached, &[]).await?,
            "2026-01-01T00:00:00Z".parse().ok()
        );
        assert_eq!(index.releases(&itoa, &cached).await?.len(), 1);
        std::assert_matches!(
            index.published_at(&itoa, &newer, &[]).await,
            Err(CoreError::Transient(_))
        );
        std::assert_matches!(
            index.releases(&itoa, &newer).await,
            Err(CoreError::Transient(_))
        );
        Ok(())
    }

    /// A release admits a version through any normal or build entry for the crate, renamed ones
    /// included, and when no such entry requires it: a dev-dependency or another registry's crate
    /// of the same name does not count.
    #[test]
    fn a_release_admits_a_version_its_requirement_matches() {
        let lines = [
            r#"{"vers":"0.1.35","deps":[{"name":"pin-project-lite","req":"^0.2"}]}"#,
            r#"{"vers":"0.1.36","deps":[{"name":"pin-project-lite","req":"^0.2.9"},{"name":"pin-project-lite","req":"^0.2.9","kind":"dev"}]}"#,
            r#"{"vers":"0.1.37","deps":[{"name":"pin","package":"pin-project-lite","req":"^0.2","kind":"build"}]}"#,
            r#"{"vers":"0.1.38","deps":[{"name":"pin-project-lite","req":"^0.2","kind":"dev"}]}"#,
            r#"{"vers":"0.1.39","deps":[{"name":"pin-project-lite","req":"^0.2","registry":"https://example.com/index"}]}"#,
            r#"{"vers":"0.1.40"}"#,
        ];
        let lines = lines
            .iter()
            .map(|line| serde_json::from_str(line).expect("a valid index line"))
            .collect();
        assert_eq!(
            admitting(lines, "pin-project-lite", "0.2.6"),
            ["0.1.35", "0.1.37", "0.1.38", "0.1.39", "0.1.40"].map(Version::new)
        );
    }
}
