//! The [anaconda.org] registry [`PackageRegistry`] for conda packages: the version list and
//! per-version publish times from `api/anaconda.org/package/<channel>/<name>`. The response carries
//! a `files` array (one per build/platform), each file stamped with an `upload_time`.
//! A version's publish instant is the earliest upload across its files, while a locked pin is as
//! young as the newest of the builds it names, since a version is rebuilt under the same number.
//!
//! The `labels` of a file say who gets it.
//! conda and pixi see the files with the label `main`, while a release candidate usually has another.
//! A withdrawn file has the label `broken`, sometimes beside `main`.
//!
//! Packages are resolved from the `conda-forge` channel — by far the dominant community channel.
//! A package only on another channel (e.g. `defaults`) reports as not found.
//!
//! [anaconda.org]: https://api.anaconda.org/docs

use async_trait::async_trait;
use cooldown_core::{ArtifactId, CoreError, PackageId, PackageRegistry, RawRelease, Version};
use cooldown_registry::SharedHttp;
use jiff::Timestamp;
use std::collections::BTreeMap;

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
    files: Vec<CondaFile>,
}

#[derive(serde::Deserialize)]
struct CondaFile {
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    upload_time: Option<String>,
    md5: Option<String>,
    #[serde(default)]
    labels: Vec<String>,
}

impl CondaFile {
    /// When the build was uploaded, if the API dates it.
    fn uploaded(&self) -> Option<Timestamp> {
        self.upload_time.as_deref().and_then(parse_upload_time)
    }

    fn has_label(&self, label: &str) -> bool {
        self.labels.iter().any(|own| own == label)
    }

    fn is_broken(&self) -> bool {
        self.has_label("broken")
    }

    /// Whether conda and pixi get the build from the channel.
    fn is_available(&self) -> bool {
        self.has_label("main") && !self.is_broken()
    }
}

/// The release that the `files` of a version make, or `None` if the channel does not offer it.
///
/// A withdrawn build does not date a version that has others.
fn release(version: &str, files: &[&CondaFile]) -> Option<RawRelease> {
    let with = |wanted: fn(&CondaFile) -> bool| -> Vec<&CondaFile> {
        files.iter().copied().filter(|file| wanted(file)).collect()
    };
    let available = with(CondaFile::is_available);
    let yanked = available.is_empty();
    let builds = if yanked {
        with(CondaFile::is_broken)
    } else {
        available
    };
    (!builds.is_empty()).then(|| RawRelease {
        version: Version::new(version),
        published_at: builds.iter().filter_map(|file| file.uploaded()).min(),
        yanked,
        artifacts: Vec::new(),
    })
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

#[async_trait]
impl PackageRegistry for Conda {
    async fn releases(
        &self,
        package: &PackageId,
        locked: &Version,
    ) -> Result<Vec<RawRelease>, CoreError> {
        let is_locked = |file: &CondaFile| file.version.as_deref() == Some(locked.as_str());
        let lists = |doc: &PackageDoc| doc.files.iter().any(is_locked);
        let Some(doc) = self.get_doc(&package.name, lists).await? else {
            return Err(CoreError::NotFound(package.name.clone()));
        };
        let mut versions: BTreeMap<&str, Vec<&CondaFile>> = BTreeMap::new();
        for file in &doc.files {
            if let Some(version) = &file.version {
                versions.entry(version).or_default().push(file);
            }
        }
        // The locked version stays whatever its labels, since the others are ordered against it.
        let unavailable = |version: &str| {
            (version == locked.as_str()).then(|| RawRelease {
                version: locked.clone(),
                published_at: None,
                yanked: false,
                artifacts: Vec::new(),
            })
        };
        versions.entry(locked.as_str()).or_default();
        Ok(versions
            .iter()
            .filter_map(|(version, files)| release(version, files).or_else(|| unavailable(version)))
            .collect())
    }

    /// Dates a locked pin by the builds it names, each an `artifacts` MD5 digest, the one the API
    /// gives for every file.
    ///
    /// `None` when it names none, or one the channel lacks or does not date.
    async fn published_at(
        &self,
        pkg: &PackageId,
        _version: &Version,
        artifacts: &[ArtifactId],
    ) -> Result<Option<Timestamp>, CoreError> {
        if artifacts.is_empty() {
            return Ok(None);
        }
        let build = |doc: &PackageDoc, locked: &ArtifactId| {
            let mut files = doc.files.iter();
            files.position(|file| file.md5.as_deref() == Some(locked.0.as_str()))
        };
        let lists = |doc: &PackageDoc| artifacts.iter().all(|locked| build(doc, locked).is_some());
        let Some(doc) = self.get_doc(&pkg.name, lists).await? else {
            return Ok(None);
        };
        let uploads: Option<Vec<Timestamp>> = artifacts
            .iter()
            .map(|locked| doc.files.get(build(&doc, locked)?)?.uploaded())
            .collect();
        Ok(uploads.and_then(|uploads| uploads.into_iter().max()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cooldown_core::ToolId;
    use serde_json::{Value, json};

    fn build(version: &str, md5: &str, uploaded: &str, labels: &[&str]) -> Value {
        json!({
            "version": version,
            "md5": md5,
            "sha256": null,
            "upload_time": format!("{uploaded} 00:00:00.000000+00:00"),
            "labels": labels,
        })
    }

    fn at(date: &str) -> Option<Timestamp> {
        format!("{date}T00:00:00Z").parse().ok()
    }

    /// A client whose cache holds `files` for the package `demo`, and which reaches no registry.
    struct Cached {
        #[expect(dead_code, reason = "dropping the guard deletes the cache")]
        cache: tempfile::TempDir,
        conda: Conda,
        demo: PackageId,
    }

    fn cached(files: &[Value]) -> Result<Cached, CoreError> {
        let cache = tempfile::tempdir()?;
        let base = "http://127.0.0.1:1";
        cooldown_registry::cache::write_entry(
            cache.path(),
            &format!("{base}/package/{CHANNEL}/demo"),
            &cooldown_registry::CacheEntry {
                fetched_at: Timestamp::now().to_string(),
                etag: None,
                status: 200,
                body: json!({ "files": files }).to_string(),
                request_body: None,
                last_modified: None,
            },
        )?;
        Ok(Cached {
            conda: Conda {
                http: SharedHttp::new(cache.path(), cooldown_registry::HttpOptions::default())?,
                base: base.to_owned(),
            },
            cache,
            demo: PackageId::new(ToolId("conda"), "demo", Some(CONDA.to_owned())),
        })
    }

    /// A version is as old as its first build, a locked pin as young as the newest build it names,
    /// and a build the channel lacks leaves the pin undated.
    #[tokio::test]
    async fn a_pin_is_dated_by_the_builds_it_names() -> Result<(), CoreError> {
        let cached = cached(&[
            build("1.0", "a1", "2024-01-01", &["main"]),
            build("1.0", "a2", "2026-06-01", &["main"]),
            build("1.1", "b1", "2025-01-01", &["main"]),
        ])?;
        let (conda, demo) = (&cached.conda, &cached.demo);
        let locked = Version::new("1.0");
        let builds = |ids: &[&str]| -> Vec<ArtifactId> {
            ids.iter().map(|id| ArtifactId((*id).to_owned())).collect()
        };

        let releases = conda.releases(demo, &locked).await?;
        let first = releases.first().and_then(|it| it.published_at);
        assert_eq!(first, at("2024-01-01"));

        let one = conda.published_at(demo, &locked, &builds(&["a1"])).await?;
        assert_eq!(one, at("2024-01-01"));
        let both = conda
            .published_at(demo, &locked, &builds(&["a1", "a2"]))
            .await?;
        assert_eq!(both, at("2026-06-01"));
        let unnamed = conda.published_at(demo, &locked, &[]).await?;
        assert_eq!(unnamed, None);
        // The cached copy lacks this build, so the registry, unreachable here, is asked.
        std::assert_matches!(
            conda.published_at(demo, &locked, &builds(&["a3"])).await,
            Err(CoreError::Transient(_))
        );
        Ok(())
    }

    /// The channel offers the builds labeled `main` that are not withdrawn, and they alone date a
    /// version.
    /// A withdrawn version is listed as yanked, one under another label not at all, and the locked
    /// one in any case.
    #[tokio::test]
    async fn the_labels_say_which_versions_the_channel_offers() -> Result<(), CoreError> {
        let cached = cached(&[
            build("1.0", "a1", "2024-01-01", &["demo_rc"]),
            build("1.0", "a2", "2024-02-01", &["main", "broken"]),
            build("1.0", "a3", "2024-03-01", &["main", "demo_rc"]),
            build("1.1", "b1", "2024-04-01", &["broken"]),
            build("1.2", "c1", "2024-05-01", &["main", "broken"]),
            build("1.3", "d1", "2024-06-01", &["demo_rc"]),
            build("1.4", "e1", "2024-07-01", &["demo_rc"]),
        ])?;

        let releases = cached
            .conda
            .releases(&cached.demo, &Version::new("1.4"))
            .await?;

        let listed: Vec<_> = releases
            .iter()
            .map(|release| {
                (
                    release.version.as_str(),
                    release.published_at,
                    release.yanked,
                )
            })
            .collect();
        assert_eq!(
            listed,
            [
                ("1.0", at("2024-03-01"), false),
                ("1.1", at("2024-04-01"), true),
                ("1.2", at("2024-05-01"), true),
                ("1.4", None, false),
            ]
        );
        Ok(())
    }
}
