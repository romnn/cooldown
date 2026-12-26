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

#[derive(Default, serde::Deserialize, serde::Serialize)]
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

    /// Fetches the releases of `owner/repo`, the newest first, up to the page that has `locked`.
    async fn get_releases(
        &self,
        repo: &str,
        locked: &Version,
    ) -> Result<Option<Vec<GhRelease>>, CoreError> {
        let first_page = &format!(
            "{}/repos/{repo}/releases?per_page={PAGE_SIZE}",
            self.base.trim_end_matches('/')
        );
        let parse =
            &|body: &str| parse_page(body).map_err(|e| CoreError::Parse(format!("{repo}: {e}")));
        let lists = &|releases: &Vec<GhRelease>| {
            let mut releases = releases.iter();
            releases.any(|rel| version::strip_tag_prefix(&rel.tag_name) == locked.as_str())
        };
        let fetch = |ttl| async move {
            let mut listing = Listing {
                contents: Vec::new(),
                answered: true,
                stale: false,
            };
            for page in 1.. {
                let url = match page {
                    1 => first_page.clone(),
                    _ => format!("{first_page}&page={page}"),
                };
                let token = self.token.as_deref();
                let response = self.http.get_excerpt(&url, token, tags_and_dates, ttl);
                let Some(read) = Listing::read(&url, &response.await?, parse)? else {
                    return Ok(None);
                };
                let last = read.contents.len() < PAGE_SIZE;
                let found = lists(&read.contents);
                // Each new release moves an older one to the next page, so a page the registry
                // answers for does not continue cached ones: `listing_with` starts again.
                let restart = read.answered && !listing.answered;
                listing.answered &= read.answered;
                listing.stale |= read.stale;
                listing.contents.extend(read.contents);
                if last || found || restart {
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

fn parse_page(body: &str) -> Result<Vec<GhRelease>, serde_json::Error> {
    serde_json::from_str(body)
}

/// The part of a page that is kept: without release notes, and with a blank for each draft, which
/// GitHub shows to whoever may edit it.
fn tags_and_dates(body: &str) -> Result<String, CoreError> {
    let kept = |release: GhRelease| {
        if release.draft {
            GhRelease::default()
        } else {
            release
        }
    };
    parse_page(body)
        .and_then(|page| {
            serde_json::to_string(&page.into_iter().map(kept).collect::<Vec<GhRelease>>())
        })
        .map_err(|e| CoreError::Parse(format!("a page of GitHub releases: {e}")))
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
    use indoc::formatdoc;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::sync::mpsc::{Receiver, channel};

    /// A full page with the releases `major.0.0` to `major.0.99`, the newest first, of which the
    /// newest is still a draft.
    fn page(major: u8) -> String {
        let releases = (0..100).rev().map(|patch| {
            serde_json::json!({
                "tag_name": format!("v{major}.0.{patch}"),
                "published_at": (patch < 99).then_some("2026-01-01T00:00:00Z"),
                "draft": patch == 99,
                "body": "what changed",
            })
        });
        serde_json::Value::Array(releases.collect()).to_string()
    }

    /// Serves `pages`, and reports the number of each page it was asked for.
    fn serve(pages: [String; 3]) -> std::io::Result<(String, Receiver<usize>)> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let base = format!("http://{}", listener.local_addr()?);
        let (asked, requests) = channel();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let lines = BufReader::new(&stream).lines().map_while(Result::ok);
                let head: Vec<String> = lines.take_while(|line| !line.is_empty()).collect();
                let target = head.first().and_then(|line| line.split(' ').nth(1));
                let number = target.and_then(|target| target.split("&page=").nth(1));
                let number = number.map_or(1, |number| number.parse().unwrap_or(0));
                let body = pages.get(number - 1).map_or("[]", String::as_str);
                let length = body.len();
                let response = formatdoc! {"
                    HTTP/1.1 200 OK\r
                    content-length: {length}\r
                    connection: close\r
                    \r
                    {body}"};
                asked.send(number).ok();
                stream.write_all(response.as_bytes()).ok();
            }
        });
        Ok((base, requests))
    }

    /// Pages are read up to the one with the locked release, and from the first one again when the
    /// cached ones lack it.
    #[tokio::test]
    async fn pages_are_read_up_to_the_locked_release() -> Result<(), CoreError> {
        let first = r#"[{"tag_name":"1.0.0","published_at":"2026-01-01T00:00:00Z"}]"#;
        let (base, requests) = serve([page(3), page(2), first.to_owned()])?;
        let cache = tempfile::tempdir()?;
        let github = GitHubReleases {
            http: SharedHttp::new(cache.path(), HttpOptions::default())?,
            base: base.clone(),
            token: None,
        };
        let demo = PackageId::new(crate::SWIFT_ID, "demo/demo", Some(GITHUB.to_owned()));
        // The first page as it was before the 3.x releases.
        let entry = CacheEntry {
            fetched_at: Timestamp::now().to_string(),
            etag: None,
            status: 200,
            body: page(2),
            request_body: None,
            last_modified: None,
        };
        let url = format!("{base}/repos/demo/demo/releases?per_page=100");
        write_entry(cache.path(), &url, &entry)?;

        for (locked, published, asked) in [
            // Released since the first page was cached
            ("3.0.98", true, vec![2, 1]),
            // On a cached page, and on the one after those
            ("2.0.7", true, vec![]),
            ("1.0.0", true, vec![3]),
            // A draft, and a version without a release
            ("3.0.99", false, vec![1, 2, 3]),
            ("0.9.0", false, vec![1, 2, 3]),
        ] {
            let date = github
                .published_at(&demo, &Version::new(locked), &[])
                .await?;
            assert_eq!(date.is_some(), published, "{locked}");
            assert_eq!(requests.try_iter().collect::<Vec<_>>(), asked, "{locked}");
        }
        Ok(())
    }
}
