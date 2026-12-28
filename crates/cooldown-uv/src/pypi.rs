//! Python indexes for [`PackageRegistry`]. The `PyPI` JSON API gives per-file upload times
//! (`upload_time_iso_8601`). A release has several files (wheels per platform + an sdist), each
//! with its own time; the release time is the newest, but `None` if any file lacks one.

use crate::artifact::{
    artifact_id_from_filename, newest_or_none, offers_every, published_at_for_artifacts,
};
use crate::version::same_version;
use async_trait::async_trait;
use cooldown_core::{
    ArtifactId, CoreError, PackageId, PackageRegistry, RawArtifact, RawRelease, Version,
};
use cooldown_registry::{SharedHttp, ttl};
use jiff::Timestamp;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

const DEFAULT_BASE: &str = "https://pypi.org";

/// The registry name used to tag PyPI-sourced [`PackageId`]s.
pub const PYPI: &str = "pypi";

/// Whether `index_url` is the canonical PyPI index — the registry behind OSV's `PyPI` ecosystem.
///
/// A package resolved from any other index (a private registry, a devpi proxy, even a plain
/// PyPI mirror) merely *shares a name* with the pypi.org package an OSV document describes, and
/// a mirror is indistinguishable from a shadowing private index. Advisory data may only loosen
/// policy, so unproven origin gets no advisory identity at all.
#[must_use]
pub fn is_pypi_index(index_url: &str) -> bool {
    let url = index_url.trim_end_matches('/');
    url.eq_ignore_ascii_case("https://pypi.org/simple")
        || url.eq_ignore_ascii_case("https://pypi.python.org/simple")
}

/// Reads the [PyPI JSON API] or the Simple API of a different locked index.
///
/// It fetches the full version list and, per release, the newest per-file upload
/// time (PyPI's PEP 700 `upload_time_iso_8601`). HTTP is shared and cached via
/// [`SharedHttp`].
///
/// [PyPI JSON API]: https://docs.pypi.org/api/json/
#[derive(Clone)]
pub struct PyPi {
    pub(crate) http: SharedHttp,
    base: String,
    /// The indexes that gave no dated releases, so that PyPI answered for their packages.
    pub(crate) undated: Arc<parking_lot::Mutex<BTreeSet<String>>>,
}

#[derive(serde::Deserialize)]
struct PyFile {
    #[serde(default)]
    filename: Option<String>,
    #[serde(default, rename = "upload_time_iso_8601")]
    upload_time: Option<String>,
    #[serde(default)]
    yanked: bool,
}

#[derive(serde::Deserialize)]
struct AllJson {
    #[serde(default)]
    releases: HashMap<String, Vec<PyFile>>,
}

#[derive(serde::Deserialize)]
struct VersionJson {
    #[serde(default)]
    urls: Vec<PyFile>,
}

/// The `info` block of a release document, read for the release's declared requirements.
#[derive(serde::Deserialize)]
struct VersionInfoJson {
    #[serde(default)]
    info: VersionInfo,
}

#[derive(Default, serde::Deserialize)]
struct VersionInfo {
    /// PyPI serializes an absent requirement list as `null`, which is "unknown", not "none".
    #[serde(default)]
    requires_dist: Option<Vec<String>>,
}

fn all_yanked(files: &[PyFile]) -> bool {
    !files.is_empty() && files.iter().all(|f| f.yanked)
}

fn raw_artifacts(files: &[PyFile]) -> Vec<RawArtifact> {
    files
        .iter()
        .filter_map(|file| {
            let id = file.filename.as_deref().map(artifact_id_from_filename)?;
            Some(RawArtifact {
                id,
                published_at: file
                    .upload_time
                    .as_deref()
                    .and_then(|value| value.parse::<Timestamp>().ok()),
                markers: Vec::new(),
            })
        })
        .collect()
}

fn file_upload_times(files: &[PyFile]) -> impl Iterator<Item = Option<Timestamp>> + '_ {
    files.iter().map(|file| {
        file.upload_time
            .as_deref()
            .and_then(|value| value.parse::<Timestamp>().ok())
    })
}

impl PyPi {
    /// Creates a client against the public PyPI instance (`https://pypi.org`).
    #[must_use]
    pub fn new(http: SharedHttp) -> Self {
        PyPi {
            http,
            undated: Arc::default(),
            base: DEFAULT_BASE.to_string(),
        }
    }

    /// Returns the directory the client caches responses in, which adapters may also use for
    /// scratch state of their own.
    #[must_use]
    pub fn cache_dir(&self) -> &std::path::Path {
        self.http.cache_dir()
    }

    /// Returns this registry's name, [`PYPI`], for tagging [`PackageId`]s.
    #[must_use]
    pub fn registry_name(&self) -> String {
        PYPI.to_string()
    }

    /// The declared requirements of `name` at `version` as PyPI records them from the release's
    /// core metadata: PEP 508 strings, extras and markers included.
    ///
    /// `None` when PyPI does not know the release or its metadata carries no requirement list,
    /// which a caller must read as "unknown", never as "requires nothing".
    /// The requirements of a release never change, so a copy of any age up to
    /// [`ttl::IMMUTABLE`] serves.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Transient`] for a non-success response other than 404, and
    /// [`CoreError::Parse`] when the document is not the release JSON PyPI publishes.
    pub async fn requires_dist(
        &self,
        name: &str,
        version: &str,
    ) -> Result<Option<Vec<String>>, CoreError> {
        let url = format!(
            "{}/pypi/{name}/{version}/json",
            self.base.trim_end_matches('/')
        );
        let resp = self.http.get(&url, ttl::IMMUTABLE).await?;
        if resp.is_not_found() {
            return Ok(None);
        }
        if !resp.is_success() {
            return Err(CoreError::transient(format!("{url}: HTTP {}", resp.status)));
        }
        let parsed: VersionInfoJson = serde_json::from_str(&resp.body)
            .map_err(|e| CoreError::Parse(format!("{name}@{version}: {e}")))?;
        Ok(parsed.info.requires_dist)
    }

    /// The files of `name` at `version`, or `None` when PyPI does not know the release.
    ///
    /// Files can be added to a release long after its first one, so this is a listing like any
    /// other, and a cached copy without one of the locked `artifacts` is out of date.
    async fn files(
        &self,
        name: &str,
        version: &Version,
        artifacts: &[ArtifactId],
    ) -> Result<Option<Vec<PyFile>>, CoreError> {
        let url = format!(
            "{}/pypi/{name}/{version}/json",
            self.base.trim_end_matches('/')
        );
        let parse = |body: &str| {
            serde_json::from_str(body)
                .map_err(|e| CoreError::Parse(format!("{name}@{version}: {e}")))
        };
        let lists = |release: &VersionJson| offers_every(&raw_artifacts(&release.urls), artifacts);
        let release = self.http.get_listing(&url, parse, lists).await?;
        Ok(release.map(|release| release.urls))
    }

    /// The releases from `index`, which uv locked `package` from, if it dates them.
    ///
    /// PyPI answers for any other index, such as a mirror that needs uv's login.
    /// If PyPI cannot either, the answer of the index stands.
    async fn index_releases(
        &self,
        index: &str,
        package: &PackageId,
        locked: &Version,
        artifacts: &[ArtifactId],
    ) -> Result<Vec<RawRelease>, CoreError> {
        let listing = self.simple(index, &package.name, locked, artifacts).await;
        let mut files = listing.iter().flatten().flat_map(|r| &r.artifacts);
        if files.any(|file| file.published_at.is_some()) {
            return listing;
        }
        self.undated.lock().insert(index.to_owned());
        self.pypi_releases(&package.name, locked).await.or(listing)
    }

    async fn pypi_releases(
        &self,
        name: &str,
        locked: &Version,
    ) -> Result<Vec<RawRelease>, CoreError> {
        let url = format!("{}/pypi/{name}/json", self.base.trim_end_matches('/'));
        let parse = |body: &str| {
            serde_json::from_str(body).map_err(|e| CoreError::Parse(format!("{name}: {e}")))
        };
        let lists = |listing: &AllJson| {
            let mut versions = listing.releases.keys();
            versions.any(|listed| same_version(listed, locked.as_str()))
        };
        let Some(parsed) = self.http.get_listing(&url, parse, lists).await? else {
            return Err(CoreError::NotFound(name.to_owned()));
        };
        Ok(parsed
            .releases
            .into_iter()
            .map(|(vers, files)| {
                let artifacts = raw_artifacts(&files);
                let published_at = if artifacts.is_empty() {
                    newest_or_none(file_upload_times(&files))
                } else {
                    newest_or_none(artifacts.iter().map(|artifact| artifact.published_at))
                };
                RawRelease {
                    version: Version::new(vers),
                    published_at,
                    yanked: all_yanked(&files),
                    artifacts,
                }
            })
            .collect())
    }
}

#[async_trait]
impl PackageRegistry for PyPi {
    async fn releases(
        &self,
        package: &PackageId,
        locked: &Version,
    ) -> Result<Vec<RawRelease>, CoreError> {
        match package.index() {
            Some(index) => self.index_releases(index, package, locked, &[]).await,
            None => self.pypi_releases(&package.name, locked).await,
        }
    }

    async fn published_at(
        &self,
        pkg: &PackageId,
        version: &Version,
        artifacts: &[ArtifactId],
    ) -> Result<Option<Timestamp>, CoreError> {
        if let Some(index) = pkg.index() {
            let releases = self.index_releases(index, pkg, version, artifacts).await?;
            return Ok(releases
                .iter()
                .find(|release| same_version(release.version.as_str(), version.as_str()))
                .and_then(|release| published_at_for_artifacts(&release.artifacts, artifacts)));
        }
        let Some(files) = self.files(&pkg.name, version, artifacts).await? else {
            return Ok(None);
        };
        let release_artifacts = raw_artifacts(&files);
        Ok(if artifacts.is_empty() || release_artifacts.is_empty() {
            newest_or_none(file_upload_times(&files))
        } else {
            published_at_for_artifacts(&release_artifacts, artifacts)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "http://127.0.0.1:1";
    const FILE: &str =
        r#"{"filename":"demo-1.0.tar.gz","upload_time_iso_8601":"2026-01-01T00:00:00Z"}"#;

    /// A client whose PyPI is unreachable and answers only with the cached `pages`.
    fn cached(cache: &std::path::Path, pages: &[(&str, u16, String)]) -> Result<PyPi, CoreError> {
        for (path, status, body) in pages {
            cooldown_registry::cache::write_entry(
                cache,
                &format!("{HOST}/{path}"),
                &cooldown_registry::CacheEntry {
                    fetched_at: Timestamp::now().to_string(),
                    etag: None,
                    status: *status,
                    body: body.clone(),
                    request_body: None,
                    last_modified: None,
                },
            )?;
        }
        Ok(PyPi {
            http: SharedHttp::new(cache, cooldown_registry::HttpOptions::default())?,
            undated: Arc::default(),
            base: HOST.to_string(),
        })
    }

    /// A cached document answers for a version it lists under any spelling, and for a release whose
    /// locked files it names; otherwise PyPI, unreachable here, is asked.
    #[tokio::test]
    async fn a_version_or_file_the_cached_copy_lacks_is_looked_up() -> Result<(), CoreError> {
        let cache = tempfile::tempdir()?;
        let pages = [
            (
                "pypi/demo/json",
                200,
                format!(r#"{{"releases":{{"1.0":[{FILE}]}}}}"#),
            ),
            ("pypi/demo/1.0/json", 200, format!(r#"{{"urls":[{FILE}]}}"#)),
        ];
        let pypi = cached(cache.path(), &pages)?;
        let demo = PackageId::new(crate::tool::UV_ID, "demo", None);
        let locked = Version::new("1.0");
        let sdist = artifact_id_from_filename("demo-1.0.tar.gz");
        let wheel = artifact_id_from_filename("demo-1.0-py3-none-any.whl");

        assert_eq!(pypi.releases(&demo, &Version::new("1.0.0")).await?.len(), 1);
        assert_eq!(
            pypi.published_at(&demo, &locked, std::slice::from_ref(&sdist))
                .await?,
            "2026-01-01T00:00:00Z".parse().ok()
        );
        std::assert_matches!(
            pypi.releases(&demo, &Version::new("1.1")).await,
            Err(CoreError::Transient(_))
        );
        std::assert_matches!(
            pypi.published_at(&demo, &locked, &[sdist, wheel]).await,
            Err(CoreError::Transient(_))
        );
        Ok(())
    }

    /// A mirror that needs a login, or gives no dates, serves the releases of PyPI.
    #[tokio::test]
    async fn pypi_answers_for_an_index_without_dated_releases() -> Result<(), CoreError> {
        let sign_in = "<html>Please sign in</html>";
        let undated = r#"{"files":[{"filename":"demo-1.0.tar.gz"}]}"#;
        for listing in [sign_in, undated] {
            let cache = tempfile::tempdir()?;
            let pages = [
                ("simple/demo/", 200, listing.to_owned()),
                ("simple/own/", 200, listing.replace("demo", "own")),
                (
                    "pypi/demo/json",
                    200,
                    format!(r#"{{"releases":{{"1.0":[{FILE}]}}}}"#),
                ),
                ("pypi/own/json", 404, String::new()),
            ];
            let pypi = cached(cache.path(), &pages)?;
            let index = format!("{HOST}/simple");
            let package =
                |name| PackageId::new(crate::tool::UV_ID, name, None).with_index(Some(&index));
            let locked = Version::new("1.0");
            let date = "2026-01-01T00:00:00Z".parse().ok();

            let releases = pypi.releases(&package("demo"), &locked).await?;
            assert_eq!(releases[0].published_at, date);
            assert_eq!(
                pypi.published_at(&package("demo"), &locked, &[]).await?,
                date
            );
            assert!(pypi.undated.lock().contains(&index));

            // PyPI does not know this one, so what the index answered stands.
            match pypi.releases(&package("own"), &locked).await {
                Ok(releases) => assert_eq!(releases[0].published_at, None),
                Err(err) => std::assert_matches!(err, CoreError::Parse(_)),
            }
        }
        Ok(())
    }
}
