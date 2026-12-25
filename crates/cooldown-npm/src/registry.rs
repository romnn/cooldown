//! The npm registry client: the full version list and per-version publish times from
//! the package document at `registry.npmjs.org/<pkg>`. npm serves one tarball per version (no
//! per-file split like PyPI), and the document's `time` map gives each version's publish instant.

use cooldown_core::{
    ArtifactId, CoreError, Dependency, FetchBatch, PackageId, RawRelease, Version,
};
use cooldown_registry::{Listing, SharedHttp, ttl};
use jiff::Timestamp;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::OnceCell;

const DEFAULT_BASE: &str = "https://registry.npmjs.org";

/// The registry name used to tag npm-sourced [`PackageId`]s. Shared by every npm-compatible tool
/// (npm, pnpm, yarn, bun) since they all resolve from the same index.
pub const NPM: &str = "npm";

/// A client for the [npm registry].
///
/// It fetches the package document (the full version list plus the `time` map) and derives each
/// release's publish instant from `time[version]`. HTTP is shared and cached via [`SharedHttp`];
/// publish times pass through the store's monotonic guard so a version's recorded time never moves
/// backwards across runs.
///
/// [npm registry]: https://github.com/npm/registry/blob/main/docs/REGISTRY-API.md
#[derive(Clone)]
pub struct NpmRegistry {
    http: SharedHttp,
    base: String,
    revalidate_listings: bool,
}

/// The slice of the npm package document we consume.
///
/// `versions` is the authoritative list of INSTALLABLE versions (its keys); `time` maps each version
/// to its ISO-8601 publish instant. The two diverge: a version that has been **unpublished** is removed
/// from `versions` but its timestamp LINGERS in `time` (npm never prunes the `time` map). So the
/// version list must come from `versions` — sourcing it from `time` would propose an unpublished
/// version the package manager cannot fetch (e.g. the unpublished `colors` 1.4.1/1.4.2), which then
/// fails the whole joint resolve.
/// Of the heavy per-version metadata only the file's hashes are kept.
#[derive(serde::Deserialize)]
struct Doc {
    #[serde(default)]
    versions: HashMap<String, VersionDoc>,
    #[serde(default)]
    time: HashMap<String, String>,
    /// The registry's mutable tag → version pointers. Only `latest` is consumed: it is what a bare
    /// `npm install <pkg>` resolves to under npm's default `tag` configuration, i.e. the
    /// maintainer's own "this is current" declaration. (npm can still land below the tag — a
    /// reconfigured `tag`, or `--engine-strict` picking an engine-compatible older version — so
    /// the tag is a ceiling on adoption here, never a resolution promise.)
    #[serde(rename = "dist-tags", default)]
    dist_tags: HashMap<String, String>,
}

/// The slice of one version's metadata we consume.
#[derive(serde::Deserialize)]
struct VersionDoc {
    #[serde(default)]
    dist: Dist,
}

/// What [`copy_artifact`] adds to the hashes of a copy that comes from the public registry.
const FROM_NPMJS: &str = "registry.npmjs.org";

/// The artifact of a copy a lock records with `integrity`, a list of hashes separated by spaces,
/// and whether its record says that it comes from the public registry.
pub(crate) fn copy_artifact(integrity: &str, from_npmjs: bool) -> ArtifactId {
    ArtifactId(if from_npmjs {
        format!("{integrity} {FROM_NPMJS}")
    } else {
        integrity.to_string()
    })
}

/// The hashes the registry lists for a version's one file.
#[derive(Default, serde::Deserialize)]
struct Dist {
    /// The [subresource integrity] of the file, SHA-512 for every release published since 2017.
    ///
    /// [subresource integrity]: https://www.w3.org/TR/SRI/
    integrity: Option<String>,
    /// The hexadecimal SHA-1 of the file.
    shasum: Option<String>,
}

impl Dist {
    /// Whether `integrity`, as a lock records it, names this file by any of its hashes.
    ///
    /// Deno and Yarn Classic record the hexadecimal SHA-1 where the registry lists nothing newer.
    fn matches(&self, integrity: &str) -> bool {
        integrity.split_whitespace().any(|recorded| {
            self.integrity.as_deref() == Some(recorded)
                || self.shasum.as_deref() == Some(recorded)
                || (recorded.starts_with("sha1-")
                    && self.shasum.as_deref().and_then(sha1_integrity).as_deref() == Some(recorded))
        })
    }
}

/// The subresource integrity of the hexadecimal SHA-1 `shasum`, which older locks record.
fn sha1_integrity(shasum: &str) -> Option<String> {
    use base64::Engine as _;
    let bytes = (0..shasum.len())
        .step_by(2)
        .map(|start| u8::from_str_radix(shasum.get(start..start + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some(format!("sha1-{encoded}"))
}

impl Doc {
    /// Whether `artifacts`, the integrities a lock records for its copies of `version`, all name
    /// the file this registry serves.
    ///
    /// A copy whose file differs comes from another registry's package of the same name.
    /// An unpublished version lists no file any more, so there the lock has to show that the copy
    /// comes from here ([`copy_artifact`]).
    fn serves(&self, version: &Version, artifacts: &[ArtifactId]) -> bool {
        let release = self.versions.get(version.as_str());
        artifacts.iter().all(|ArtifactId(copy)| match release {
            Some(release) => release.dist.matches(copy),
            None => copy.split_whitespace().any(|part| part == FROM_NPMJS),
        })
    }
}

/// The slice of one npm package document the adapters consume: the installable releases plus the
/// version the mutable `latest` dist-tag names.
///
/// `latest_tag` is `None` when the registry serves no `latest` tag (a private mirror that strips
/// tags); the adapter then applies no dist-tag ceiling. The tag names a version that should be in
/// `releases`, but that is not guaranteed here — consumers must fail open when it is absent.
pub struct NpmPackument {
    /// The installable releases (see [`NpmRegistry`] for the `versions`-vs-`time` rule).
    pub releases: Vec<RawRelease>,
    /// The version string the `latest` dist-tag names, if the registry serves one.
    pub latest_tag: Option<String>,
}

/// One installable release of a package doc.
struct InstallableRelease<'a> {
    /// The version string — a key of the document's `versions` map.
    version: &'a str,
    /// The publish instant from the document's `time` map, when present and parseable.
    published_at: Option<Timestamp>,
}

/// The INSTALLABLE releases of a package doc: each `versions` key paired with its publish instant from
/// `time`. A version present only in `time` — an unpublished version npm never pruned from the `time`
/// map — is excluded, so cooldown never proposes a version the package manager cannot fetch.
fn installable_releases(doc: &Doc) -> impl Iterator<Item = InstallableRelease<'_>> {
    doc.versions.keys().map(|vers| {
        let when = doc
            .time
            .get(vers)
            .and_then(|when| when.parse::<Timestamp>().ok());
        InstallableRelease {
            version: vers,
            published_at: when,
        }
    })
}

impl NpmRegistry {
    /// Creates a client against the public npm registry (`https://registry.npmjs.org`).
    #[must_use]
    pub fn new(http: SharedHttp) -> Self {
        NpmRegistry {
            http,
            base: DEFAULT_BASE.to_string(),
            revalidate_listings: false,
        }
    }

    /// Makes every package-document fetch revalidate its cached copy against the registry (a
    /// conditional request the registry answers `304` when nothing changed) instead of trusting
    /// the listing TTL. Version-adopting runs that honor the `latest` dist-tag ceiling need this:
    /// the tag is mutable, and a cached copy up to an hour stale could otherwise authorize
    /// adopting a release the maintainer has since retagged below (`latest: 17 → 16`). Read-only
    /// commands keep the TTL — bounded staleness is acceptable where nothing is adopted. On a
    /// network failure the stale cached copy still serves (an outage must not hard-fail every
    /// run); the freshness guarantee applies to reachable registries.
    #[must_use]
    pub fn with_listing_revalidation(mut self, revalidate: bool) -> Self {
        self.revalidate_listings = revalidate;
        self
    }

    /// The directory the shared HTTP client caches responses in.
    pub(crate) fn cache_dir(&self) -> &std::path::Path {
        self.http.cache_dir()
    }

    /// Whether the run is `--offline`, which the package managers cooldown drives must honor too.
    pub(crate) fn offline(&self) -> bool {
        self.http.options().offline
    }

    /// The cache TTL for package-document fetches: zero (always revalidate) when
    /// [`Self::with_listing_revalidation`] enabled it, the shared listing TTL otherwise.
    fn listing_ttl(&self) -> Duration {
        if self.revalidate_listings {
            Duration::ZERO
        } else {
            ttl::LISTING
        }
    }

    /// Returns this registry's name, [`NPM`], for tagging [`PackageId`]s.
    #[must_use]
    pub fn registry_name(&self) -> String {
        NPM.to_string()
    }

    fn guard(&self, name: &str, vers: &str, t: Option<Timestamp>) -> Option<Timestamp> {
        let t = t?;
        Some(
            self.http
                .publish_store()
                .guard(&format!("npm|{name}@{vers}"), t)
                .effective,
        )
    }

    /// The package-document URL. A scoped name (`@scope/pkg`) keeps its leading `@` but the
    /// separating slash is percent-encoded, as the registry expects.
    fn doc_url(&self, name: &str) -> String {
        format!(
            "{}/{}",
            self.base.trim_end_matches('/'),
            name.replace('/', "%2f")
        )
    }

    /// Fetches and parses the package document, from a cached copy up to `ttl` old, returning
    /// `None` on a 404 so callers can decide whether an absent package is a hard error (release
    /// listing) or simply unknown (publish-time lookup).
    async fn get_doc(
        &self,
        name: &str,
        ttl: Duration,
    ) -> Result<Option<Listing<Arc<Doc>>>, CoreError> {
        let url = self.doc_url(name);
        let (resp, deferred) = self.http.get_deferred(&url, ttl).await?;
        let doc = if resp.is_not_found() {
            Ok(None)
        } else if !resp.is_success() {
            Err(CoreError::transient(format!("{url}: HTTP {}", resp.status)))
        } else {
            serde_json::from_str(&resp.body)
                .map(|doc| {
                    Some(Listing {
                        contents: Arc::new(doc),
                        answered: resp.answered,
                        stale: resp.stale,
                    })
                })
                .map_err(|e| CoreError::Parse(format!("{name}: {e}")))
        };
        // A compact trace leaves out a decoded document's bytes, often megabytes per package,
        // because its evaluations carry the releases read from it.
        // A body that did not decode to a document keeps its bytes, to show why.
        if let Some(deferred) = deferred {
            deferred.record(resp.body.as_bytes(), matches!(doc, Ok(Some(_))));
        }
        doc
    }

    /// The package document that lists the `locked` version, unless the registry never published
    /// it, read once for every copy of the package in `batch`.
    ///
    /// The copies a cached document lacks share one more fetch, which asks the registry.
    /// An unpublished version stays listed by its publish time.
    async fn doc_listing(
        &self,
        name: &str,
        locked: &Version,
        batch: Option<&FetchBatch>,
    ) -> Result<Option<Arc<Doc>>, CoreError> {
        let locked = locked.as_str();
        let lists =
            |doc: &Arc<Doc>| doc.versions.contains_key(locked) || doc.time.contains_key(locked);
        let fetch = |ttl| self.batch_doc(name, ttl, batch);
        self.http
            .listing_with(&self.doc_url(name), self.listing_ttl(), fetch, lists)
            .await
    }

    /// Fetches the package document as [`get_doc`](Self::get_doc) does, once per `batch` and
    /// `ttl`.
    ///
    /// Every copy of the package that the batch reads gets the outcome of that one fetch, success
    /// or failure, just as one fetch serves every version of a package.
    /// A failure that cannot be handed to each copy unchanged is not kept, so the next copy
    /// fetches on its own.
    /// Without a batch, each call fetches.
    async fn batch_doc(
        &self,
        name: &str,
        ttl: Duration,
        batch: Option<&FetchBatch>,
    ) -> Result<Option<Listing<Arc<Doc>>>, CoreError> {
        let key = format!("npm package document {} {ttl:?}", self.doc_url(name));
        let Some(cell) = batch.and_then(|batch| batch.entry(&key, OnceCell::<BatchDoc>::new))
        else {
            return self.get_doc(name, ttl).await;
        };
        let outcome = cell
            .get_or_try_init(|| async {
                match self.get_doc(name, ttl).await {
                    Ok(doc) => Ok(Ok(doc)),
                    Err(error) => DocFailure::of(&error).map(Err).ok_or(error),
                }
            })
            .await?;
        outcome.clone().map_err(CoreError::from)
    }

    /// Returns the guarded publish instant of `version` from the package document, read once per
    /// `batch`, or `None` when the package or its publish time is unknown, or when this registry
    /// does not serve one of the locked `artifacts`.
    pub(crate) async fn locked_published_at(
        &self,
        pkg: &PackageId,
        version: &Version,
        artifacts: &[ArtifactId],
        batch: Option<&FetchBatch>,
    ) -> Result<Option<Timestamp>, CoreError> {
        let Some(doc) = self.doc_listing(&pkg.name, version, batch).await? else {
            return Ok(None);
        };
        if !doc.serves(version, artifacts) {
            return Ok(None);
        }
        Ok(self.guard(
            &pkg.name,
            version.as_str(),
            doc.time
                .get(version.as_str())
                .and_then(|s| s.parse::<Timestamp>().ok()),
        ))
    }
}

/// A package-document fetch outcome that the copies of one batch share.
type BatchDoc = Result<Option<Listing<Arc<Doc>>>, DocFailure>;

/// A failed package-document fetch, in a form every copy that reads the document in one batch can
/// receive as the same [`CoreError`].
#[derive(Clone)]
enum DocFailure {
    Transient(String),
    Parse(String),
    OfflineMiss(String),
}

impl DocFailure {
    /// Returns the shareable form of `error`, or `None` for a kind of error the document fetch does
    /// not produce, which is then not shared.
    fn of(error: &CoreError) -> Option<Self> {
        match error {
            CoreError::Transient(source) => Some(Self::Transient(source.to_string())),
            CoreError::Parse(message) => Some(Self::Parse(message.clone())),
            CoreError::OfflineMiss(message) => Some(Self::OfflineMiss(message.clone())),
            _ => None,
        }
    }
}

impl From<DocFailure> for CoreError {
    fn from(failure: DocFailure) -> Self {
        match failure {
            DocFailure::Transient(message) => CoreError::transient(message),
            DocFailure::Parse(message) => CoreError::Parse(message),
            DocFailure::OfflineMiss(message) => CoreError::OfflineMiss(message),
        }
    }
}

impl NpmRegistry {
    /// Fetches the package document of `locked` and returns both the installable releases and the
    /// version the `latest` dist-tag names — one HTTP round-trip for the two package-level facts
    /// adapters need.
    ///
    /// There are no releases when this registry does not serve a locked artifact, since they are
    /// another package's then.
    ///
    /// The document is read once per `batch`, so every locked copy of the package in one batch
    /// shares a single fetch.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::NotFound`] for an unknown package, or the underlying transport/parse
    /// error.
    pub async fn packument(
        &self,
        locked: &Dependency,
        batch: Option<&FetchBatch>,
    ) -> Result<NpmPackument, CoreError> {
        let name = &locked.package.name;
        let Some(doc) = self.doc_listing(name, &locked.current, batch).await? else {
            return Err(CoreError::NotFound(name.clone()));
        };
        if !doc.serves(&locked.current, &locked.artifacts) {
            return Ok(NpmPackument {
                releases: Vec::new(),
                latest_tag: None,
            });
        }
        let releases = installable_releases(&doc)
            .map(|release| {
                let published_at = self.guard(name, release.version, release.published_at);
                RawRelease {
                    version: Version::new(release.version.to_string()),
                    published_at,
                    yanked: false,
                    artifacts: Vec::new(),
                }
            })
            .collect();
        Ok(NpmPackument {
            releases,
            latest_tag: doc.dist_tags.get("latest").cloned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Doc;
    use indoc::{formatdoc, indoc};

    /// A version unpublished from the registry is removed from `versions` but its timestamp lingers in
    /// `time`. The release list must come from `versions` so cooldown never proposes the unpublished
    /// version — the `colors` 1.4.1/1.4.2 case that otherwise fails the whole joint resolve.
    #[test]
    fn unpublished_versions_lingering_in_time_are_excluded() {
        let doc: Doc = serde_json::from_str(indoc! {r#"
                {
                    "versions": {
                        "1.3.0": { "name": "colors", "version": "1.3.0" },
                        "1.4.0": { "name": "colors", "version": "1.4.0" }
                    },
                    "time": {
                        "created": "2014-01-01T00:00:00.000Z",
                        "modified": "2022-01-09T00:00:00.000Z",
                        "1.3.0": "2018-01-01T00:00:00.000Z",
                        "1.4.0": "2020-04-30T00:00:00.000Z",
                        "1.4.1": "2022-01-08T00:00:00.000Z",
                        "1.4.2": "2022-01-09T00:00:00.000Z"
                    }
                }"#})
        .expect("parse doc");

        let mut versions: Vec<&str> = super::installable_releases(&doc)
            .map(|release| release.version)
            .collect();
        versions.sort_unstable();
        // Only the two versions still in `versions`; the unpublished 1.4.1/1.4.2 (time-only) are gone.
        assert_eq!(versions, vec!["1.3.0", "1.4.0"]);

        // The kept versions carry their publish instant from `time`.
        let with_time = super::installable_releases(&doc)
            .filter(|release| release.published_at.is_some())
            .count();
        assert_eq!(with_time, 2);
    }

    /// The `latest` dist-tag is parsed from the same document (the fumadocs-core shape: `latest`
    /// deliberately below the semver-max `17.0.0`); a document without `dist-tags` parses too and
    /// simply yields no tag, so the adapter applies no ceiling.
    #[test]
    fn dist_tag_latest_is_parsed_and_optional() {
        let doc: Doc = serde_json::from_str(indoc::indoc! {r#"{
            "dist-tags": { "latest": "16.13.0", "next": "17.0.0" },
            "versions": {
                "16.13.0": { "name": "fumadocs-core", "version": "16.13.0" },
                "17.0.0": { "name": "fumadocs-core", "version": "17.0.0" }
            },
            "time": {}
        }"#})
        .expect("parse doc");
        assert_eq!(
            doc.dist_tags.get("latest").map(String::as_str),
            Some("16.13.0")
        );

        let bare: Doc = serde_json::from_str(r#"{ "versions": {}, "time": {} }"#).expect("parse");
        assert!(!bare.dist_tags.contains_key("latest"));
    }

    /// A minimal one-thread HTTP server whose packument's `latest` tag flips after the first
    /// request — the maintainer's downward retag, reproduced deterministically.
    fn serve_retagging_packument() -> String {
        use std::io::{Read as _, Write as _};

        fn doc(latest: &str) -> String {
            format!(
                r#"{{"dist-tags":{{"latest":"{latest}"}},"versions":{{"16.0.0":{{}},"17.0.0":{{}}}},"time":{{"16.0.0":"2025-01-01T00:00:00.000Z","17.0.0":"2025-02-01T00:00:00.000Z"}}}}"#
            )
        }

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let base = format!("http://{}", listener.local_addr().expect("server addr"));
        std::thread::spawn(move || {
            for (hits, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = if hits == 0 {
                    doc("17.0.0")
                } else {
                    doc("16.0.0")
                };
                let response = formatdoc! {"
                    HTTP/1.1 200 OK\r
                    content-type: application/json\r
                    content-length: {}\r
                    connection: close\r
                    \r
                    {body}", body.len()};
                let _ = stream.write_all(response.as_bytes());
            }
        });
        base
    }

    /// The mutable-tag staleness trap, deterministically: `latest: 17 → 16` while the cached copy
    /// is still within the listing TTL. The read-only default keeps serving the cached tag
    /// (bounded staleness); a version-adopting run with listing revalidation must see the
    /// registry's *current* tag, so the demoted 17 can no longer be authorized by a stale cache.
    #[tokio::test]
    async fn listing_revalidation_sees_a_downward_retag_within_the_ttl() {
        use super::NpmRegistry;
        use cooldown_registry::SharedHttp;

        let base = serve_retagging_packument();
        let dir = tempfile::tempdir().expect("tempdir");
        let http = SharedHttp::new(dir.path(), cooldown_registry::HttpOptions::default())
            .expect("shared http");
        let package = copy("16.0.0");

        let cached = NpmRegistry {
            http: http.clone(),
            base: base.clone(),
            revalidate_listings: false,
        };
        let first = cached.packument(&package, None).await.expect("first fetch");
        assert_eq!(first.latest_tag.as_deref(), Some("17.0.0"));

        // Within the TTL the cached copy still answers — the registry is not consulted, so the
        // downward retag is invisible to the read-only default.
        let second = cached
            .packument(&package, None)
            .await
            .expect("cached fetch");
        assert_eq!(second.latest_tag.as_deref(), Some("17.0.0"));

        // The version-adopting configuration revalidates and sees the retag.
        let revalidating = cached.clone().with_listing_revalidation(true);
        let live = revalidating
            .packument(&package, None)
            .await
            .expect("revalidated");
        assert_eq!(live.latest_tag.as_deref(), Some("16.0.0"));
    }

    /// A loopback registry that answers each request with what `reply` returns for the zero-based
    /// request number, dropping the connection on `None`, and counts the requests.
    fn serve_counting(
        reply: impl Fn(usize) -> Option<String> + Send + 'static,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read as _, Write as _};
        use std::sync::atomic::Ordering;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let base = format!("http://{}", listener.local_addr().expect("server addr"));
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let hit = counter.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                if let Some(body) = reply(hit) {
                    let response = formatdoc! {"
                        HTTP/1.1 200 OK\r
                        content-type: application/json\r
                        content-length: {}\r
                        connection: close\r
                        \r
                        {body}", body.len()};
                    let _ = stream.write_all(response.as_bytes());
                }
            }
        });
        (base, hits)
    }

    const LEFT_PAD: &str = r#"{"dist-tags":{"latest":"17.0.0"},"versions":{"16.0.0":{},"17.0.0":{}},"time":{"16.0.0":"2025-01-01T00:00:00.000Z","17.0.0":"2025-02-01T00:00:00.000Z"}}"#;

    /// An npm adapter that revalidates every package document against the registry at `base`, as
    /// a version-adopting run does.
    fn revalidating_tool(
        base: String,
        cache: &tempfile::TempDir,
    ) -> crate::tool::NpmTool<crate::lock::Npm> {
        let http = cooldown_registry::SharedHttp::new(
            cache.path(),
            cooldown_registry::HttpOptions::default(),
        )
        .expect("shared http");
        crate::tool::NpmTool::new(super::NpmRegistry {
            http,
            base,
            revalidate_listings: true,
        })
    }

    fn project(root: &str) -> cooldown_core::Project {
        let root = camino::Utf8PathBuf::from(root);
        cooldown_core::Project {
            manifest: root.join("package.json"),
            root,
            kind: cooldown_core::ToolId("npm"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        }
    }

    /// A locked copy of `left-pad` at `version`.
    fn copy(version: &str) -> cooldown_core::Dependency {
        cooldown_core::Dependency {
            package: cooldown_core::PackageId::new(
                cooldown_core::ToolId("npm"),
                "left-pad".to_string(),
                Some(super::NPM.to_string()),
            ),
            advisory_identity: None,
            current: cooldown_core::Version::new(version),
            current_quality: cooldown_core::ReleaseQuality::Stable,
            direct: false,
            artifacts: Vec::new(),
            graph_floor: None,
            graph_ceiling: None,
            declared_bound: None,
            members: Vec::new(),
            pinned: false,
            hold_edges: Vec::new(),
        }
    }

    fn hits(counter: &std::sync::atomic::AtomicUsize) -> usize {
        counter.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The locked copies and candidate reads of one package in a batch share one document fetch
    /// and each read its own version from it; a later batch revalidates again, and a fetch
    /// outside any batch fetches on its own.
    #[tokio::test]
    async fn a_batch_reads_each_package_document_once() {
        use cooldown_core::{CandidateScope, FetchBatch, FetchContext, ReleaseFetcher as _};

        let (base, counter) = serve_counting(|_| Some(LEFT_PAD.to_string()));
        let cache = tempfile::tempdir().expect("tempdir");
        let tool = revalidating_tool(base, &cache);
        let project = project("/repo");
        let outside = FetchContext {
            project: &project,
            artifacts: cooldown_core::ArtifactScope::Environment,
            batch: None,
        };
        let (old, new) = (copy("16.0.0"), copy("17.0.0"));

        for batch_number in 1..=2 {
            let batch = FetchBatch::default();
            let fetch = outside.in_batch(&batch);
            let (old_locked, new_locked, candidates) = tokio::join!(
                tool.locked_release(&old, &fetch),
                tool.locked_release(&new, &fetch),
                tool.releases(&old, &fetch, CandidateScope::AllowCrossMajor),
            );

            // One request per batch served both locked copies and the candidate read.
            assert_eq!(hits(&counter), batch_number);
            assert_eq!(
                old_locked.expect("locked 16").published_at,
                Some("2025-01-01T00:00:00Z".parse().expect("timestamp"))
            );
            assert_eq!(
                new_locked.expect("locked 17").published_at,
                Some("2025-02-01T00:00:00Z".parse().expect("timestamp"))
            );
            assert_eq!(candidates.expect("candidates").len(), 2);
        }

        // Without a batch, every read revalidates on its own.
        tool.locked_release(&old, &outside)
            .await
            .expect("locked 16");
        tool.locked_release(&new, &outside)
            .await
            .expect("locked 17");
        assert_eq!(hits(&counter), 4);
    }

    /// The copies a cached document lacks share one request, and a document the registry has just
    /// answered with is not asked for again.
    #[tokio::test]
    async fn a_batch_asks_once_for_the_copies_the_cached_document_lacks() {
        use cooldown_core::{CandidateScope, FetchBatch, FetchContext, ReleaseFetcher as _};

        let (base, counter) = serve_counting(|_| Some(LEFT_PAD.to_string()));
        let cache = tempfile::tempdir().expect("tempdir");
        let project = project("/repo");
        for (revalidate_listings, expected) in [(false, 2), (true, 3)] {
            let http = cooldown_registry::SharedHttp::new(
                cache.path(),
                cooldown_registry::HttpOptions::default(),
            )
            .expect("shared http");
            let tool = crate::tool::NpmTool::<crate::lock::Npm>::new(super::NpmRegistry {
                http,
                base: base.clone(),
                revalidate_listings,
            });
            let outside = FetchContext {
                project: &project,
                artifacts: cooldown_core::ArtifactScope::Environment,
                batch: None,
            };
            if !revalidate_listings {
                // The copy that the run finds in the cache.
                let warm = tool.locked_release(&copy("16.0.0"), &outside).await;
                assert!(warm.expect("locked 16").published_at.is_some());
            }

            let batch = FetchBatch::default();
            let fetch = outside.in_batch(&batch);
            let (newer, newest) = (copy("18.0.0"), copy("19.0.0"));
            let (newer_locked, newest_locked, candidates) = tokio::join!(
                tool.locked_release(&newer, &fetch),
                tool.locked_release(&newest, &fetch),
                tool.releases(&newer, &fetch, CandidateScope::AllowCrossMajor),
            );

            assert_eq!(newer_locked.expect("locked 18").published_at, None);
            assert_eq!(newest_locked.expect("locked 19").published_at, None);
            assert_eq!(candidates.expect("candidates").len(), 2);
            assert_eq!(hits(&counter), expected);
        }
    }

    /// A locked file the public registry does not serve belongs to another registry's package of
    /// the same name, so the public release gives it neither an age nor a version to move to,
    /// while a mirror's copy of the public file is the public release.
    #[tokio::test]
    async fn only_a_copy_of_the_public_file_is_judged_by_the_public_release() {
        use cooldown_core::{ArtifactId, CandidateScope, FetchContext, ReleaseFetcher as _};

        let document = indoc! {r#"{
            "versions": {
                "16.0.0": { "dist": {
                    "integrity": "sha512-public",
                    "shasum": "78203a4d1c328ae1d86dca6460e369b57f4055ae"
                } },
                "17.0.0": { "dist": { "integrity": "sha512-newer" } }
            },
            "time": {
                "15.0.0": "2024-01-01T00:00:00.000Z",
                "16.0.0": "2025-01-01T00:00:00.000Z",
                "17.0.0": "2025-02-01T00:00:00.000Z"
            }
        }"#};
        let (base, _) = serve_counting(|_| Some(document.to_string()));
        let cache = tempfile::tempdir().expect("tempdir");
        let tool = revalidating_tool(base, &cache);
        let project = project("/repo");
        let fetch = FetchContext {
            project: &project,
            artifacts: cooldown_core::ArtifactScope::Environment,
            batch: None,
        };
        let locked = |version: &str, integrities: &[&str]| cooldown_core::Dependency {
            artifacts: integrities
                .iter()
                .map(|integrity| ArtifactId((*integrity).to_string()))
                .collect(),
            ..copy(version)
        };
        let public_date = Some("2025-01-01T00:00:00Z".parse().expect("timestamp"));
        let cases = [
            ("16.0.0", &["sha512-public"][..], public_date),
            // The SHA-1 an older lock records, and one entry recording both
            (
                "16.0.0",
                &["sha1-eCA6TRwyiuHYbcpkYONptX9AVa4="],
                public_date,
            ),
            ("16.0.0", &["sha1-other sha512-public"], public_date),
            (
                "16.0.0",
                &["78203a4d1c328ae1d86dca6460e369b57f4055ae"],
                public_date,
            ),
            // A private package, alone and beside a copy of the public one
            ("16.0.0", &["sha512-private"], None),
            ("16.0.0", &["sha512-public", "sha512-private"], None),
        ];

        for (version, integrities, published_at) in cases {
            let dep = locked(version, integrities);
            let release = tool.locked_release(&dep, &fetch).await.expect("locked");
            assert_eq!(release.published_at, published_at, "{integrities:?}");
            let candidates = tool
                .releases(&dep, &fetch, CandidateScope::AllowCrossMajor)
                .await
                .expect("candidates");
            assert_eq!(
                candidates.is_empty(),
                published_at.is_none(),
                "{integrities:?}"
            );
        }

        // The registry keeps the date of an unpublished version, but no file to compare with, so
        // only a copy whose record names the registry has it.
        let public = super::copy_artifact("sha512-gone", true);
        for (artifact, published_at) in [
            (public.0.as_str(), Some("2024-01-01T00:00:00Z")),
            ("sha512-gone", None),
        ] {
            let unpublished = tool
                .locked_release(&locked("15.0.0", &[artifact]), &fetch)
                .await
                .expect("locked");
            assert_eq!(
                unpublished
                    .published_at
                    .map(|time| time.to_string())
                    .as_deref(),
                published_at
            );
        }
    }

    /// A batch fetches a failing document once too: every copy receives the same error instead of
    /// each trying again.
    #[tokio::test]
    async fn a_batch_shares_a_failed_document_fetch() {
        use cooldown_core::{CoreError, FetchBatch, FetchContext, ReleaseFetcher as _};

        // Every connection is dropped unanswered, a registry outage with no cached copy.
        let (base, counter) = serve_counting(|_| None);
        let cache = tempfile::tempdir().expect("tempdir");
        let tool = revalidating_tool(base, &cache);
        let project = project("/repo");
        let batch = FetchBatch::default();
        let fetch = FetchContext {
            project: &project,
            artifacts: cooldown_core::ArtifactScope::Environment,
            batch: Some(&batch),
        };

        let (old, new, newest) = (copy("16.0.0"), copy("17.0.0"), copy("18.0.0"));
        let (old, new, newest) = tokio::join!(
            tool.locked_release(&old, &fetch),
            tool.locked_release(&new, &fetch),
            tool.locked_release(&newest, &fetch),
        );

        // One fetch made its attempt and its single transport retry, and all three copies
        // received its transient error.
        assert_eq!(hits(&counter), 2);
        for result in [old, new, newest] {
            std::assert_matches!(result, Err(CoreError::Transient(_)));
        }
    }
}
