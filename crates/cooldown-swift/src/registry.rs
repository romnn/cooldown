//! The [GitHub Releases] registry [`PackageRegistry`] for Swift packages. `SwiftPM` has no central
//! package index with publish times — dependencies are git URLs and versions are git tags — so for
//! GitHub-hosted packages the publish instant is the release's `published_at`. A package's
//! [`PackageId`] name is its `owner/repo`.
//!
//! Limitations: only packages hosted on github.com that publish GitHub **Releases** (not bare tags)
//! resolve here; others report as not found and surface as `unknown-age`. Without a token, a
//! project with many dependencies can hit GitHub's hourly rate limit.
//!
//! [GitHub Releases]: https://docs.github.com/en/rest/releases/releases

use crate::version;
use async_trait::async_trait;
use cooldown_core::{ArtifactId, CoreError, PackageId, PackageRegistry, RawRelease, Version};
use cooldown_registry::{Listing, SharedHttp, ttl};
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
    token: Option<String>,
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

    /// Creates a client against the public GitHub API (`https://api.github.com`), which allows more
    /// requests an hour with a `token`.
    #[must_use]
    pub fn new(http: SharedHttp, token: Option<String>) -> Self {
        GitHubReleases {
            http,
            base: DEFAULT_BASE.to_string(),
            token,
        }
    }

    /// Returns this registry's name, [`GITHUB`], for tagging [`PackageId`]s.
    #[must_use]
    pub fn registry_name(&self) -> String {
        GITHUB.to_string()
    }

    /// Fetches the published releases of `owner/repo`, the newest first, up to the page that has
    /// `locked`.
    async fn get_releases(
        &self,
        repo: &str,
        locked: &Version,
    ) -> Result<Option<Vec<GhRelease>>, CoreError> {
        let first_page = format!(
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
        let first_page = first_page.as_str();
        // A new release moves the last one of every page to the next, so cached pages of different
        // ages can lack one between them.
        // If that is the locked one, `listing_with` asks for every page again.
        let fetch = |ttl| async move {
            let mut listing = Listing {
                contents: Vec::new(),
                answered: true,
                stale: false,
            };
            for page in 1.. {
                let url = match page {
                    1 => first_page.to_owned(),
                    _ => format!("{first_page}&page={page}"),
                };
                let response = match &self.token {
                    Some(token) => self.http.get_with_token(&url, token, ttl).await?,
                    None => self.http.get(&url, ttl).await?,
                };
                let Some(read) = Listing::read(&url, &response, parse)? else {
                    return Ok(None);
                };
                listing.answered &= read.answered;
                listing.stale |= read.stale;
                let last = read.contents.len() < PAGE_SIZE;
                // GitHub shows drafts to whoever may edit them.
                let published = read.contents.into_iter().filter(|rel| !rel.draft);
                listing.contents.extend(published);
                if last || lists(&listing.contents) {
                    break;
                }
            }
            Ok(Some(listing))
        };
        self.http
            .listing_with(first_page, ttl::LISTING, fetch, lists)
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
    use std::io::{BufRead as _, BufReader, Write as _};

    /// A page with the releases `major.0.n` for each `n` of `patches`, the newest first.
    fn page(major: u8, patches: std::ops::Range<u8>) -> String {
        let releases = patches.rev().map(|patch| {
            serde_json::json!({
                "tag_name": format!("v{major}.0.{patch}"),
                "published_at": "2026-01-01T00:00:00Z",
            })
        });
        serde_json::Value::Array(releases.collect()).to_string()
    }

    /// Serves `pages` by the `page` parameter of each request.
    fn serve(pages: [String; 3]) -> std::io::Result<String> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let base = format!("http://{}", listener.local_addr()?);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let head = BufReader::new(&stream).lines().map_while(Result::ok);
                let head: Vec<String> = head.take_while(|line| !line.is_empty()).collect();
                let asked = |page: &str| head.iter().any(|line| line.contains(page));
                let [first, second, third] = &pages;
                let body = match (asked("&page=2"), asked("&page=3")) {
                    (true, _) => second,
                    (_, true) => third,
                    _ => first,
                };
                let length = body.len();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}"
                )
                .ok();
            }
        });
        Ok(base)
    }

    #[tokio::test]
    async fn releases_are_read_up_to_the_page_with_the_locked_one() -> Result<(), CoreError> {
        let base = serve([page(3, 0..100), page(2, 0..100), page(1, 0..1)])?;
        let cache = tempfile::tempdir()?;
        // The second page was cached before the newest release moved 2.0.99 onto it.
        let url = format!("{base}/repos/demo/demo/releases?per_page=100&page=2");
        let entry = CacheEntry {
            fetched_at: Timestamp::now().to_string(),
            etag: None,
            status: 200,
            body: page(2, 0..99),
            request_body: None,
            last_modified: None,
        };
        write_entry(cache.path(), &url, &entry)?;
        let github = GitHubReleases {
            http: SharedHttp::new(cache.path(), HttpOptions::default())?,
            base,
            token: None,
        };
        let demo = PackageId::new(crate::SWIFT_ID, "demo/demo", Some(GITHUB.to_owned()));

        // The last one was never released, so every page is read for it.
        for (locked, read) in [
            ("3.0.7", 100),
            ("2.0.99", 200),
            ("1.0.0", 201),
            ("0.9.0", 201),
        ] {
            let releases = github.releases(&demo, &Version::new(locked)).await?;
            assert_eq!(releases.len(), read, "{locked}");
        }
        Ok(())
    }
}
