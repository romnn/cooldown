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
use cooldown_registry::{Listing, Page, SharedHttp, ttl};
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

#[derive(serde::Deserialize, serde::Serialize)]
struct GhRelease {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default, skip_serializing)]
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

    /// Every release of `package`, the newest first.
    pub(crate) async fn every_release(
        &self,
        package: &PackageId,
    ) -> Result<Vec<RawRelease>, CoreError> {
        let releases = self.get_releases(&package.name, None).await?;
        Ok(raw_releases(releases))
    }

    /// Fetches the releases of `owner/repo`, the newest first, up to the page that has `locked`, or
    /// all of them without one.
    async fn get_releases(
        &self,
        repo: &str,
        locked: Option<&Version>,
    ) -> Result<Option<Vec<GhRelease>>, CoreError> {
        let listing = &format!(
            "{}/repos/{repo}/releases?per_page={PAGE_SIZE}",
            self.base.trim_end_matches('/')
        );
        // The cache tells a complete listing from one that may end early by the URL of its first page.
        let complete = format!("{listing}&page=1");
        let first_page = locked.map_or(&complete, |_| listing);
        let failed = |error: serde_json::Error| CoreError::Parse(format!("{repo}: {error}"));
        let parse = &|body: &str| serde_json::from_str::<Vec<GhRelease>>(body).map_err(failed);
        let has_locked = |releases: &[GhRelease]| {
            locked.is_some_and(|locked| {
                let mut releases = releases.iter();
                releases.any(|rel| version::strip_tag_prefix(&rel.tag_name) == locked.as_str())
            })
        };
        // Tags and dates are kept, but no release notes, and no drafts, which GitHub shows to a
        // token that may edit them.
        let read_page = &|number: usize, body: &str| {
            let mut releases = parse(body)?;
            let full = releases.len() == PAGE_SIZE;
            releases.retain(|rel| !rel.draft);
            let more = full && !has_locked(&releases);
            let items = releases.iter().map(serde_json::to_value);
            Ok(Page {
                items: items.collect::<Result<_, _>>().map_err(failed)?,
                next: more.then(|| format!("{listing}&page={}", number + 1)),
            })
        };
        let fetch = |ttl| async move {
            let token = self.token.as_deref();
            let response = self.http.get_pages(first_page, token, ttl, read_page);
            Listing::read(first_page, &response.await?, parse)
        };
        let lists = |releases: &Vec<GhRelease>| locked.is_none() || has_locked(releases);
        self.http
            .listing_with(first_page, ttl::LISTING, fetch, lists)
            .await
    }
}

fn raw_releases(releases: Option<Vec<GhRelease>>) -> Vec<RawRelease> {
    releases
        .unwrap_or_default()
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
        .collect()
}

#[async_trait]
impl PackageRegistry for GitHubReleases {
    async fn releases(
        &self,
        package: &PackageId,
        locked: &Version,
    ) -> Result<Vec<RawRelease>, CoreError> {
        let releases = self.get_releases(&package.name, Some(locked)).await?;
        Ok(raw_releases(releases))
    }

    async fn published_at(
        &self,
        pkg: &PackageId,
        version: &Version,
        _artifacts: &[ArtifactId],
    ) -> Result<Option<Timestamp>, CoreError> {
        let Some(releases) = self.get_releases(&pkg.name, Some(version)).await? else {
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
    use cooldown_registry::HttpOptions;
    use indoc::formatdoc;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    /// A repository's releases, the newest first, and the pages asked for since the last look.
    #[derive(Default)]
    struct Repository {
        releases: Vec<serde_json::Value>,
        asked: Vec<usize>,
    }

    /// The minute that `major.0.minute` was published in.
    fn published(major: usize, minute: usize) -> String {
        format!("200{major}-01-01T{:02}:{:02}:00Z", minute / 60, minute % 60)
    }

    impl Repository {
        /// Publishes `major.0.0` to `major.0.98`, and drafts `major.0.99`.
        fn publish(&mut self, major: usize) {
            let new = (0..100).rev().map(|minute| {
                let draft = minute == 99;
                serde_json::json!({
                    "tag_name": format!("v{major}.0.{minute}"),
                    "published_at": (!draft).then(|| published(major, minute)),
                    "draft": draft,
                    "body": "what changed",
                })
            });
            self.releases.splice(0..0, new);
        }

        fn page(&mut self, number: usize) -> String {
            self.asked.push(number);
            let page: Vec<_> = self
                .releases
                .chunks(100)
                .nth(number - 1)
                .unwrap_or_default()
                .into();
            serde_json::Value::Array(page).to_string()
        }
    }

    /// Serves the releases of `repository` until the test ends, and returns the base URL.
    async fn serve(repository: Arc<Mutex<Repository>>) -> std::io::Result<String> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut head = BufReader::new(&mut stream).lines();
                let request = head.next_line().await.ok().flatten().unwrap_or_default();
                while head
                    .next_line()
                    .await
                    .is_ok_and(|line| line.is_some_and(|line| !line.is_empty()))
                {}
                let page = request.split_once("&page=").map(|(_, rest)| rest);
                let page = page.and_then(|rest| rest.split(' ').next()?.parse().ok());
                let body = repository.lock().expect("lock").page(page.unwrap_or(1));
                let length = body.len();
                let response = formatdoc! {"
                    HTTP/1.1 200 OK\r
                    content-length: {length}\r
                    connection: close\r
                    \r
                    {body}"};
                stream.write_all(response.as_bytes()).await.ok();
            }
        });
        Ok(base)
    }

    /// Pages are read up to the one with the locked release, and all of them again when the cached
    /// ones lack it.
    #[tokio::test]
    async fn pages_are_read_up_to_the_locked_release() -> Result<(), CoreError> {
        let repository = Arc::new(Mutex::new(Repository::default()));
        repository.lock().expect("lock").publish(1);
        repository.lock().expect("lock").publish(2);
        let cache = tempfile::tempdir()?;
        let github = GitHubReleases {
            http: SharedHttp::new(cache.path(), HttpOptions::default())?,
            base: serve(repository.clone()).await?,
            token: None,
        };
        let demo = PackageId::new(crate::SWIFT_ID, "demo/demo", Some(GITHUB.to_owned()));
        let asked = || std::mem::take(&mut repository.lock().expect("lock").asked);

        // On the first page, which then answers for its other releases, and on the second
        for (locked, date, pages) in [
            ("2.0.7", published(2, 7), vec![1]),
            ("2.0.98", published(2, 98), vec![]),
            ("1.0.7", published(1, 7), vec![1, 2]),
            ("2.0.7", published(2, 7), vec![]),
        ] {
            let version = Version::new(locked);
            let found = github.published_at(&demo, &version, &[]).await?;
            assert_eq!(found, date.parse().ok(), "{locked}");
            assert_eq!(asked(), pages, "{locked}");
        }

        // New releases move the cached ones by a page.
        repository.lock().expect("lock").publish(3);
        let newest = Version::new("3.0.98");
        let date = github.published_at(&demo, &newest, &[]).await?;
        assert_eq!(date, published(3, 98).parse().ok());
        assert_eq!(asked(), [1]);
        let releases = github.releases(&demo, &Version::new("1.0.7")).await?;
        assert_eq!(asked(), [1, 2, 3]);
        let versions: Vec<_> = releases
            .iter()
            .map(|release| release.version.as_str())
            .collect();
        let every = |major| {
            (0..99)
                .rev()
                .map(move |minute| format!("{major}.0.{minute}"))
        };
        assert_eq!(
            versions,
            [3, 2, 1].into_iter().flat_map(every).collect::<Vec<_>>()
        );

        // A rollback can need any of them, and asks for them once.
        for pages in [vec![1, 2, 3, 4], vec![]] {
            assert_eq!(github.every_release(&demo).await?.len(), 3 * 99);
            assert_eq!(asked(), pages);
        }

        // A draft, and a version without a release
        for unpublished in ["3.0.99", "0.9.0"] {
            let version = Version::new(unpublished);
            let date = github.published_at(&demo, &version, &[]).await?;
            assert_eq!(date, None, "{unpublished}");
            assert_eq!(asked(), [1, 2, 3, 4], "{unpublished}");
        }
        Ok(())
    }
}
