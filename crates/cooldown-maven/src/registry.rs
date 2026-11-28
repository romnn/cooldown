//! The [Maven Central] registry [`PackageRegistry`]: the version list and per-version publish times
//! from the Central search API. A package is identified by its `group:artifact` coordinate; the
//! `gav` search returns every version with its `timestamp` (epoch milliseconds).
//!
//! The `search.maven.org` index lags Central, by months at times, so a recent release can be
//! missing from it and its publish time unknown. Sonatype's fresher index at
//! `central.sonatype.com` throttles even a modest run with `404` and `Retry-After`, so it is not
//! used.
//!
//! [Maven Central]: https://central.sonatype.org/search/rest-api-guide/

use async_trait::async_trait;
use cooldown_core::{ArtifactId, CoreError, PackageId, PackageRegistry, RawRelease, Version};
use cooldown_registry::{SharedHttp, ttl};
use jiff::Timestamp;

const DEFAULT_BASE: &str = "https://search.maven.org";

/// The most rows the search returns for one request.
const PAGE_ROWS: usize = 200;

/// The registry name used to tag Maven-sourced [`PackageId`]s.
pub const MAVEN_CENTRAL: &str = "maven-central";

/// The repository that serves the artifacts this registry describes, the one source cooldown
/// judges releases by.
pub(crate) const CENTRAL_URL: &str = "https://repo.maven.apache.org/maven2";

/// A client for [Maven Central], implementing [`PackageRegistry`].
///
/// HTTP is shared and cached via [`SharedHttp`]; publish times pass through the store's monotonic
/// guard so a version's recorded time never moves backwards across runs.
///
/// [Maven Central]: https://central.sonatype.org/search/rest-api-guide/
#[derive(Clone)]
pub struct MavenCentral {
    http: SharedHttp,
    base: String,
}

#[derive(serde::Deserialize)]
struct SolrResponse {
    response: SolrBody,
}

#[derive(serde::Deserialize)]
struct SolrBody {
    /// How many documents match the query across every page.
    #[serde(rename = "numFound")]
    num_found: usize,
    #[serde(default)]
    docs: Vec<SolrDoc>,
}

#[derive(serde::Deserialize)]
struct SolrDoc {
    v: String,
    #[serde(default)]
    timestamp: Option<i64>,
}

/// The two halves of a `group:artifact` Maven coordinate, borrowing from it.
struct Coordinate<'a> {
    /// The group id (e.g. `org.slf4j`).
    group: &'a str,
    /// The artifact id (e.g. `slf4j-api`).
    artifact: &'a str,
}

/// Splits a `group:artifact` coordinate into its parts, or says why `coord` is not one.
fn coordinate(coord: &str) -> Result<Coordinate<'_>, CoreError> {
    match coord.split_once(':') {
        Some((group, artifact)) if !group.is_empty() && !artifact.is_empty() => {
            Ok(Coordinate { group, artifact })
        }
        _ => Err(CoreError::Parse(format!(
            "{coord}: expected a `group:artifact` coordinate"
        ))),
    }
}

impl MavenCentral {
    /// Creates a client against the public Maven Central search API.
    #[must_use]
    pub fn new(http: SharedHttp) -> Self {
        MavenCentral {
            http,
            base: DEFAULT_BASE.to_string(),
        }
    }

    /// A client against the search API at `base`, for tests that serve it locally.
    #[cfg(test)]
    fn with_base(http: SharedHttp, base: String) -> Self {
        MavenCentral { http, base }
    }

    /// Returns this registry's name, [`MAVEN_CENTRAL`], for tagging [`PackageId`]s.
    #[must_use]
    pub fn registry_name(&self) -> String {
        MAVEN_CENTRAL.to_string()
    }

    fn guard(&self, name: &str, vers: &str, t: Option<Timestamp>) -> Option<Timestamp> {
        let t = t?;
        Some(
            self.http
                .publish_store()
                .guard(&format!("maven|{name}@{vers}"), t)
                .effective,
        )
    }

    /// Runs the `gav` search for `query` and returns `rows` results from the `offset`-th on,
    /// from a cached copy younger than `ttl`.
    async fn search(
        &self,
        query: &str,
        rows: usize,
        offset: usize,
        ttl: std::time::Duration,
    ) -> Result<SolrBody, CoreError> {
        let params: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("q", query)
            .append_pair("core", "gav")
            .append_pair("rows", &rows.to_string())
            .append_pair("start", &offset.to_string())
            .append_pair("wt", "json")
            .finish();
        let url = format!(
            "{}/solrsearch/select?{params}",
            self.base.trim_end_matches('/')
        );
        let resp = self.http.get_document(&url, ttl).await?;
        if !resp.is_success() {
            return Err(CoreError::transient(format!("{url}: HTTP {}", resp.status)));
        }
        let parsed: SolrResponse = serde_json::from_str(&resp.body)
            .map_err(|e| CoreError::Parse(format!("{url}: {e}")))?;
        Ok(parsed.response)
    }

    /// Every version of `coord` with its publish time, or `None` when the index has none.
    ///
    /// Pages cached at different times can come from before and after a release, so pages that
    /// do not add up are read once more without the cache.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Transient`] when the fresh pages still do not add up to one listing.
    async fn get_versions(&self, coord: &str) -> Result<Option<Vec<SolrDoc>>, CoreError> {
        if let Listing::Complete(docs) = self.read_listing(coord, ttl::LISTING).await? {
            return Ok(docs);
        }
        match self.read_listing(coord, std::time::Duration::ZERO).await? {
            Listing::Complete(docs) => Ok(docs),
            Listing::Incomplete => Err(CoreError::transient(format!(
                "{coord}: Maven Central's search returned pages that repeat, miss or disagree \
                 on its versions"
            ))),
        }
    }

    /// Reads every page of `coord`'s listing, each from a cached copy younger than `ttl`.
    async fn read_listing(
        &self,
        coord: &str,
        ttl: std::time::Duration,
    ) -> Result<Listing, CoreError> {
        let Coordinate { group, artifact } = coordinate(coord)?;
        let query = format!("g:\"{group}\" AND a:\"{artifact}\"");
        let first = self.search(&query, PAGE_ROWS, 0, ttl).await?;
        let total = first.num_found;
        let mut docs = first.docs;
        let mut consistent = true;
        for offset in (PAGE_ROWS..total).step_by(PAGE_ROWS) {
            let next = self.search(&query, PAGE_ROWS, offset, ttl).await?;
            consistent &= next.num_found == total;
            docs.extend(next.docs);
        }
        let mut versions: Vec<&str> = docs.iter().map(|doc| doc.v.as_str()).collect();
        versions.sort_unstable();
        versions.dedup();
        if !consistent || versions.len() != total || docs.len() != total {
            return Ok(Listing::Incomplete);
        }
        Ok(Listing::Complete((total > 0).then_some(docs)))
    }

    /// The publish time of `version` of `coord`, from one search for exactly that version.
    async fn get_version(&self, coord: &str, version: &str) -> Result<Option<i64>, CoreError> {
        let Coordinate { group, artifact } = coordinate(coord)?;
        let query = format!("g:\"{group}\" AND a:\"{artifact}\" AND v:\"{version}\"");
        let found = self.search(&query, 1, 0, ttl::LISTING).await?;
        Ok(found
            .docs
            .into_iter()
            .find(|doc| doc.v == version)
            .and_then(|doc| doc.timestamp))
    }
}

/// What the pages of one artifact's listing add up to.
enum Listing {
    /// Every version, or `None` when the index has none.
    Complete(Option<Vec<SolrDoc>>),
    /// Pages that repeat, miss or disagree on the artifact's versions.
    Incomplete,
}

fn epoch_ms(ms: Option<i64>) -> Option<Timestamp> {
    Timestamp::from_millisecond(ms?).ok()
}

#[async_trait]
impl PackageRegistry for MavenCentral {
    async fn releases(&self, package: &PackageId) -> Result<Vec<RawRelease>, CoreError> {
        let Some(docs) = self.get_versions(&package.name).await? else {
            return Err(CoreError::NotFound(package.name.clone()));
        };
        Ok(docs
            .into_iter()
            .map(|doc| {
                let published_at = self.guard(&package.name, &doc.v, epoch_ms(doc.timestamp));
                RawRelease {
                    version: Version::new(doc.v),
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
        let millis = self.get_version(&pkg.name, version.as_str()).await?;
        Ok(self.guard(&pkg.name, version.as_str(), epoch_ms(millis)))
    }
}

#[cfg(test)]
mod tests {
    use super::{MavenCentral, PAGE_ROWS};
    use cooldown_core::{CoreError, PackageId, PackageRegistry, ToolId, Version};
    use cooldown_registry::{HttpOptions, SharedHttp};
    use std::sync::{Arc, Mutex};

    /// Serves Central's search on a loopback port: `reply` gets the request's query string and
    /// returns the JSON body. Every request's query string is recorded.
    async fn serve(
        reply: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let reply = Arc::new(reply);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => head.extend_from_slice(&buf[..read]),
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let query = head
                    .split_whitespace()
                    .nth(1)
                    .and_then(|target| target.split_once('?'))
                    .map(|(_, query)| query.to_string())
                    .unwrap_or_default();
                log.lock().expect("log").push(query.clone());
                let body = reply(&query);
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        (base, seen)
    }

    /// One search page: `num_found` in total, holding versions `range`.
    fn page(num_found: usize, range: std::ops::Range<usize>) -> String {
        let docs: Vec<String> = range
            .map(|n| {
                format!(
                    r#"{{"v":"1.0.{n}","timestamp":{}}}"#,
                    1_600_000_000_000_i64 + i64::try_from(n).expect("a small row number")
                )
            })
            .collect();
        format!(
            r#"{{"response":{{"numFound":{num_found},"docs":[{}]}}}}"#,
            docs.join(",")
        )
    }

    /// The first row a query string asks for.
    fn start(query: &str) -> usize {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix("start="))
            .and_then(|page| page.parse().ok())
            .unwrap_or(0)
    }

    fn client(base: String, cache: &tempfile::TempDir) -> MavenCentral {
        let http = SharedHttp::new(cache.path(), HttpOptions::default()).expect("http");
        MavenCentral::with_base(http, base)
    }

    fn package() -> PackageId {
        PackageId::new(ToolId("maven"), "software.amazon.awssdk:s3", None)
    }

    /// An artifact with more versions than one page holds is read page by page to its last
    /// version (#216).
    #[tokio::test]
    async fn every_version_is_read_across_pages() {
        let total = 2 * PAGE_ROWS + 50;
        let (base, seen) = serve(move |query| {
            let first = start(query);
            page(total, first..total.min(first + PAGE_ROWS))
        })
        .await;
        let cache = tempfile::tempdir().expect("cache");

        let releases = client(base, &cache)
            .releases(&package())
            .await
            .expect("every page");

        assert_eq!(releases.len(), total);
        let pages: Vec<usize> = seen.lock().expect("log").iter().map(|q| start(q)).collect();
        assert_eq!(pages, [0, PAGE_ROWS, 2 * PAGE_ROWS]);
    }

    /// Pages that disagree on the version count describe no single listing: they are read once
    /// more without the cache, and if they still disagree the lookup fails as worth a retry
    /// rather than returning a partial history.
    #[tokio::test]
    async fn pages_from_a_changing_index_are_refused() {
        let (base, seen) = serve(|query| match start(query) {
            0 => page(PAGE_ROWS + 1, 0..PAGE_ROWS),
            _ => page(PAGE_ROWS + 2, PAGE_ROWS..PAGE_ROWS + 2),
        })
        .await;
        let cache = tempfile::tempdir().expect("cache");

        let error = client(base, &cache)
            .releases(&package())
            .await
            .expect_err("an incomplete listing");

        assert!(matches!(error, CoreError::Transient(_)), "{error}");
        assert_eq!(seen.lock().expect("log").len(), 4);
    }

    /// Pages cached on each side of a release are read again without the cache, and the fresh
    /// pages, which agree, are the listing.
    #[tokio::test]
    async fn pages_cached_across_a_release_are_read_again() {
        let reads = Arc::new(Mutex::new(0_usize));
        let count = reads.clone();
        let (base, _) = serve(move |query| {
            let mut reads = count.lock().expect("reads");
            *reads += 1;
            match (*reads, start(query)) {
                // The second page of the first traversal already counts one more release.
                (2, _) => page(PAGE_ROWS + 2, PAGE_ROWS..PAGE_ROWS + 2),
                (_, 0) => page(PAGE_ROWS + 1, 0..PAGE_ROWS),
                _ => page(PAGE_ROWS + 1, PAGE_ROWS..PAGE_ROWS + 1),
            }
        })
        .await;
        let cache = tempfile::tempdir().expect("cache");

        let releases = client(base, &cache)
            .releases(&package())
            .await
            .expect("the fresh pages agree");

        assert_eq!(releases.len(), PAGE_ROWS + 1);
        assert_eq!(*reads.lock().expect("reads"), 4);
    }

    /// One version's publish time comes from a search for exactly that version.
    #[tokio::test]
    async fn one_version_is_looked_up_on_its_own() {
        let (base, seen) = serve(|_| page(1, 7..8)).await;
        let cache = tempfile::tempdir().expect("cache");

        let published = client(base, &cache)
            .published_at(&package(), &Version::new("1.0.7"), &[])
            .await
            .expect("lookup");

        assert!(published.is_some());
        let queries = seen.lock().expect("log").clone();
        let [query] = queries.as_slice() else {
            panic!("one request: {queries:?}");
        };
        assert!(query.contains("v%3A%221.0.7%22"), "{query}");
    }
}
