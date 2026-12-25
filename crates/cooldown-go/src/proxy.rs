//! The GOPROXY-backed [`PackageRegistry`]. Publish times come from `.info` `Time` fields parsed to
//! typed instants (never compared as strings) and passed through the monotonic publish-time floor.
//! Module paths are escaped with the `!`-lowercase rule; 404/410 is the single "absent" signal.

use crate::semver;
use async_trait::async_trait;
use cooldown_core::{ArtifactId, CoreError, PackageId, PackageRegistry, RawRelease, Version};
use cooldown_registry::{SharedHttp, ttl};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use jiff::Timestamp;

/// A Go module proxy client over the shared HTTP layer.
#[derive(Clone)]
pub struct GoProxy {
    http: SharedHttp,
    /// The proxies Go asks, in order.
    bases: Vec<ProxyBase>,
    /// The modules Go asks no proxy for.
    unproxied: GlobSet,
}

/// The settings that decide which proxy Go asks for a module, as `go env` prints them.
#[derive(Debug, Clone)]
pub struct ProxySettings {
    /// `GOPROXY`: the proxies to ask, in order.
    pub goproxy: String,
    /// `GONOPROXY`: patterns of the modules to ask no proxy for, by default those of `GOPRIVATE`.
    pub gonoproxy: String,
}

/// One parsed GOPROXY base entry, including whether errors should fall through to the next entry.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProxyBase {
    /// The HTTP(S) base URL of this proxy entry.
    url: String,
    /// Whether errors other than 404/410 should fall through to the next entry (`|` semantics).
    fallback_on_errors: bool,
}

/// The metadata for a single module version, parsed from a proxy `.info`/`@latest` response.
#[derive(Debug, Clone)]
pub struct ProxyInfo {
    /// The canonical version string reported by the proxy.
    pub version: String,
    /// The publish time, if the `.info` response carried a parseable `Time` field.
    pub time: Option<Timestamp>,
}

#[derive(serde::Deserialize)]
struct InfoJson {
    #[serde(rename = "Version")]
    version: String,
    #[serde(rename = "Time")]
    time: Option<String>,
}

impl GoProxy {
    /// Creates a client over `http` that asks the proxies `settings` name for a module.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Config`] if the `GONOPROXY` patterns cannot be compiled together.
    pub fn new(http: SharedHttp, settings: &ProxySettings) -> Result<Self, CoreError> {
        Ok(GoProxy {
            http,
            bases: parse_goproxy(&settings.goproxy),
            unproxied: parse_gonoproxy(&settings.gonoproxy)?,
        })
    }

    /// The registry `module` is reported under: the host of the first proxy, or `None` for a module
    /// Go asks no proxy for.
    #[must_use]
    pub fn registry_name(&self, module: &str) -> Option<String> {
        if self.unproxied.is_match(module) {
            return None;
        }
        self.bases.first().and_then(|base| host_of(&base.url))
    }

    /// Escape a module path or version per the `!`-lowercase rule.
    fn escape(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            if c.is_ascii_uppercase() {
                out.push('!');
                out.push(c.to_ascii_lowercase());
            } else {
                out.push(c);
            }
        }
        out
    }

    /// The first proxy's answer for `file` of `module`, or `None` when none has it, or none may be
    /// asked for the module.
    async fn get_first(
        &self,
        module: &str,
        file: &str,
        ttl: std::time::Duration,
    ) -> Result<Option<String>, CoreError> {
        if self.unproxied.is_match(module) {
            return Ok(None);
        }
        let module = Self::escape(module);
        let mut last_err: Option<CoreError> = None;
        for base in &self.bases {
            let url = format!("{}/{module}/{file}", base.url.trim_end_matches('/'));
            match self.http.get(&url, ttl).await {
                Ok(resp) if resp.is_not_found() => {} // advance to the next proxy on 404/410
                Ok(resp) if resp.is_success() => return Ok(Some(resp.body)),
                Ok(resp) => {
                    let shown = cooldown_registry::shown_url(&url)?;
                    last_err = Some(CoreError::transient(format!(
                        "{shown}: HTTP {}",
                        resp.status
                    )));
                    if !base.fallback_on_errors {
                        break;
                    }
                }
                Err(CoreError::OfflineMiss(_)) => {} // try the next proxy's cache before giving up
                Err(e) => {
                    last_err = Some(e);
                    if !base.fallback_on_errors {
                        break;
                    }
                }
            }
        }
        match last_err {
            Some(e) => Err(e),
            None => Ok(None), // all bases returned 404, or no bases configured
        }
    }

    /// Fetches `@v/list`: the module's tagged versions, one per line.
    ///
    /// Includes prereleases but not pseudo-versions. Returns an empty vector when no
    /// proxy has a listing for the module (a 404/410 from every base).
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError`] if a proxy responds with a non-success, non-404 status
    /// or the transport itself fails (see [`cooldown_core::CoreError`]).
    pub async fn list(&self, module: &str) -> Result<Vec<String>, CoreError> {
        match self.get_first(module, "@v/list", ttl::LISTING).await? {
            Some(body) => Ok(body
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(std::string::ToString::to_string)
                .collect()),
            None => Ok(Vec::new()),
        }
    }

    /// Fetches `@v/<version>.info`: the metadata for a specific version.
    ///
    /// The response is immutable and cached long. Returns `None` when no proxy has the
    /// version (a 404/410 from every base).
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError::Parse`] if the response body is not valid `.info` JSON,
    /// or a transport-level [`CoreError`] (see [`list`](Self::list)).
    pub async fn info(&self, module: &str, version: &str) -> Result<Option<ProxyInfo>, CoreError> {
        let file = format!("@v/{}.info", Self::escape(version));
        let Some(body) = self.get_first(module, &file, ttl::IMMUTABLE).await? else {
            return Ok(None);
        };
        let parsed: InfoJson = serde_json::from_str(&body)
            .map_err(|e| CoreError::Parse(format!("{module}@{version}.info: {e}")))?;
        let time = parsed
            .time
            .as_deref()
            .and_then(|t| t.parse::<Timestamp>().ok());
        Ok(Some(ProxyInfo {
            version: parsed.version,
            time,
        }))
    }

    /// The module path that the `go.mod` of `module` at `version` declares (`@v/<version>.mod`).
    ///
    /// The response is immutable and cached long.
    /// Returns `None` when no proxy serves the file, or when its `module` directive is not a single
    /// plain path.
    ///
    /// # Errors
    ///
    /// Returns a transport-level [`CoreError`] (see [`list`](Self::list)).
    pub async fn declared_path(
        &self,
        module: &str,
        version: &str,
    ) -> Result<Option<String>, CoreError> {
        let file = format!("@v/{}.mod", Self::escape(version));
        let Some(body) = self.get_first(module, &file, ttl::IMMUTABLE).await? else {
            return Ok(None);
        };
        Ok(crate::gomod::declared_module_path(&body).map(str::to_string))
    }

    /// Fetches `@latest`: the proxy's notion of the module's latest version.
    ///
    /// Used as a fallback when [`list`](Self::list) returns no tagged versions. Returns
    /// `None` when no proxy can resolve a latest version.
    ///
    /// # Errors
    ///
    /// Returns a [`CoreError::Parse`] if the response body is not valid `.info` JSON,
    /// or a transport-level [`CoreError`] (see [`list`](Self::list)).
    pub async fn latest(&self, module: &str) -> Result<Option<ProxyInfo>, CoreError> {
        let Some(body) = self.get_first(module, "@latest", ttl::LISTING).await? else {
            return Ok(None);
        };
        let parsed: InfoJson = serde_json::from_str(&body)
            .map_err(|e| CoreError::Parse(format!("{module}/@latest: {e}")))?;
        let time = parsed
            .time
            .as_deref()
            .and_then(|t| t.parse::<Timestamp>().ok());
        Ok(Some(ProxyInfo {
            version: parsed.version,
            time,
        }))
    }

    /// Apply the monotonic publish-time floor and return the trusted instant.
    fn guard(&self, module: &str, version: &str, observed: Option<Timestamp>) -> Option<Timestamp> {
        let observed = observed?;
        let key = format!("go|{module}@{version}");
        Some(self.http.publish_store().guard(&key, observed).effective)
    }

    /// Attach publish times (passed through the monotonic floor) to an explicit version list,
    /// producing [`RawRelease`]s. The Go adapter uses this to time the version set Go itself
    /// reports (`go list -m -versions`) rather than the raw `@v/list`, so cooldown reasons over the
    /// versions Go would actually select.
    ///
    /// # Errors
    ///
    /// Returns a transient [`CoreError`] if any `.info` fetch fails transiently; a 404 or a single
    /// non-transient per-version failure degrades that version to an unknown publish time.
    pub async fn releases_for(
        &self,
        module: &str,
        versions: Vec<String>,
    ) -> Result<Vec<RawRelease>, CoreError> {
        // Fetch .info for every version concurrently; the per-host semaphore bounds load.
        let futs = versions.iter().map(|v| async move {
            let info = self.info(module, v).await;
            (v.clone(), info)
        });
        let infos = futures::future::join_all(futs).await;

        let mut out = Vec::with_capacity(infos.len());
        for (version, info) in infos {
            let time = match info {
                Ok(Some(i)) => self.guard(module, &version, i.time),
                Err(e) if e.is_transient() => return Err(e),
                // A proxy 404 or a single non-transient `.info` failure → unknown age.
                Ok(None) | Err(_) => None,
            };
            out.push(RawRelease {
                version: Version::new(version),
                published_at: time,
                yanked: false, // Go has no version retraction in the proxy metadata
                artifacts: Vec::new(),
            });
        }
        Ok(out)
    }
}

#[async_trait]
impl PackageRegistry for GoProxy {
    async fn releases(
        &self,
        package: &PackageId,
        _locked: &Version,
    ) -> Result<Vec<RawRelease>, CoreError> {
        let module = &package.name;
        let mut versions = self.list(module).await?;
        if versions.is_empty()
            && let Some(latest) = self.latest(module).await?
        {
            versions.push(latest.version);
        }
        self.releases_for(module, versions).await
    }

    async fn published_at(
        &self,
        pkg: &PackageId,
        version: &Version,
        _artifacts: &[ArtifactId],
    ) -> Result<Option<Timestamp>, CoreError> {
        // Pseudo-versions encode their commit time; trust the embedded value (also passed through
        // the floor) without a network round-trip.
        if let Some(t) = semver::pseudo_time(version.as_str()) {
            return Ok(self.guard(&pkg.name, version.as_str(), Some(t)));
        }
        match self.info(&pkg.name, version.as_str()).await? {
            Some(info) => Ok(self.guard(&pkg.name, version.as_str(), info.time)),
            None => Ok(None),
        }
    }
}

/// Parses `GOPROXY` into the HTTP(S) proxies Go asks, in order: `,` falls through to the next one
/// only on 404/410, and `|` on any error.
///
/// As in Go, `direct` and `off` end the list, and an entry without a scheme is an `https` one.
fn parse_goproxy(raw: &str) -> Vec<ProxyBase> {
    let mut bases = Vec::new();
    for item in raw.split_inclusive([',', '|']) {
        let url = item.trim_end_matches([',', '|']).trim();
        let url = match url {
            "direct" | "off" => break,
            _ if url.starts_with("http://") || url.starts_with("https://") => url.to_string(),
            _ if url.contains(['.', ':', '/']) && !url.contains(":/") && !url.starts_with('/') => {
                format!("https://{url}")
            }
            _ => continue,
        };
        bases.push(ProxyBase {
            url,
            fallback_on_errors: item.ends_with('|'),
        });
    }
    bases
}

/// Parses `GONOPROXY`, comma-separated globs that each match a module path or a prefix of its
/// elements (see `go help module-private`).
///
/// A malformed glob matches nothing, as in Go.
fn parse_gonoproxy(raw: &str) -> Result<GlobSet, CoreError> {
    let mut globs = GlobSetBuilder::new();
    for pattern in raw.split(',').map(|pattern| pattern.trim_end_matches('/')) {
        for glob in [pattern.to_string(), format!("{pattern}/**")] {
            let glob = GlobBuilder::new(&glob)
                .literal_separator(true)
                .backslash_escape(true)
                .build();
            if let Ok(glob) = glob {
                globs.add(glob);
            }
        }
    }
    globs
        .build()
        .map_err(|err| CoreError::Config(format!("GONOPROXY: {err}")))
}

/// Extract the host from a base URL without pulling in a URL-parsing dependency.
fn host_of(url: &str) -> Option<String> {
    let after = url.split("://").nth(1)?;
    let authority = after.split('/').next()?;
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host);
    (!host.is_empty()).then(|| host.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_uppercase() {
        assert_eq!(
            GoProxy::escape("github.com/Sirupsen/logrus"),
            "github.com/!sirupsen/logrus"
        );
        assert_eq!(
            GoProxy::escape("github.com/GoogleCloudPlatform/x"),
            "github.com/!google!cloud!platform/x"
        );
        assert_eq!(
            GoProxy::escape("v3.0.0+incompatible"),
            "v3.0.0+incompatible"
        );
    }

    fn base(url: &str, fallback_on_errors: bool) -> ProxyBase {
        ProxyBase {
            url: url.to_string(),
            fallback_on_errors,
        }
    }

    #[test]
    fn parses_goproxy_list() {
        assert_eq!(
            parse_goproxy("https://proxy.golang.org,direct"),
            [base("https://proxy.golang.org", false)]
        );
        assert_eq!(
            parse_goproxy("https://a.example|https://b.example|off"),
            [
                base("https://a.example", true),
                base("https://b.example", true)
            ]
        );
        // Go asks nothing after `direct` or `off`, so neither may cooldown.
        assert_eq!(
            parse_goproxy("localhost:3000|proxy.corp.example/go, direct, https://proxy.golang.org"),
            [
                base("https://localhost:3000", true),
                base("https://proxy.corp.example/go", false)
            ]
        );
        assert_eq!(parse_goproxy("off"), []);
        assert_eq!(parse_goproxy("file:///srv/modules"), []);
    }

    /// The cases follow `module.MatchPrefixPatterns`, which Go matches `GONOPROXY` with.
    #[test]
    fn gonoproxy_globs_match_a_prefix_of_the_module_path() {
        let unproxied = parse_gonoproxy("*.corp.example,github.com/acme/*/,example.org/one,[")
            .expect("patterns");
        for module in [
            "git.corp.example",
            "git.corp.example/team/secret/v2",
            "github.com/acme/tool",
            "github.com/acme/tool/v2",
            "example.org/one",
        ] {
            assert!(unproxied.is_match(module), "{module}");
        }
        for module in [
            "corp.example/team",
            "a.git.corp.example.com/team",
            "github.com/acme",
            "github.com/acme-public/tool",
            "example.org/one-more",
        ] {
            assert!(!unproxied.is_match(module), "{module}");
        }
        let unproxied = parse_gonoproxy("").expect("no patterns");
        assert!(!unproxied.is_match("github.com/acme/tool"));
    }

    #[tokio::test]
    async fn offline_tries_later_proxy_cache_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let http = SharedHttp::new(
            dir.path(),
            cooldown_registry::HttpOptions {
                offline: true,
                ..Default::default()
            },
        )
        .expect("shared http");
        let later_url = "https://b.example/example.com/mod/@v/list";
        cooldown_registry::cache::write_entry(
            dir.path(),
            later_url,
            &cooldown_registry::cache::CacheEntry {
                fetched_at: "2026-06-18T00:00:00Z".into(),
                etag: None,
                status: 200,
                body: "v1.0.0\n".into(),
                request_body: None,
                last_modified: None,
            },
        )
        .expect("cache entry");

        let proxy = GoProxy::new(
            http,
            &ProxySettings {
                goproxy: "https://a.example,https://b.example".into(),
                gonoproxy: String::new(),
            },
        )
        .expect("proxy settings");

        let versions = proxy.list("example.com/mod").await.expect("list");
        assert_eq!(versions, vec!["v1.0.0".to_string()]);
    }
}
