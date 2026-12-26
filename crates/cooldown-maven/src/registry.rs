//! The [Maven Central] registry [`PackageRegistry`]: the version list from the repository's own
//! `maven-metadata.xml`, and each version's publish time from its POM's `Last-Modified` header.
//!
//! Central's repository is the one source: the metadata is the authority on which versions exist,
//! and a version's POM on Central dates it.
//! A version with no usable POM evidence stays undated rather than borrowing a date from another
//! source, so a date can only ever come from the same evidence and never moves earlier because one
//! source answered and another did not.
//! Central's search index (`search.maven.org`) lags the repository by months at times, and
//! Sonatype's fresher one at `central.sonatype.com` throttles even a modest run, so neither is used.
//!
//! [Maven Central]: https://central.sonatype.org/

use crate::version::is_snapshot;
use async_trait::async_trait;
use cooldown_core::{ArtifactId, CoreError, PackageId, PackageRegistry, RawRelease, Version};
use cooldown_registry::{SharedHttp, ttl};
use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use jiff::Timestamp;

/// The registry name used to tag Maven-sourced [`PackageId`]s.
pub const MAVEN_CENTRAL: &str = "maven-central";

/// The repository that serves the artifacts this registry describes, the one source cooldown
/// judges releases by.
pub(crate) const CENTRAL_URL: &str = "https://repo.maven.apache.org/maven2";

/// A client for [Maven Central], implementing [`PackageRegistry`].
///
/// HTTP is shared and cached via [`SharedHttp`]; publish times pass through the store's monotonic
/// guard so a version's recorded time never moves backwards within a run.
///
/// [Maven Central]: https://central.sonatype.org/
#[derive(Clone)]
pub struct MavenCentral {
    http: SharedHttp,
    /// The repository whose metadata lists the versions and whose POMs date them.
    repository: String,
}

/// The two halves of a `group:artifact` Maven coordinate, borrowing from it.
#[derive(Clone, Copy)]
struct Coordinate<'a> {
    /// The group id (e.g. `org.slf4j`).
    group: &'a str,
    /// The artifact id (e.g. `slf4j-api`).
    artifact: &'a str,
}

/// Splits a `group:artifact` coordinate into its parts, or says why `coord` is not one.
///
/// Both parts become repository URL path segments, and the group one per `.`-separated part, so
/// each must be a plain [path segment](is_path_segment).
fn coordinate(coord: &str) -> Result<Coordinate<'_>, CoreError> {
    match coord.split_once(':') {
        Some((group, artifact))
            if group.split('.').all(is_path_segment) && is_path_segment(artifact) =>
        {
            Ok(Coordinate { group, artifact })
        }
        _ => Err(CoreError::Parse(format!(
            "{coord}: expected a `group:artifact` coordinate"
        ))),
    }
}

/// Whether `segment` names exactly one path segment of a repository URL: non-empty, not `.` or
/// `..`, and made only of characters that mean nothing in a URL.
///
/// A coordinate or version outside this set, such as one read from a malformed lock, would
/// otherwise move the request to another resource.
fn is_path_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'+'))
}

impl Coordinate<'_> {
    /// The URL of `file` in this artifact's directory of `repository`.
    fn url(self, repository: &str, file: &str) -> String {
        format!(
            "{}/{}/{}/{file}",
            repository.trim_end_matches('/'),
            self.group.replace('.', "/"),
            self.artifact
        )
    }
}

impl MavenCentral {
    /// Creates a client against the public Maven Central repository.
    #[must_use]
    pub fn new(http: SharedHttp) -> Self {
        MavenCentral {
            http,
            repository: CENTRAL_URL.to_string(),
        }
    }

    /// A client against a repository that tests serve locally.
    #[cfg(test)]
    fn with_repository(http: SharedHttp, repository: String) -> Self {
        MavenCentral { http, repository }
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

    /// The releases of `coord` the repository metadata lists, plus `pin` when it is missing, each
    /// dated by its own POM.
    ///
    /// A POM that gives no usable date, such as a missing or relocated one, leaves only its own
    /// version undated.
    /// A POM that cannot be read fails the whole listing instead: an undated version is never
    /// mature, so leaving it undated would quietly pick an older target or none, as if the
    /// release did not exist.
    /// The first such failure to arrive, in whatever order the requests finish, ends the listing
    /// and drops the requests still in flight or waiting for a turn.
    /// An offline run that never cached a POM leaves its version undated, the unknown age
    /// `--offline` promises for a cache miss.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::NotFound`] when Central has no metadata for `coord`, the errors of
    /// reading the metadata, and those of reading any version's POM.
    async fn listing(&self, coord: &str, pin: &str) -> Result<Vec<RawRelease>, CoreError> {
        let coordinate = coordinate(coord)?;
        let Some(mut versions) = self.listed_versions(coordinate).await? else {
            return Err(CoreError::NotFound(coord.to_string()));
        };
        if !is_snapshot(pin) && !versions.iter().any(|listed| listed == pin) {
            versions.push(pin.to_string());
        }
        let mut dates = vec![None; versions.len()];
        // The futures borrow `versions`, so they end with this block, before the releases take it.
        {
            let mut pending: FuturesUnordered<_> = versions
                .iter()
                .enumerate()
                .map(|(index, version)| async move {
                    let date = match self.pom_published_at(coordinate, version).await {
                        Err(CoreError::OfflineMiss(_)) => Ok(None),
                        read => read,
                    };
                    (index, date)
                })
                .collect();
            while let Some((index, date)) = pending.next().await {
                if let Some(slot) = dates.get_mut(index) {
                    *slot = date?;
                }
            }
        }
        Ok(versions
            .into_iter()
            .zip(dates)
            .map(|(version, published_at)| RawRelease {
                published_at: self.guard(coord, &version, published_at),
                version: Version::new(version),
                yanked: false,
                artifacts: Vec::new(),
            })
            .collect())
    }

    /// Every release version `coordinate`'s `maven-metadata.xml` lists, or `None` when Central
    /// has no such artifact.
    async fn listed_versions(
        &self,
        coordinate: Coordinate<'_>,
    ) -> Result<Option<Vec<String>>, CoreError> {
        let url = coordinate.url(&self.repository, "maven-metadata.xml");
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

    /// The publish time of `version` from its POM on Central, or `None` when the POM gives no
    /// usable evidence.
    ///
    /// The POM's `Last-Modified` counts only when the body is the POM of exactly this version
    /// and relocates nothing, since a relocation stub's age says nothing about the artifact it
    /// points to.
    /// A version that is not a plain path segment is never requested.
    /// A release on Central is immutable, so a dated POM is cached as long as any immutable
    /// document, while an absent or undated one is asked again next time.
    ///
    /// # Errors
    ///
    /// Returns the request's errors, and [`CoreError::Transient`] for any status other than a
    /// success, `404` or `410`.
    async fn pom_published_at(
        &self,
        coordinate: Coordinate<'_>,
        version: &str,
    ) -> Result<Option<Timestamp>, CoreError> {
        if !is_path_segment(version) {
            return Ok(None);
        }
        let artifact = coordinate.artifact;
        let url = coordinate.url(
            &self.repository,
            &format!("{version}/{artifact}-{version}.pom"),
        );
        let resp = self.http.get_dated(&url, ttl::IMMUTABLE).await?;
        if resp.is_not_found() {
            return Ok(None);
        }
        if !resp.is_success() {
            return Err(CoreError::transient(format!("{url}: HTTP {}", resp.status)));
        }
        if !is_release_pom(&resp.body, coordinate, version) {
            return Ok(None);
        }
        Ok(resp.last_modified)
    }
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

/// The first child element of `node` named `name`, in any namespace.
fn child<'a, 'input>(
    node: roxmltree::Node<'a, 'input>,
    name: &str,
) -> Option<roxmltree::Node<'a, 'input>> {
    node.children().find(|child| child.has_tag_name(name))
}

/// The trimmed text of `node`'s child element `name`.
fn text<'a>(node: roxmltree::Node<'a, '_>, name: &str) -> Option<&'a str> {
    child(node, name)
        .and_then(|field| field.text())
        .map(str::trim)
}

/// Whether `xml` is the POM of `coordinate` at `version` itself, rather than a relocation stub or
/// some other document.
///
/// The group and version may be inherited from the `<parent>`, as Maven inherits them; the
/// artifact id never is.
/// A field spelled with a property, such as `${revision}`, does not match, so such a POM counts
/// as no evidence.
fn is_release_pom(xml: &str, coordinate: Coordinate<'_>, version: &str) -> bool {
    let Ok(document) = roxmltree::Document::parse(xml) else {
        return false;
    };
    let project = document.root_element();
    let inherited = |name: &str| {
        text(project, name)
            .or_else(|| child(project, "parent").and_then(|parent| text(parent, name)))
    };
    let relocated = child(project, "distributionManagement")
        .and_then(|management| child(management, "relocation"))
        .is_some();
    project.has_tag_name("project")
        && inherited("groupId") == Some(coordinate.group)
        && text(project, "artifactId") == Some(coordinate.artifact)
        && inherited("version") == Some(version)
        && !relocated
}

#[async_trait]
impl PackageRegistry for MavenCentral {
    /// Every release Central lists for `package`, plus the `locked` one when the listing omits it.
    ///
    /// The locked version is the anchor that every candidate is compared with, so it stays in the
    /// list even when the metadata does not name it; it is dated by the same rule as a listed
    /// version.
    /// A locked snapshot is left out like every snapshot.
    async fn releases(
        &self,
        package: &PackageId,
        locked: &Version,
    ) -> Result<Vec<RawRelease>, CoreError> {
        self.listing(&package.name, locked.as_str()).await
    }

    /// Dates `version` as [`releases`](PackageRegistry::releases) does, by its own POM, and a
    /// snapshot not at all, whether or not the metadata lists the version.
    ///
    /// A POM that cannot be read is an error here, as in a listing, rather than an unknown age.
    async fn published_at(
        &self,
        pkg: &PackageId,
        version: &Version,
        _artifacts: &[ArtifactId],
    ) -> Result<Option<Timestamp>, CoreError> {
        if is_snapshot(version.as_str()) {
            return Ok(None);
        }
        let coordinate = coordinate(&pkg.name)?;
        let published_at = self.pom_published_at(coordinate, version.as_str()).await?;
        Ok(self.guard(&pkg.name, version.as_str(), published_at))
    }
}

#[cfg(test)]
mod tests {
    use super::MavenCentral;
    use cooldown_core::{CoreError, PackageId, PackageRegistry, RawRelease, ToolId, Version};
    use cooldown_registry::{HttpOptions, SharedHttp};
    use indoc::{formatdoc, indoc};
    use jiff::Timestamp;
    use parking_lot::Mutex;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A loopback Central repository, served under `/maven2`.
    struct Central {
        /// The repository's base URL.
        repository: String,
        /// The path of every request below `/maven2`, in order.
        files: Arc<Mutex<Vec<String>>>,
    }

    impl Central {
        fn files(&self) -> Vec<String> {
            self.files.lock().clone()
        }

        /// Every requested path, sorted.
        fn sorted_files(&self) -> Vec<String> {
            let mut files = self.files();
            files.sort();
            files
        }
    }

    /// The response that leaves a request waiting for an answer that never comes.
    const STALL: &str = "";

    /// Serves Central's repository on a loopback port: `repository` gets a path below `/maven2`
    /// and returns the whole raw HTTP response, or [`STALL`].
    ///
    /// Each connection is served on its own task, so a stalled request holds up no other.
    async fn serve(repository: impl Fn(&str) -> String + Send + Sync + 'static) -> Central {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let files = Arc::new(Mutex::new(Vec::new()));
        let log = files.clone();
        let repository = Arc::new(repository);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let log = log.clone();
                let repository = Arc::clone(&repository);
                tokio::spawn(async move {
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
                    let path = target.strip_prefix("/maven2/").unwrap_or(target);
                    log.lock().push(path.to_string());
                    let response = repository(path);
                    if response == STALL {
                        std::future::pending::<()>().await;
                    }
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        Central {
            repository: format!("{base}/maven2"),
            files,
        }
    }

    /// A raw `200` response carrying `body`, with `headers` (each ending in `\r\n`) before it.
    fn ok(headers: &str, body: &str) -> String {
        formatdoc! {"
            HTTP/1.1 200 OK\r
            {headers}content-length: {}\r
            connection: close\r
            \r
            {body}", body.len()}
    }

    fn not_found() -> String {
        indoc! {"
            HTTP/1.1 404 Not Found\r
            content-length: 0\r
            connection: close\r
            \r
        "}
        .to_string()
    }

    /// An empty response with `status`, such as `429 Too Many Requests`, that a client may retry
    /// at once.
    fn retry_now(status: &str) -> String {
        formatdoc! {"
            HTTP/1.1 {status}\r
            retry-after: 0\r
            content-length: 0\r
            connection: close\r
            \r
        "}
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
            &formatdoc! {r#"
                <?xml version="1.0" encoding="UTF-8"?>
                <metadata>
                  <groupId>software.amazon.awssdk</groupId>
                  <artifactId>s3</artifactId>
                  <versioning>
                    <latest>2.59.11</latest>
                    <versions>{versions}</versions>
                    <lastUpdated>20261127214000</lastUpdated>
                  </versioning>
                </metadata>
            "#},
        )
    }

    /// The body of the POM of `software.amazon.awssdk:s3:<version>`, with `extra` inside its
    /// `<project>`, inheriting its group and version from its parent as the SDK's POMs do.
    fn pom_body(version: &str, extra: &str) -> String {
        formatdoc! {r#"
            <project xmlns="http://maven.apache.org/POM/4.0.0">
              <modelVersion>4.0.0</modelVersion>
              <parent>
                <groupId>software.amazon.awssdk</groupId>
                <artifactId>services</artifactId>
                <version>{version}</version>
              </parent>
              <artifactId>s3</artifactId>
              {extra}
            </project>
        "#}
    }

    /// The POM of `s3` at `version`, in a response that says it was last modified at
    /// `last_modified`.
    fn pom(version: &str, last_modified: &str) -> String {
        ok(
            &format!("last-modified: {last_modified}\r\n"),
            &pom_body(version, ""),
        )
    }

    /// A `<distributionManagement>` that relocates the artifact to another group.
    const RELOCATION: &str = indoc! {"
        <distributionManagement>
          <relocation><groupId>software.amazon.awssdk.v2</groupId></relocation>
        </distributionManagement>
    "};

    fn client_with(
        central: &Central,
        cache: &tempfile::TempDir,
        options: HttpOptions,
    ) -> MavenCentral {
        let http = SharedHttp::new(cache.path(), options).expect("http");
        MavenCentral::with_repository(http, central.repository.clone())
    }

    fn client(central: &Central, cache: &tempfile::TempDir) -> MavenCentral {
        client_with(central, cache, HttpOptions::default())
    }

    fn package() -> PackageId {
        PackageId::new(ToolId("maven"), "software.amazon.awssdk:s3", None)
    }

    /// A version the served metadata lists.
    fn listed() -> Version {
        Version::new("2.59.11")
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

    /// A repository that lists `2.46.6` to `2.59.12` and a snapshot, serves a dated POM for each
    /// release but `2.59.12`, and for `2.40.0`, which its metadata no longer lists.
    fn repository(path: &str) -> String {
        match path {
            "software/amazon/awssdk/s3/maven-metadata.xml" => {
                metadata(&["2.46.6", "2.46.7", "2.59.11", "2.59.12", "2.60.0-SNAPSHOT"])
            }
            "software/amazon/awssdk/s3/2.40.0/s3-2.40.0.pom" => {
                pom("2.40.0", "Fri, 01 May 2026 00:00:00 GMT")
            }
            "software/amazon/awssdk/s3/2.46.6/s3-2.46.6.pom" => {
                pom("2.46.6", "Mon, 01 Jun 2026 00:00:00 GMT")
            }
            "software/amazon/awssdk/s3/2.46.7/s3-2.46.7.pom" => {
                pom("2.46.7", "Tue, 02 Jun 2026 00:00:00 GMT")
            }
            "software/amazon/awssdk/s3/2.59.11/s3-2.59.11.pom" => {
                pom("2.59.11", "Fri, 27 Nov 2026 21:39:13 GMT")
            }
            _ => not_found(),
        }
    }

    /// The metadata decides which versions exist, and each version's own POM dates it (#232).
    #[tokio::test]
    async fn the_metadata_lists_releases_and_their_poms_date_them() {
        let central = serve(repository).await;
        let cache = tempfile::tempdir().expect("cache");

        let releases = client(&central, &cache)
            .releases(&package(), &listed())
            .await
            .expect("releases");

        // The snapshot is left out, every release with a POM carries its upload time, and
        // `2.59.12`, whose POM is missing, stays listed with an unknown age.
        assert_eq!(
            dated(&releases),
            [
                ("2.46.6", Some(at("2026-06-01T00:00:00Z"))),
                ("2.46.7", Some(at("2026-06-02T00:00:00Z"))),
                ("2.59.11", Some(at("2026-11-27T21:39:13Z"))),
                ("2.59.12", None),
            ]
        );
        assert_eq!(
            central.sorted_files(),
            [
                "software/amazon/awssdk/s3/2.46.6/s3-2.46.6.pom",
                "software/amazon/awssdk/s3/2.46.7/s3-2.46.7.pom",
                "software/amazon/awssdk/s3/2.59.11/s3-2.59.11.pom",
                "software/amazon/awssdk/s3/2.59.12/s3-2.59.12.pom",
                "software/amazon/awssdk/s3/maven-metadata.xml",
            ]
        );
    }

    /// An offline run serves the metadata and the POMs' cached `Last-Modified`, and asks the
    /// network for nothing; a POM that was missing online is still undated rather than failing
    /// the listing.
    #[tokio::test]
    async fn an_offline_listing_dates_releases_from_cached_poms() {
        let central = serve(repository).await;
        let cache = tempfile::tempdir().expect("cache");
        let online = client(&central, &cache)
            .releases(&package(), &listed())
            .await
            .expect("online");
        let requests = central.files().len();

        let offline = HttpOptions {
            offline: true,
            ..Default::default()
        };
        let releases = client_with(&central, &cache, offline)
            .releases(&package(), &listed())
            .await
            .expect("offline");

        assert_eq!(dated(&releases), dated(&online));
        assert_eq!(central.files().len(), requests);
    }

    /// The project's pin stays in the listing as the anchor candidates are compared with, even
    /// when the metadata omits it, dated by its own POM.
    #[tokio::test]
    async fn the_pin_stays_listed_when_the_metadata_omits_it() {
        let central = serve(repository).await;
        let cache = tempfile::tempdir().expect("cache");
        let registry = client(&central, &cache);

        let releases = registry
            .releases(&package(), &Version::new("2.40.0"))
            .await
            .expect("releases");
        let listed = registry
            .releases(&package(), &Version::new("2.59.11"))
            .await
            .expect("releases");

        assert!(
            dated(&releases).contains(&("2.40.0", Some(at("2026-05-01T00:00:00Z")))),
            "{:?}",
            dated(&releases)
        );
        // A pin the metadata lists is not added a second time.
        assert_eq!(listed.len(), 4);
    }

    /// An artifact Central has no metadata for is not found.
    #[tokio::test]
    async fn an_artifact_without_metadata_is_not_found() {
        let central = serve(|_| not_found()).await;
        let cache = tempfile::tempdir().expect("cache");

        let error = client(&central, &cache)
            .releases(&package(), &listed())
            .await
            .expect_err("no metadata");

        assert!(matches!(error, CoreError::NotFound(_)), "{error}");
    }

    /// A pin is dated by its own POM alone, without the metadata, and a pin without a POM has
    /// an unknown age.
    #[tokio::test]
    async fn a_pin_is_dated_by_its_own_pom() {
        let central = serve(repository).await;
        let cache = tempfile::tempdir().expect("cache");
        let registry = client(&central, &cache);

        let published = registry
            .published_at(&package(), &Version::new("2.59.11"), &[])
            .await
            .expect("lookup");
        let unlisted = registry
            .published_at(&package(), &Version::new("2.40.0"), &[])
            .await
            .expect("lookup");
        let missing = registry
            .published_at(&package(), &Version::new("2.59.12"), &[])
            .await
            .expect("lookup");

        assert_eq!(published, Some(at("2026-11-27T21:39:13Z")));
        assert_eq!(unlisted, Some(at("2026-05-01T00:00:00Z")));
        assert_eq!(missing, None);
        assert_eq!(
            central.sorted_files(),
            [
                "software/amazon/awssdk/s3/2.40.0/s3-2.40.0.pom",
                "software/amazon/awssdk/s3/2.59.11/s3-2.59.11.pom",
                "software/amazon/awssdk/s3/2.59.12/s3-2.59.12.pom",
            ]
        );
    }

    /// A later run that gets the POM without its date leaves the version undated rather than
    /// dating it from anywhere else.
    #[tokio::test]
    async fn losing_the_pom_date_on_a_later_run_leaves_the_version_undated() {
        let dated_poms = Arc::new(AtomicBool::new(true));
        let serving = dated_poms.clone();
        let central = serve(move |path| {
            if !path.ends_with("maven-metadata.xml") && !serving.load(Ordering::SeqCst) {
                ok("", &pom_body("2.59.11", ""))
            } else {
                repository(path)
            }
        })
        .await;
        let cache = tempfile::tempdir().expect("cache");
        let pin = Version::new("2.59.11");
        let first = client(&central, &cache)
            .published_at(&package(), &pin, &[])
            .await
            .expect("first run");

        // The next run bypasses the cache, as `--fresh` does, and Central drops the header.
        dated_poms.store(false, Ordering::SeqCst);
        let fresh = HttpOptions {
            fresh: true,
            ..Default::default()
        };
        let registry = client_with(&central, &cache, fresh);
        let later = registry
            .published_at(&package(), &pin, &[])
            .await
            .expect("later run");
        let listed = registry
            .releases(&package(), &listed())
            .await
            .expect("releases");

        assert_eq!(first, Some(at("2026-11-27T21:39:13Z")));
        assert_eq!(later, None);
        assert!(
            listed.iter().all(|release| release.published_at.is_none()),
            "{:?}",
            dated(&listed)
        );
    }

    /// Only the POM of exactly the version asked for dates it: a relocation stub, with or
    /// without a `Last-Modified`, and a POM of another version date nothing.
    #[tokio::test]
    async fn only_the_versions_own_pom_dates_it() {
        let central = serve(|path| match path {
            "software/amazon/awssdk/s3/maven-metadata.xml" => {
                metadata(&["2.46.6", "2.46.7", "2.59.11"])
            }
            "software/amazon/awssdk/s3/2.46.6/s3-2.46.6.pom" => ok(
                "last-modified: Mon, 01 Jun 2026 00:00:00 GMT\r\n",
                &pom_body("2.46.6", RELOCATION),
            ),
            "software/amazon/awssdk/s3/2.46.7/s3-2.46.7.pom" => {
                ok("", &pom_body("2.46.7", RELOCATION))
            }
            "software/amazon/awssdk/s3/2.59.11/s3-2.59.11.pom" => {
                pom("2.59.10", "Fri, 27 Nov 2026 21:39:13 GMT")
            }
            _ => not_found(),
        })
        .await;
        let cache = tempfile::tempdir().expect("cache");

        let releases = client(&central, &cache)
            .releases(&package(), &listed())
            .await
            .expect("releases");

        assert_eq!(
            dated(&releases),
            [("2.46.6", None), ("2.46.7", None), ("2.59.11", None)]
        );
    }

    /// A coordinate or version that is not a plain URL path segment, as a malformed lock could
    /// spell one, is never turned into a repository request.
    #[tokio::test]
    async fn a_coordinate_that_is_no_path_segment_is_never_requested() {
        let central = serve(repository).await;
        let cache = tempfile::tempdir().expect("cache");
        let registry = client(&central, &cache);

        let version = registry
            .published_at(&package(), &Version::new("../../2.59.11"), &[])
            .await
            .expect("lookup");
        let group = PackageId::new(ToolId("maven"), "software/../amazon:s3", None);
        let error = registry
            .releases(&group, &listed())
            .await
            .expect_err("a coordinate with a path in it");

        // The odd version is undated and the odd group refused, both without a request.
        assert_eq!(version, None);
        assert!(matches!(error, CoreError::Parse(_)), "{error}");
        assert_eq!(central.files(), Vec::<String>::new());
    }

    /// A POM the repository refuses fails the lookup of a pin and the listing it belongs to,
    /// rather than passing its version off as one of unknown age.
    #[tokio::test]
    async fn a_refused_pom_fails_the_pin_and_the_listing() {
        let central = serve(|path| match path {
            "software/amazon/awssdk/s3/2.59.11/s3-2.59.11.pom" => indoc! {"
                    HTTP/1.1 403 Forbidden\r
                    content-length: 0\r
                    connection: close\r
                    \r
                "}
            .to_string(),
            other => repository(other),
        })
        .await;
        let cache = tempfile::tempdir().expect("cache");
        let registry = client(&central, &cache);

        let pin = registry
            .published_at(&package(), &Version::new("2.59.11"), &[])
            .await
            .expect_err("a refused POM");
        let listing = registry
            .releases(&package(), &listed())
            .await
            .expect_err("a listing with a refused POM");

        assert!(matches!(pin, CoreError::Transient(_)), "{pin}");
        assert!(matches!(listing, CoreError::Transient(_)), "{listing}");
        assert!(listing.to_string().contains("HTTP 403"), "{listing}");
    }

    /// A POM that Central keeps throttling, or keeps failing, past the retry budget fails the
    /// listing with the cause, instead of returning the releases as if that version had no date.
    #[tokio::test]
    async fn a_pom_throttled_past_the_retry_budget_fails_the_listing() {
        for (code, status) in [
            ("429", "429 Too Many Requests"),
            ("503", "503 Service Unavailable"),
        ] {
            let central = serve(move |path| match path {
                "software/amazon/awssdk/s3/2.59.11/s3-2.59.11.pom" => retry_now(status),
                other => repository(other),
            })
            .await;
            let cache = tempfile::tempdir().expect("cache");
            let options = HttpOptions {
                retry_for: std::time::Duration::ZERO,
                ..Default::default()
            };

            let error = client_with(&central, &cache, options)
                .releases(&package(), &listed())
                .await
                .expect_err("a throttled POM");

            // The run reports a transient error naming the POM and Central's last status, after
            // asking for the POM once, since the budget allows no retry.
            assert!(
                matches!(error, CoreError::Transient(_)),
                "{status}: {error}"
            );
            let cause = format!(
                "{}/software/amazon/awssdk/s3/2.59.11/s3-2.59.11.pom: HTTP {code}, and the 0s retry budget does not reach the host's next turn",
                central.repository
            );
            assert!(error.to_string().contains(&cause), "{status}: {error}");
            let throttled = central
                .files()
                .iter()
                .filter(|path| path.ends_with("s3-2.59.11.pom"))
                .count();
            assert_eq!(throttled, 1, "{status}");
        }
    }

    /// Once one POM fails, the listing sends none of the POM requests still waiting for a turn,
    /// so a throttled run stops adding to the load that throttled it.
    #[tokio::test]
    async fn a_failed_pom_stops_the_requests_still_waiting() {
        let central = serve(|path| match path {
            "software/amazon/awssdk/s3/2.46.6/s3-2.46.6.pom" => retry_now("429 Too Many Requests"),
            other => repository(other),
        })
        .await;
        let cache = tempfile::tempdir().expect("cache");
        // One request at a time, so the POMs go out in listing order and the throttled first one
        // fails before any other gets a turn.
        let options = HttpOptions {
            per_host_concurrency: 1,
            retry_for: std::time::Duration::ZERO,
            ..Default::default()
        };

        let error = client_with(&central, &cache, options)
            .releases(&package(), &listed())
            .await
            .expect_err("a throttled POM");

        // Only the metadata and the throttled POM ever reached Central.
        assert!(matches!(error, CoreError::Transient(_)), "{error}");
        assert_eq!(
            central.files(),
            [
                "software/amazon/awssdk/s3/maven-metadata.xml",
                "software/amazon/awssdk/s3/2.46.6/s3-2.46.6.pom",
            ]
        );
    }

    /// A POM that fails ends a long listing at once, while an earlier POM still waits for its
    /// answer, and no POM after it is requested.
    #[tokio::test]
    async fn a_failed_pom_ends_a_long_listing_while_an_earlier_one_is_pending() {
        // More versions than `try_join_all` joins one by one, which reports them in listing
        // order.
        let versions: Vec<String> = (0..40).map(|patch| format!("2.0.{patch}")).collect();
        let listed: Vec<&str> = versions.iter().map(String::as_str).collect();
        let metadata = metadata(&listed);
        let central = serve(move |path| match path {
            "software/amazon/awssdk/s3/maven-metadata.xml" => metadata.clone(),
            "software/amazon/awssdk/s3/2.0.0/s3-2.0.0.pom" => STALL.to_string(),
            "software/amazon/awssdk/s3/2.0.1/s3-2.0.1.pom" => retry_now("429 Too Many Requests"),
            _ => not_found(),
        })
        .await;
        let cache = tempfile::tempdir().expect("cache");
        // Two requests at a time: the stalled first POM holds one, the throttled second the
        // other, and the client's own 30 s request timeout outlasts the test's wait.
        let options = HttpOptions {
            per_host_concurrency: 2,
            retry_for: std::time::Duration::ZERO,
            ..Default::default()
        };

        let registry = client_with(&central, &cache, options);
        let (package, pin) = (package(), Version::new("2.59.11"));
        let listing = registry.releases(&package, &pin);
        let error = tokio::time::timeout(std::time::Duration::from_secs(10), listing)
            .await
            .expect("the listing ends without waiting for the stalled POM")
            .expect_err("a throttled POM");

        // The throttled POM's error comes back, and no POM beyond the two holding a turn was
        // ever requested.
        assert!(matches!(error, CoreError::Transient(_)), "{error}");
        let requested = central.files();
        assert!(
            requested.contains(&"software/amazon/awssdk/s3/2.0.1/s3-2.0.1.pom".to_string()),
            "{requested:?}"
        );
        assert!(
            requested.iter().all(|path| [
                "software/amazon/awssdk/s3/maven-metadata.xml",
                "software/amazon/awssdk/s3/2.0.0/s3-2.0.0.pom",
                "software/amazon/awssdk/s3/2.0.1/s3-2.0.1.pom",
            ]
            .contains(&path.as_str())),
            "{requested:?}"
        );
    }

    /// A snapshot pin, timestamped or not, is never dated and costs no request.
    #[tokio::test]
    async fn a_snapshot_pin_is_never_dated() {
        let central = serve(repository).await;
        let cache = tempfile::tempdir().expect("cache");
        let registry = client(&central, &cache);

        for snapshot in ["2.60.0-SNAPSHOT", "2.60.0-20261127.213913-1"] {
            let published = registry
                .published_at(&package(), &Version::new(snapshot), &[])
                .await
                .expect("lookup");
            assert_eq!(published, None, "{snapshot}");
        }
        assert_eq!(central.files(), Vec::<String>::new());
    }
}
