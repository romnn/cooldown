//! The [Maven Central] registry [`PackageRegistry`]: the version list from the repository's own
//! `maven-metadata.xml`, and per-version publish times from the Central search API.
//!
//! The metadata is the authority on which versions exist.
//! The `search.maven.org` index lags Central, by months at times, so a recent release can be
//! missing from it.
//! A listed version the index lacks is dated by its POM's `Last-Modified` header on Central,
//! which matches the index's timestamp where both have the version.
//! Sonatype's fresher index at `central.sonatype.com` throttles even a modest run with `404` and
//! `Retry-After`, so it is not used.
//!
//! [Maven Central]: https://central.sonatype.org/search/rest-api-guide/

use crate::version::is_snapshot;
use async_trait::async_trait;
use cooldown_core::{ArtifactId, CoreError, PackageId, PackageRegistry, RawRelease, Version};
use cooldown_registry::{SharedHttp, ttl};
use jiff::Timestamp;
use std::collections::HashMap;

const DEFAULT_SEARCH: &str = "https://search.maven.org";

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
    /// The search API that dates the versions it indexes.
    search: String,
    /// The repository whose metadata lists the versions and whose POMs date the rest.
    repository: String,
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
    /// Creates a client against the public Maven Central repository and search API.
    #[must_use]
    pub fn new(http: SharedHttp) -> Self {
        MavenCentral {
            http,
            search: DEFAULT_SEARCH.to_string(),
            repository: CENTRAL_URL.to_string(),
        }
    }

    /// A client against a search API and a repository that tests serve locally.
    #[cfg(test)]
    fn with_bases(http: SharedHttp, search: String, repository: String) -> Self {
        MavenCentral {
            http,
            search,
            repository,
        }
    }

    /// Returns this registry's name, [`MAVEN_CENTRAL`], for tagging [`PackageId`]s.
    #[must_use]
    pub fn registry_name(&self) -> String {
        MAVEN_CENTRAL.to_string()
    }

    /// Every release Central lists for `package`, as [`PackageRegistry::releases`] returns them,
    /// plus the project's `pin` when the listing omits it.
    ///
    /// The pin is the anchor that every candidate is compared with, so it stays in the list even
    /// when the metadata no longer names it; it is dated by the same rule as a listed version.
    /// A snapshot pin is left out like every snapshot.
    pub(crate) async fn releases_with_pin(
        &self,
        package: &PackageId,
        pin: &Version,
    ) -> Result<Vec<RawRelease>, CoreError> {
        self.listing(&package.name, Some(pin.as_str())).await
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

    /// The releases of `coord` the repository metadata lists, plus `pin` when it is missing.
    ///
    /// A version is dated by the index where the index has it, and by its POM otherwise.
    /// A POM that cannot be read leaves only its own version undated, so one failed request
    /// never hides the rest of the listing.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::NotFound`] when Central has no metadata for `coord`, and the errors of
    /// reading the metadata and the index.
    async fn listing(&self, coord: &str, pin: Option<&str>) -> Result<Vec<RawRelease>, CoreError> {
        let Some(mut versions) = self.listed_versions(coord).await? else {
            return Err(CoreError::NotFound(coord.to_string()));
        };
        if let Some(pin) = pin
            && !is_snapshot(pin)
            && !versions.iter().any(|listed| listed == pin)
        {
            versions.push(pin.to_string());
        }
        let indexed: HashMap<String, i64> = self
            .get_versions(coord)
            .await?
            .unwrap_or_default()
            .into_iter()
            .filter_map(|doc| Some((doc.v, doc.timestamp?)))
            .collect();
        let releases = versions.into_iter().map(|version| {
            let indexed = indexed.get(&version).copied();
            async move {
                let published_at = match epoch_ms(indexed) {
                    Some(published_at) => Some(published_at),
                    None => self
                        .pom_published_at(coord, &version)
                        .await
                        .inspect_err(|err| {
                            tracing::debug!(%err, coord, version, "POM publish time unknown");
                        })
                        .ok()
                        .flatten(),
                };
                RawRelease {
                    published_at: self.guard(coord, &version, published_at),
                    version: Version::new(version),
                    yanked: false,
                    artifacts: Vec::new(),
                }
            }
        });
        Ok(futures::future::join_all(releases).await)
    }

    /// Every release version `coord`'s `maven-metadata.xml` lists, or `None` when Central has no
    /// such artifact.
    async fn listed_versions(&self, coord: &str) -> Result<Option<Vec<String>>, CoreError> {
        let Coordinate { group, artifact } = coordinate(coord)?;
        let url = format!(
            "{}/{}/{artifact}/maven-metadata.xml",
            self.repository.trim_end_matches('/'),
            group.replace('.', "/")
        );
        let resp = self.http.get_document(&url, ttl::LISTING).await?;
        if resp.is_not_found() {
            return Ok(None);
        }
        if !resp.is_success() {
            return Err(CoreError::transient(format!("{url}: HTTP {}", resp.status)));
        }
        metadata_versions(&resp.body)
            .map(Some)
            .map_err(|err| CoreError::Parse(format!("{url}: {err}")))
    }

    /// The publish time of `version` of `coord` from its POM's `Last-Modified` header on
    /// Central, or `None` when the POM is absent or carries no readable header.
    ///
    /// A release on Central is immutable, so the answer is cached as long as any immutable
    /// document; only a successful response is cached, so an absent POM is asked again.
    async fn pom_published_at(
        &self,
        coord: &str,
        version: &str,
    ) -> Result<Option<Timestamp>, CoreError> {
        let Coordinate { group, artifact } = coordinate(coord)?;
        let url = format!(
            "{}/{}/{artifact}/{version}/{artifact}-{version}.pom",
            self.repository.trim_end_matches('/'),
            group.replace('.', "/")
        );
        let resp = self.http.get(&url, ttl::IMMUTABLE).await?;
        if !resp.is_success() {
            return Ok(None);
        }
        Ok(resp.last_modified.as_deref().and_then(http_date))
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
            self.search.trim_end_matches('/')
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

/// Parses the release versions out of a `maven-metadata.xml`, in the order it lists them.
///
/// Snapshots are left out: they are mutable builds, never releases cooldown can date.
fn metadata_versions(xml: &str) -> Result<Vec<String>, roxmltree::Error> {
    let document = roxmltree::Document::parse(xml)?;
    Ok(document
        .root_element()
        .children()
        .filter(|node| node.has_tag_name("versioning"))
        .flat_map(|versioning| versioning.children())
        .filter(|node| node.has_tag_name("versions"))
        .flat_map(|versions| versions.children())
        .filter(|node| node.has_tag_name("version"))
        .filter_map(|version| version.text())
        .map(str::trim)
        .filter(|version| !version.is_empty() && !is_snapshot(version))
        .map(str::to_string)
        .collect())
}

/// Parses an HTTP date such as `Fri, 27 Nov 2026 21:39:13 GMT`, or `None` when it is not one.
fn http_date(value: &str) -> Option<Timestamp> {
    jiff::fmt::rfc2822::DateTimeParser::new()
        .parse_timestamp(value)
        .ok()
}

#[async_trait]
impl PackageRegistry for MavenCentral {
    async fn releases(&self, package: &PackageId) -> Result<Vec<RawRelease>, CoreError> {
        self.listing(&package.name, None).await
    }

    /// Dates `version` as [`releases`](PackageRegistry::releases) does: from the index where it
    /// has the version, else from the version's POM.
    ///
    /// A failed POM request is an error here, unlike in a listing, so `check` reports the pin as
    /// failed rather than of unknown age.
    async fn published_at(
        &self,
        pkg: &PackageId,
        version: &Version,
        _artifacts: &[ArtifactId],
    ) -> Result<Option<Timestamp>, CoreError> {
        let indexed = epoch_ms(self.get_version(&pkg.name, version.as_str()).await?);
        let published_at = match indexed {
            Some(published_at) => Some(published_at),
            None => self.pom_published_at(&pkg.name, version.as_str()).await?,
        };
        Ok(self.guard(&pkg.name, version.as_str(), published_at))
    }
}

#[cfg(test)]
mod tests {
    use super::{MavenCentral, PAGE_ROWS, http_date};
    use cooldown_core::{CoreError, PackageId, PackageRegistry, RawRelease, ToolId, Version};
    use cooldown_registry::{HttpOptions, SharedHttp};
    use indoc::formatdoc;
    use jiff::Timestamp;
    use std::sync::{Arc, Mutex};

    /// A loopback Central: the search API under `/solrsearch` and the repository under
    /// `/maven2`.
    struct Central {
        /// The search API's base URL, which is also the server's.
        base: String,
        /// The query string of every search request, in order.
        searches: Arc<Mutex<Vec<String>>>,
        /// The path of every repository request, in order.
        files: Arc<Mutex<Vec<String>>>,
    }

    impl Central {
        fn repository(&self) -> String {
            format!("{}/maven2", self.base)
        }

        fn searches(&self) -> Vec<String> {
            self.searches.lock().expect("log").clone()
        }

        fn files(&self) -> Vec<String> {
            self.files.lock().expect("log").clone()
        }
    }

    /// Serves Central on a loopback port.
    ///
    /// `search` gets a search request's query string and returns its JSON body; `repository`
    /// gets a repository path below `/maven2` and returns the whole raw HTTP response.
    async fn serve(
        search: impl Fn(&str) -> String + Send + Sync + 'static,
        repository: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> Central {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let searches = Arc::new(Mutex::new(Vec::new()));
        let files = Arc::new(Mutex::new(Vec::new()));
        let (search_log, file_log) = (searches.clone(), files.clone());
        let (search, repository) = (Arc::new(search), Arc::new(repository));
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
                let target = head.split_whitespace().nth(1).unwrap_or_default();
                let response = if let Some(path) = target.strip_prefix("/maven2/") {
                    file_log.lock().expect("log").push(path.to_string());
                    repository(path)
                } else {
                    let query = target
                        .split_once('?')
                        .map(|(_, query)| query.to_string())
                        .unwrap_or_default();
                    search_log.lock().expect("log").push(query.clone());
                    let body = search(&query);
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        Central {
            base,
            searches,
            files,
        }
    }

    /// A raw `200` response carrying `body`, with `headers` (each ending in `\r\n`) before it.
    fn ok(headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn not_found() -> String {
        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
    }

    /// The artifact's `maven-metadata.xml` listing `versions`, in that order.
    fn metadata(versions: &[&str]) -> String {
        let versions = versions
            .iter()
            .map(|version| format!("<version>{version}</version>"))
            .collect::<Vec<_>>()
            .concat();
        ok(
            "",
            &formatdoc! {"
                <?xml version=\"1.0\" encoding=\"UTF-8\"?>
                <metadata>
                  <groupId>software.amazon.awssdk</groupId>
                  <artifactId>s3</artifactId>
                  <versioning>
                    <latest>2.59.11</latest>
                    <versions>{versions}</versions>
                    <lastUpdated>20261127214000</lastUpdated>
                  </versioning>
                </metadata>
            "},
        )
    }

    /// A POM whose response says it was last modified at `last_modified`.
    fn pom(last_modified: &str) -> String {
        ok(&format!("last-modified: {last_modified}\r\n"), "<project/>")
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

    /// The metadata of an artifact whose versions are `1.0.0` up to `1.0.{count - 1}`, as
    /// [`page`] spells them.
    fn metadata_of(count: usize) -> String {
        let versions: Vec<String> = (0..count).map(|n| format!("1.0.{n}")).collect();
        metadata(&versions.iter().map(String::as_str).collect::<Vec<_>>())
    }

    /// The first row a query string asks for.
    fn start(query: &str) -> usize {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix("start="))
            .and_then(|page| page.parse().ok())
            .unwrap_or(0)
    }

    fn client_with(
        central: &Central,
        cache: &tempfile::TempDir,
        options: HttpOptions,
    ) -> MavenCentral {
        let http = SharedHttp::new(cache.path(), options).expect("http");
        MavenCentral::with_bases(http, central.base.clone(), central.repository())
    }

    fn client(central: &Central, cache: &tempfile::TempDir) -> MavenCentral {
        client_with(central, cache, HttpOptions::default())
    }

    fn package() -> PackageId {
        PackageId::new(ToolId("maven"), "software.amazon.awssdk:s3", None)
    }

    fn at(stamp: &str) -> Timestamp {
        stamp.parse().expect("a timestamp")
    }

    /// Each release's version and publish time, in the order the listing returned them.
    fn dated(releases: &[RawRelease]) -> Vec<(&str, Option<Timestamp>)> {
        releases
            .iter()
            .map(|release| (release.version.as_str(), release.published_at))
            .collect()
    }

    /// A search with three indexed versions, `2.46.5` to `2.46.7`, published a millisecond apart
    /// from 2026-06-01, and one version, `2.40.0`, that only the index lists.
    fn lagging_index(_: &str) -> String {
        let docs: Vec<String> = ["2.40.0", "2.46.5", "2.46.6", "2.46.7"]
            .iter()
            .zip(0_i64..)
            .map(|(version, n)| {
                format!(
                    r#"{{"v":"{version}","timestamp":{}}}"#,
                    1_780_272_000_000_i64 + n
                )
            })
            .collect();
        format!(
            r#"{{"response":{{"numFound":{},"docs":[{}]}}}}"#,
            docs.len(),
            docs.join(",")
        )
    }

    /// A repository that lists `2.46.6` to `2.59.12` and a snapshot, serves `2.59.11`'s POM with
    /// its upload time, and has no POM for `2.59.12`.
    fn newer_repository(path: &str) -> String {
        match path {
            "software/amazon/awssdk/s3/maven-metadata.xml" => {
                metadata(&["2.46.6", "2.46.7", "2.59.11", "2.59.12", "2.60.0-SNAPSHOT"])
            }
            "software/amazon/awssdk/s3/2.59.11/s3-2.59.11.pom" => {
                pom("Fri, 27 Nov 2026 21:39:13 GMT")
            }
            _ => not_found(),
        }
    }

    /// The metadata decides which versions exist, the index dates those it has, and a POM's
    /// `Last-Modified` dates a release the index lacks (#232).
    #[tokio::test]
    async fn metadata_lists_releases_the_index_lacks_and_their_poms_date_them() {
        let central = serve(lagging_index, newer_repository).await;
        let cache = tempfile::tempdir().expect("cache");

        let releases = client(&central, &cache)
            .releases(&package())
            .await
            .expect("releases");

        // The index-only `2.40.0` and the snapshot are left out, the indexed releases keep the
        // index's times, `2.59.11` carries its POM's upload time, and `2.59.12`, whose POM is
        // missing, stays listed with an unknown age.
        assert_eq!(
            dated(&releases),
            [
                ("2.46.6", Some(at("2026-06-01T00:00:00.002Z"))),
                ("2.46.7", Some(at("2026-06-01T00:00:00.003Z"))),
                ("2.59.11", Some(at("2026-11-27T21:39:13Z"))),
                ("2.59.12", None),
            ]
        );
        // Only the versions the index lacks cost a POM request.
        let mut files = central.files();
        files.sort();
        assert_eq!(
            files,
            [
                "software/amazon/awssdk/s3/2.59.11/s3-2.59.11.pom",
                "software/amazon/awssdk/s3/2.59.12/s3-2.59.12.pom",
                "software/amazon/awssdk/s3/maven-metadata.xml",
            ]
        );
    }

    /// An offline run serves the POM's cached `Last-Modified`, and asks the network for nothing;
    /// a POM that was missing online is still undated rather than failing the listing.
    #[tokio::test]
    async fn an_offline_listing_dates_releases_from_cached_poms() {
        let central = serve(lagging_index, newer_repository).await;
        let cache = tempfile::tempdir().expect("cache");
        let online = client(&central, &cache)
            .releases(&package())
            .await
            .expect("online");
        let requests = central.files().len() + central.searches().len();

        let offline = HttpOptions {
            offline: true,
            ..Default::default()
        };
        let releases = client_with(&central, &cache, offline)
            .releases(&package())
            .await
            .expect("offline");

        assert_eq!(dated(&releases), dated(&online));
        assert_eq!(central.files().len() + central.searches().len(), requests);
    }

    /// The project's pin stays in the listing as the anchor candidates are compared with, even
    /// when the metadata omits it, dated by the index when the index has it.
    #[tokio::test]
    async fn the_pin_stays_listed_when_the_metadata_omits_it() {
        let central = serve(lagging_index, newer_repository).await;
        let cache = tempfile::tempdir().expect("cache");
        let registry = client(&central, &cache);

        let releases = registry
            .releases_with_pin(&package(), &Version::new("2.40.0"))
            .await
            .expect("releases");
        let listed = registry
            .releases_with_pin(&package(), &Version::new("2.59.11"))
            .await
            .expect("releases");

        assert!(
            dated(&releases).contains(&("2.40.0", Some(at("2026-06-01T00:00:00Z")))),
            "{:?}",
            dated(&releases)
        );
        // A pin the metadata lists is not added a second time.
        assert_eq!(listed.len(), 4);
    }

    /// An artifact Central has no metadata for is not found, whatever the index says.
    #[tokio::test]
    async fn an_artifact_without_metadata_is_not_found() {
        let central = serve(lagging_index, |_| not_found()).await;
        let cache = tempfile::tempdir().expect("cache");

        let error = client(&central, &cache)
            .releases(&package())
            .await
            .expect_err("no metadata");

        assert!(matches!(error, CoreError::NotFound(_)), "{error}");
    }

    /// An artifact with more versions than one page holds is read page by page to its last
    /// version (#216).
    #[tokio::test]
    async fn every_version_is_read_across_pages() {
        let total = 2 * PAGE_ROWS + 50;
        let central = serve(
            move |query| {
                let first = start(query);
                page(total, first..total.min(first + PAGE_ROWS))
            },
            move |_| metadata_of(total),
        )
        .await;
        let cache = tempfile::tempdir().expect("cache");

        let releases = client(&central, &cache)
            .releases(&package())
            .await
            .expect("every page");

        assert_eq!(releases.len(), total);
        assert!(
            releases
                .iter()
                .all(|release| release.published_at.is_some())
        );
        let pages: Vec<usize> = central.searches().iter().map(|q| start(q)).collect();
        assert_eq!(pages, [0, PAGE_ROWS, 2 * PAGE_ROWS]);
        // The index dates every version, so no POM is read.
        assert_eq!(central.files().len(), 1);
    }

    /// Pages that disagree on the version count describe no single listing: they are read once
    /// more without the cache, and if they still disagree the lookup fails as worth a retry
    /// rather than returning a partial history.
    #[tokio::test]
    async fn pages_from_a_changing_index_are_refused() {
        let central = serve(
            |query| match start(query) {
                0 => page(PAGE_ROWS + 1, 0..PAGE_ROWS),
                _ => page(PAGE_ROWS + 2, PAGE_ROWS..PAGE_ROWS + 2),
            },
            |_| metadata_of(PAGE_ROWS + 2),
        )
        .await;
        let cache = tempfile::tempdir().expect("cache");

        let error = client(&central, &cache)
            .releases(&package())
            .await
            .expect_err("an incomplete listing");

        assert!(matches!(error, CoreError::Transient(_)), "{error}");
        assert_eq!(central.searches().len(), 4);
    }

    /// Pages cached on each side of a release are read again without the cache, and the fresh
    /// pages, which agree, are the listing.
    #[tokio::test]
    async fn pages_cached_across_a_release_are_read_again() {
        let reads = Arc::new(Mutex::new(0_usize));
        let count = reads.clone();
        let central = serve(
            move |query| {
                let mut reads = count.lock().expect("reads");
                *reads += 1;
                match (*reads, start(query)) {
                    // The second page of the first traversal already counts one more release.
                    (2, _) => page(PAGE_ROWS + 2, PAGE_ROWS..PAGE_ROWS + 2),
                    (_, 0) => page(PAGE_ROWS + 1, 0..PAGE_ROWS),
                    _ => page(PAGE_ROWS + 1, PAGE_ROWS..PAGE_ROWS + 1),
                }
            },
            |_| metadata_of(PAGE_ROWS + 1),
        )
        .await;
        let cache = tempfile::tempdir().expect("cache");

        let releases = client(&central, &cache)
            .releases(&package())
            .await
            .expect("the fresh pages agree");

        assert_eq!(releases.len(), PAGE_ROWS + 1);
        assert_eq!(*reads.lock().expect("reads"), 4);
    }

    /// One version's publish time comes from a search for exactly that version.
    #[tokio::test]
    async fn one_version_is_looked_up_on_its_own() {
        let central = serve(|_| page(1, 7..8), |_| not_found()).await;
        let cache = tempfile::tempdir().expect("cache");

        let published = client(&central, &cache)
            .published_at(&package(), &Version::new("1.0.7"), &[])
            .await
            .expect("lookup");

        assert!(published.is_some());
        let queries = central.searches();
        let [query] = queries.as_slice() else {
            panic!("one request: {queries:?}");
        };
        assert!(query.contains("v%3A%221.0.7%22"), "{query}");
        assert_eq!(central.files(), Vec::<String>::new());
    }

    /// A pin the index lacks is dated by its POM, as a listed release is, and a pin without a POM
    /// has an unknown age.
    #[tokio::test]
    async fn a_pin_the_index_lacks_is_dated_by_its_pom() {
        let central = serve(|_| page(0, 0..0), newer_repository).await;
        let cache = tempfile::tempdir().expect("cache");
        let registry = client(&central, &cache);

        let published = registry
            .published_at(&package(), &Version::new("2.59.11"), &[])
            .await
            .expect("lookup");
        let missing = registry
            .published_at(&package(), &Version::new("2.59.12"), &[])
            .await
            .expect("lookup");

        assert_eq!(published, Some(at("2026-11-27T21:39:13Z")));
        assert_eq!(missing, None);
    }

    #[test]
    fn http_dates_parse_and_anything_else_is_unknown() {
        assert_eq!(
            http_date("Fri, 27 Nov 2026 21:39:13 GMT"),
            Some(at("2026-11-27T21:39:13Z"))
        );
        assert_eq!(http_date("2026-11-27"), None);
    }
}
