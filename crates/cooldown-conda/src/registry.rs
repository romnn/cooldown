//! The [anaconda.org] registry [`PackageRegistry`] for conda packages: the version list and
//! per-version publish times from `api/anaconda.org/package/<channel>/<name>`. The response carries
//! a `versions` list plus a `files` array (one per build/platform), each file stamped with an
//! `upload_time`.
//! A version's publish instant is the earliest upload across its files, while a locked pin is as
//! young as the newest of the builds it names, since a version is rebuilt under the same number.
//!
//! Packages are resolved from the `conda-forge` channel — by far the dominant community channel.
//! A package only on another channel (e.g. `defaults`) reports as not found.
//!
//! [anaconda.org]: https://api.anaconda.org/docs

use async_trait::async_trait;
use cooldown_core::{
    ArtifactId, CoreError, PackageId, PackageRegistry, RawArtifact, RawRelease, Version,
};
use cooldown_registry::SharedHttp;
use cooldown_uv::published_at_for_artifacts;
use jiff::Timestamp;
use std::collections::{HashMap, HashSet};

const DEFAULT_BASE: &str = "https://api.anaconda.org";
/// The one channel the client reads.
pub(crate) const CHANNEL: &str = "conda-forge";

/// The registry name used to tag conda-sourced [`PackageId`]s.
pub const CONDA: &str = "conda";

/// A client for the [anaconda.org] package API, implementing [`PackageRegistry`].
///
/// [anaconda.org]: https://api.anaconda.org/docs
#[derive(Clone)]
pub struct Conda {
    http: SharedHttp,
    base: String,
}

#[derive(serde::Deserialize)]
struct PackageDoc {
    #[serde(default)]
    versions: Vec<String>,
    #[serde(default)]
    files: Vec<CondaFile>,
}

#[derive(serde::Deserialize)]
struct CondaFile {
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    upload_time: Option<String>,
    md5: Option<String>,
}

/// Parses anaconda.org's `upload_time` (`2017-11-15 14:56:40.319000+00:00`) by promoting the
/// date/time separator to the RFC 3339 `T`.
fn parse_upload_time(s: &str) -> Option<Timestamp> {
    s.replacen(' ', "T", 1).parse::<Timestamp>().ok()
}

impl Conda {
    /// Creates a client against the public anaconda.org API, resolving from `conda-forge`.
    #[must_use]
    pub fn new(http: SharedHttp) -> Self {
        Conda {
            http,
            base: DEFAULT_BASE.to_string(),
        }
    }

    /// Returns this registry's name, [`CONDA`], for tagging [`PackageId`]s.
    #[must_use]
    pub fn registry_name(&self) -> String {
        CONDA.to_string()
    }

    /// The document of `name`, whose cached copy serves if it `lists` what is locked.
    async fn get_doc(
        &self,
        name: &str,
        lists: impl Fn(&PackageDoc) -> bool,
    ) -> Result<Option<PackageDoc>, CoreError> {
        let url = format!(
            "{}/package/{CHANNEL}/{name}",
            self.base.trim_end_matches('/')
        );
        let parse = |body: &str| {
            serde_json::from_str(body).map_err(|e| CoreError::Parse(format!("{name}: {e}")))
        };
        self.http.get_listing(&url, parse, lists).await
    }
}

/// The builds of each version, dated and known by their MD5 digest, the one the API gives for every
/// file.
fn builds(files: Vec<CondaFile>) -> HashMap<String, Vec<RawArtifact>> {
    let mut builds: HashMap<String, Vec<RawArtifact>> = HashMap::new();
    for file in files {
        let (Some(version), Some(md5)) = (file.version, file.md5) else {
            continue;
        };
        builds.entry(version).or_default().push(RawArtifact {
            id: ArtifactId(md5),
            published_at: file.upload_time.as_deref().and_then(parse_upload_time),
            markers: Vec::new(),
        });
    }
    builds
}

#[async_trait]
impl PackageRegistry for Conda {
    async fn releases(
        &self,
        package: &PackageId,
        locked: &Version,
    ) -> Result<Vec<RawRelease>, CoreError> {
        let lists = |doc: &PackageDoc| doc.versions.iter().any(|listed| listed == locked.as_str());
        let Some(doc) = self.get_doc(&package.name, lists).await? else {
            return Err(CoreError::NotFound(package.name.clone()));
        };
        let mut builds = builds(doc.files);
        Ok(doc
            .versions
            .into_iter()
            .map(|version| {
                let artifacts = builds.remove(&version).unwrap_or_default();
                RawRelease {
                    version: Version::new(version),
                    published_at: artifacts
                        .iter()
                        .filter_map(|build| build.published_at)
                        .min(),
                    yanked: false,
                    artifacts,
                }
            })
            .collect())
    }

    /// Dates the locked builds `artifacts` names, or none of them when the channel lacks one.
    async fn published_at(
        &self,
        pkg: &PackageId,
        version: &Version,
        artifacts: &[ArtifactId],
    ) -> Result<Option<Timestamp>, CoreError> {
        let lists = |doc: &PackageDoc| {
            let digests: HashSet<&str> =
                doc.files.iter().filter_map(|f| f.md5.as_deref()).collect();
            artifacts
                .iter()
                .all(|locked| digests.contains(locked.0.as_str()))
        };
        let Some(doc) = self.get_doc(&pkg.name, lists).await? else {
            return Ok(None);
        };
        let builds = builds(doc.files);
        Ok(builds
            .get(version.as_str())
            .and_then(|builds| published_at_for_artifacts(builds, artifacts)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cooldown_core::ToolId;

    /// A version is as old as its first build, a locked pin as young as the newest build it names,
    /// and a build the channel lacks leaves the pin undated.
    #[tokio::test]
    async fn a_pin_is_dated_by_the_builds_it_names() -> Result<(), CoreError> {
        let cache = tempfile::tempdir()?;
        let base = "http://127.0.0.1:1";
        let build = |version: &str, md5: &str, uploaded: &str| {
            serde_json::json!({
                "version": version,
                "md5": md5,
                "sha256": null,
                "upload_time": uploaded,
            })
        };
        let document = serde_json::json!({
            "versions": ["1.0", "1.1"],
            "files": [
                build("1.0", "a1", "2024-01-01 00:00:00.000000+00:00"),
                build("1.0", "a2", "2026-06-01 00:00:00.000000+00:00"),
                build("1.1", "b1", "2025-01-01 00:00:00.000000+00:00"),
            ],
        });
        cooldown_registry::cache::write_entry(
            cache.path(),
            &format!("{base}/package/{CHANNEL}/demo"),
            &cooldown_registry::CacheEntry {
                fetched_at: Timestamp::now().to_string(),
                etag: None,
                status: 200,
                body: document.to_string(),
                request_body: None,
                last_modified: None,
            },
        )?;
        let conda = Conda {
            http: SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default())?,
            base: base.to_owned(),
        };
        let demo = PackageId::new(ToolId("conda"), "demo", Some(CONDA.to_owned()));
        let locked = Version::new("1.0");
        let builds = |ids: &[&str]| -> Vec<ArtifactId> {
            ids.iter().map(|id| ArtifactId((*id).to_owned())).collect()
        };
        let old = "2024-01-01T00:00:00Z".parse().ok();
        let rebuilt = "2026-06-01T00:00:00Z".parse().ok();

        let releases = conda.releases(&demo, &locked).await?;
        assert_eq!(releases.first().and_then(|it| it.published_at), old);

        let one = conda.published_at(&demo, &locked, &builds(&["a1"])).await?;
        assert_eq!(one, old);
        let both = conda
            .published_at(&demo, &locked, &builds(&["a1", "a2"]))
            .await?;
        assert_eq!(both, rebuilt);
        // The build of another version is none of this one's.
        let foreign = conda.published_at(&demo, &locked, &builds(&["b1"])).await?;
        assert_eq!(foreign, None);
        // The cached copy lacks this build, so the registry, unreachable here, is asked.
        std::assert_matches!(
            conda.published_at(&demo, &locked, &builds(&["a3"])).await,
            Err(CoreError::Transient(_))
        );
        Ok(())
    }
}
