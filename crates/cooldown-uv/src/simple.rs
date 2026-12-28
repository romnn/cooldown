//! Release files from the Simple Repository API of the index uv locked.

use crate::artifact::{artifact_id_from_filename, newest_or_none, offers_every};
use crate::version;
use cooldown_adapter_util::pep503_normalize;
use cooldown_core::{ArtifactId, CoreError, RawArtifact, RawRelease, Result, Version};
use cooldown_registry::{Listing, SharedHttp, ttl};
use html5gum::{Token, Tokenizer};
use percent_encoding::percent_decode_str;
use std::collections::BTreeMap;
use std::time::Duration;
use url::Url;

const ACCEPT: &str = "application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html;q=0.2, text/html;q=0.01";

#[derive(serde::Deserialize)]
struct Project {
    files: Vec<File>,
}

#[derive(serde::Deserialize)]
struct File {
    filename: String,
    #[serde(rename = "upload-time")]
    uploaded: Option<String>,
    #[serde(default)]
    yanked: serde_json::Value,
}

fn html_files(body: &str) -> impl Iterator<Item = File> {
    Tokenizer::new(body).filter_map(|token| {
        let Token::StartTag(tag) = token.ok()? else {
            return None;
        };
        if tag.name != b"a" {
            return None;
        }
        let attr = |name: &[u8]| std::str::from_utf8(&tag.attributes.get(name)?.value).ok();
        let path = attr(b"href")?.split(['?', '#']).next()?;
        let filename = percent_decode_str(path.rsplit('/').next()?)
            .decode_utf8()
            .ok()?;
        Some(File {
            filename: filename.into_owned(),
            uploaded: attr(b"data-upload-time").map(str::to_owned),
            yanked: attr(b"data-yanked").is_some().into(),
        })
    })
}

fn file_version(name: &str, filename: &str) -> Option<pep440_rs::Version> {
    let (distribution, version) = if let Some(wheel) = filename.strip_suffix(".whl") {
        let mut parts = wheel.split('-');
        let distribution = parts.next()?;
        let version = parts.next()?;
        if !matches!(parts.count(), 3 | 4) {
            return None;
        }
        (distribution, version)
    } else {
        let stem = filename
            .strip_suffix(".tar.gz")
            .or_else(|| filename.strip_suffix(".zip"))?;
        stem.rsplit_once('-')?
    };
    (pep503_normalize(distribution) == name).then(|| version::parse(version))?
}

fn parse(name: &str, body: &str) -> Result<Vec<RawRelease>> {
    let invalid = || {
        CoreError::Parse(format!(
            "the index in uv.lock returned no readable files for {name}. Check the index URL and whether it requires a login"
        ))
    };
    let files = if body.trim_start().starts_with('<') {
        html_files(body).collect()
    } else {
        serde_json::from_str::<Project>(body)
            .map_err(|_| invalid())?
            .files
    };
    // Equivalent PEP 440 spellings must contribute to the same release's newest date.
    let mut releases = BTreeMap::new();
    for file in files {
        let Some(version) = file_version(name, &file.filename) else {
            continue;
        };
        let release = releases
            .entry(version.clone())
            .or_insert_with(|| RawRelease {
                version: Version::new(version.to_string()),
                published_at: None,
                yanked: true,
                artifacts: Vec::new(),
            });
        // Even an empty reason string marks a file as yanked.
        release.yanked &= file.yanked.is_string() || file.yanked == true;
        release.artifacts.push(RawArtifact {
            id: artifact_id_from_filename(&file.filename),
            published_at: file.uploaded.and_then(|time| time.parse().ok()),
            markers: Vec::new(),
        });
    }
    if releases.is_empty() {
        return Err(invalid());
    }
    for release in releases.values_mut() {
        release.published_at =
            newest_or_none(release.artifacts.iter().map(|file| file.published_at));
    }
    Ok(releases.into_values().collect())
}

pub(crate) async fn releases(
    http: &SharedHttp,
    index: &str,
    name: &str,
    locked: &Version,
    required: &[ArtifactId],
) -> Result<Vec<RawRelease>> {
    let name = pep503_normalize(name);
    let invalid =
        || CoreError::Parse("cannot read the index in uv.lock. Check its HTTP or HTTPS URL".into());
    let mut url = Url::parse(index).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    url.path_segments_mut()
        .map_err(|()| invalid())?
        .pop_if_empty()
        .push(&name)
        .push("");
    let origin = url.origin().ascii_serialization();
    let (url, origin, name) = (&url, &origin, &name);
    let fetch = |ttl| async move {
        let unavailable = || {
            CoreError::transient(format!(
                "cannot reach {origin} for {name}. Check index access and retry"
            ))
        };
        let response = http.get_index(url, ACCEPT, ttl).await.map_err(|error| {
            if error.is_transient() {
                unavailable()
            } else {
                error
            }
        })?;
        if response.stale && !http.options().offline {
            return Err(unavailable());
        }
        if matches!(response.status, 401 | 403) {
            return Err(CoreError::transient(format!(
                "{origin} refused access to {name}. Check index permissions. Only uv can use its saved login"
            )));
        }
        Listing::read(origin, &response, |body| parse(name, body))
    };
    let lists = |releases: &Vec<RawRelease>| {
        releases.iter().any(|release| {
            version::same_version(release.version.as_str(), locked.as_str())
                && offers_every(&release.artifacts, required)
        })
    };
    let lookup = http.listing_with(origin, ttl::LISTING, fetch, lists);
    tokio::time::timeout(Duration::from_secs(10), lookup)
        .await
        .map_err(|_| {
            CoreError::transient(format!(
                "{origin} timed out fetching {name}. Check index access and retry"
            ))
        })??
        .ok_or_else(|| {
            CoreError::NotFound(format!("{name} at {origin}. Check the index in uv.lock"))
        })
}
