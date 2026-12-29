//! Release files from the Simple Repository API of the index uv locked.

use crate::artifact::{artifact_id_from_filename, newest_or_none, offers_every};
use crate::{artifact, version};
use cooldown_adapter_util::pep503_normalize;
use cooldown_core::{ArtifactId, CoreError, RawArtifact, RawRelease, Result, Version};
use cooldown_registry::{Listing, SharedHttp, ttl};
use html5gum::{Token, Tokenizer};
use percent_encoding::percent_decode_str;
use std::collections::BTreeMap;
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
    let (distribution, version) = if let Some(stem) = artifact::sdist_stem(filename) {
        stem.rsplit_once('-')?
    } else {
        let mut parts = filename.strip_suffix(".whl")?.split('-');
        let pair = (parts.next()?, parts.next()?);
        matches!(parts.count(), 3 | 4).then_some(pair)?
    };
    (pep503_normalize(distribution) == name).then(|| version::parse(version))?
}

fn parse(name: &str, body: &str) -> Result<Vec<RawRelease>> {
    let invalid = || {
        CoreError::Parse(format!(
            "no readable files for {name}. Check the index URL and login requirements"
        ))
    };
    let files: Box<dyn Iterator<Item = File> + '_> = if body.trim_start().starts_with('<') {
        Box::new(html_files(body))
    } else {
        let project: Project = serde_json::from_str(body).map_err(|_| invalid())?;
        Box::new(project.files.into_iter())
    };
    // Equivalent PEP 440 spellings must contribute to the same release's newest date.
    let mut releases = BTreeMap::new();
    for file in files {
        let Some(version) = file_version(name, &file.filename) else {
            continue;
        };
        let release = releases.entry(version).or_insert_with_key(|v| RawRelease {
            version: Version::new(v.to_string()),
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

/// The releases of `name` that `index` lists, read without uv's login.
pub(crate) async fn releases(
    http: &SharedHttp,
    index: &str,
    name: &str,
    locked: &Version,
    required: &[ArtifactId],
) -> Result<Vec<RawRelease>> {
    let name = pep503_normalize(name);
    let unsupported = || {
        CoreError::Config(format!(
            "{name}: cooldown cannot read a flat index or local folder. Use a Simple API index"
        ))
    };
    let mut url = Url::parse(index).map_err(|_| unsupported())?;
    let path = camino::Utf8Path::new(url.path());
    let flat = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html"));
    if flat || !matches!(url.scheme(), "http" | "https") {
        return Err(unsupported());
    }
    let base = url.path().trim_end_matches('/');
    url.set_path(&format!("{base}/{name}/"));
    let lists = |releases: &Vec<RawRelease>| {
        releases.iter().any(|release| {
            version::same_version(release.version.as_str(), locked.as_str())
                && offers_every(&release.artifacts, required)
        })
    };
    let http = &http.with_accept(ACCEPT);
    let page = url.as_str();
    let parse = &|body: &str| parse(&name, body);
    let fetch = |ttl| async move {
        let response = http.get(page, ttl).await?;
        // Asking again changes nothing, unlike after any other failure.
        if matches!(response.status, 401 | 403) {
            let status = response.status;
            return Err(CoreError::Config(format!(
                "{page}: HTTP {status}, and cooldown does not use uv's login"
            )));
        }
        Listing::read(page, &response, parse)
    };
    let releases = http.listing_with(page, ttl::LISTING, fetch, lists).await?;
    releases.ok_or_else(|| {
        CoreError::NotFound(format!(
            "{name} at {url}. Check the index in uv.lock. Flat indexes are unsupported"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::indoc;

    #[test]
    fn html_reads_encoded_wheels_and_only_groups_files_for_this_distribution() -> Result<()> {
        let releases = parse(
            "ferry-boat",
            indoc! {r#"
            <a href="other-2.tar.gz"></a>
            <a href="../ferry_boat-1.0%2Bcpu-cp313-cp313-linux.whl#sha256=abc" data-upload-time="2025-01-03T00:00:00Z"></a>
            <a href="ferry_boat-1.0+cpu.tar.gz" data-yanked data-upload-time="2025-01-04T00:00:00Z"></a>
        "#},
        )?;
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].version.as_str(), "1.0+cpu");
        assert_eq!(
            releases[0].published_at,
            Some("2025-01-04T00:00:00Z".parse().unwrap())
        );
        assert!(!releases[0].yanked);
        assert_eq!(releases[0].artifacts[0].id.0, "wheel:cp313-cp313-linux");
        Ok(())
    }

    #[test]
    fn json_distinguishes_undated_files_from_an_unreadable_listing() -> Result<()> {
        let releases = parse(
            "ferry",
            indoc! {r#"
            {"files":[
                {"filename":"ferry-1.zip","yanked":""},
                {"filename":"ferry-2.tar.gz","upload-time":"2025-02-01T00:00:00Z"}
            ]}
        "#},
        )?;
        assert!(releases[0].yanked);
        assert_eq!(releases[0].published_at, None);
        assert!(releases[1].published_at.is_some());
        assert!(parse("ferry", "<form>Sign in</form>").is_err());
        Ok(())
    }
}
