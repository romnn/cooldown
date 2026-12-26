//! The [GitHub Releases] registry [`PackageRegistry`] for Swift packages. `SwiftPM` has no central
//! package index with publish times — dependencies are git URLs and versions are git tags — so for
//! GitHub-hosted packages the publish instant is the release's `published_at`. A package's
//! [`PackageId`] name is its `owner/repo`.
//!
//! Limitations: only packages hosted on github.com that publish GitHub **Releases** (not bare tags)
//! resolve here; others report as not found and surface as `unknown-age`. Without a token for
//! `api.github.com`, a project with many dependencies can hit GitHub's hourly rate limit.
//!
//! [GitHub Releases]: https://docs.github.com/en/rest/releases/releases

use crate::version;
use async_trait::async_trait;
use cooldown_core::{ArtifactId, CoreError, PackageId, PackageRegistry, RawRelease, Version};
use cooldown_registry::{SharedHttp, ttl};
use jiff::Timestamp;

const DEFAULT_BASE: &str = "https://api.github.com";

/// The most releases GitHub lists on one page.
const PAGE_SIZE: usize = 100;

/// The registry name used to tag GitHub-sourced [`PackageId`]s.
pub const GITHUB: &str = "github";

/// A client for the [GitHub Releases] API, implementing [`PackageRegistry`].
///
/// [GitHub Releases]: https://docs.github.com/en/rest/releases/releases
#[derive(Clone)]
pub struct GitHubReleases {
    http: SharedHttp,
    base: String,
}

#[derive(serde::Deserialize)]
struct GhRelease {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    draft: bool,
}

impl GitHubReleases {
    /// Whether the run is `--offline`, which the Swift package manager must honor too.
    pub(crate) fn offline(&self) -> bool {
        self.http.options().offline
    }

    /// Creates a client against the public GitHub API (`https://api.github.com`).
    #[must_use]
    pub fn new(http: SharedHttp) -> Self {
        GitHubReleases {
            http,
            base: DEFAULT_BASE.to_string(),
        }
    }

    /// Returns this registry's name, [`GITHUB`], for tagging [`PackageId`]s.
    #[must_use]
    pub fn registry_name(&self) -> String {
        GITHUB.to_string()
    }

    /// Fetches the releases of `owner/repo`, the newest first, up to the page that has `locked`.
    async fn get_releases(
        &self,
        repo: &str,
        locked: &Version,
    ) -> Result<Option<Vec<GhRelease>>, CoreError> {
        let url = format!(
            "{}/repos/{repo}/releases?per_page={PAGE_SIZE}",
            self.base.trim_end_matches('/')
        );
        let parse = &|body: &str| {
            serde_json::from_str::<Vec<GhRelease>>(body)
                .map_err(|e| CoreError::Parse(format!("{repo}: {e}")))
        };
        let lists = &|releases: &Vec<GhRelease>| {
            let mut releases = releases.iter();
            releases.any(|rel| version::strip_tag_prefix(&rel.tag_name) == locked.as_str())
        };
        let first_page = url.as_str();
        let fetch = |ttl| async move {
            let Some(mut listing) = self.http.get_page(first_page, ttl, parse).await? else {
                return Ok(None);
            };
            let mut page = 1;
            let mut read = listing.contents.len();
            while read == PAGE_SIZE && !lists(&listing.contents) {
                page += 1;
                let url = format!("{first_page}&page={page}");
                // A release published after the cached copies is on the first page, so a listing
                // that lacks the locked version costs one request a run rather than all of them.
                let older = self.http.get_page(&url, ttl::LISTING, parse).await?;
                let older = older.map(|page| page.contents).unwrap_or_default();
                read = older.len();
                listing.contents.extend(older);
            }
            Ok(Some(listing))
        };
        self.http
            .listing_with(&url, ttl::LISTING, fetch, lists)
            .await
    }
}

#[async_trait]
impl PackageRegistry for GitHubReleases {
    async fn releases(
        &self,
        package: &PackageId,
        locked: &Version,
    ) -> Result<Vec<RawRelease>, CoreError> {
        let Some(releases) = self.get_releases(&package.name, locked).await? else {
            return Err(CoreError::NotFound(package.name.clone()));
        };
        Ok(releases
            .into_iter()
            .filter(|rel| !rel.draft)
            .map(|rel| {
                let vers = version::strip_tag_prefix(&rel.tag_name).to_string();
                let published_at = rel
                    .published_at
                    .as_deref()
                    .and_then(|s| s.parse::<Timestamp>().ok());
                RawRelease {
                    version: Version::new(vers),
                    published_at,
                    yanked: false,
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
        let Some(releases) = self.get_releases(&pkg.name, version).await? else {
            return Ok(None);
        };
        Ok(releases
            .iter()
            .find(|rel| version::strip_tag_prefix(&rel.tag_name) == version.as_str())
            .and_then(|rel| rel.published_at.as_deref())
            .and_then(|s| s.parse::<Timestamp>().ok()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cooldown_registry::{CacheEntry, HttpOptions, cache::write_entry};

    /// The pages are read from the cache offline, so asking for one past the last would fail.
    #[tokio::test]
    async fn releases_are_read_up_to_the_page_with_the_locked_one() -> Result<(), CoreError> {
        let cache = tempfile::tempdir()?;
        let url = "https://api.github.com/repos/demo/demo/releases?per_page=100";
        let pages = [(url.to_owned(), 3, 100), (format!("{url}&page=2"), 2, 100)];
        for (url, major, count) in pages.into_iter().chain([(format!("{url}&page=3"), 1, 1)]) {
            let releases: Vec<_> = (0..count)
                .rev()
                .map(|patch| serde_json::json!({ "tag_name": format!("v{major}.0.{patch}") }))
                .collect();
            let entry = CacheEntry {
                fetched_at: Timestamp::now().to_string(),
                etag: None,
                status: 200,
                body: serde_json::Value::Array(releases).to_string(),
                request_body: None,
                last_modified: None,
            };
            write_entry(cache.path(), &url, &entry)?;
        }
        let options = HttpOptions {
            offline: true,
            ..HttpOptions::default()
        };
        let github = GitHubReleases::new(SharedHttp::new(cache.path(), options)?);
        let demo = PackageId::new(crate::SWIFT_ID, "demo/demo", Some(GITHUB.to_owned()));

        // The last one was never released, so every page is read for it.
        for (locked, read) in [
            ("3.0.7", 100),
            ("2.0.7", 200),
            ("1.0.0", 201),
            ("0.9.0", 201),
        ] {
            let releases = github.releases(&demo, &Version::new(locked)).await?;
            assert_eq!(releases.len(), read, "{locked}");
        }
        Ok(())
    }
}
