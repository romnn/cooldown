//! The GOPROXY-backed [`PackageRegistry`]. A version is dated by the `Time` field of its `.info`,
//! normally the time of its commit, parsed to a typed instant (never compared as a string).
//! Module paths are escaped with the `!`-lowercase rule; 404/410 is the single "absent" signal.

use crate::semver;
use async_trait::async_trait;
use cooldown_core::{ArtifactId, CoreError, PackageId, PackageRegistry, RawRelease, Version};
use cooldown_registry::{SharedHttp, ttl};
use jiff::Timestamp;
use std::str::Chars;

/// A Go module proxy client over the shared HTTP layer.
#[derive(Clone)]
pub struct GoProxy {
    http: SharedHttp,
    /// The proxies Go asks, in order.
    bases: Vec<ProxyBase>,
    /// The patterns of the modules Go asks no proxy for (`GONOPROXY`).
    gonoproxy: String,
}

/// The settings that decide which proxy Go asks for a module, as `go env -json` prints them.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ProxySettings {
    /// `GOPROXY`: the proxies to ask, in order.
    #[serde(rename = "GOPROXY")]
    pub goproxy: String,
    /// `GONOPROXY`: patterns of the modules to ask no proxy for, by default those of `GOPRIVATE`.
    #[serde(rename = "GONOPROXY")]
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
    /// The `Time` of the version, normally that of its commit, if the `.info` response carried a
    /// parseable one.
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
    #[must_use]
    pub fn new(http: SharedHttp, settings: ProxySettings) -> Self {
        GoProxy {
            http,
            bases: parse_goproxy(&settings.goproxy),
            gonoproxy: settings.gonoproxy,
        }
    }

    /// Whether Go asks no proxy for `module`, so that its path stays out of every request.
    #[must_use]
    pub fn is_unproxied(&self, module: &str) -> bool {
        matches_prefix_patterns(&self.gonoproxy, module)
    }

    /// The registry `module` is reported under: the host of the first proxy, or `None` for a module
    /// Go asks no proxy for.
    #[must_use]
    pub fn registry_name(&self, module: &str) -> Option<String> {
        if self.is_unproxied(module) {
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
        if self.is_unproxied(module) {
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
                // The next proxy's answer may be cached.
                Err(err @ CoreError::OfflineMiss(_)) => last_err = Some(err),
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

    /// The versions a proxy lists for `module`, or its latest one if it lists none.
    ///
    /// Those that Go would not select for a module locked at `current` are left out, so nothing is
    /// looked up for them.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`list`](Self::list) and [`latest`](Self::latest).
    pub(crate) async fn selectable_versions(
        &self,
        module: &str,
        current: &str,
    ) -> Result<Vec<String>, CoreError> {
        let mut versions = self.list(module).await?;
        if versions.is_empty()
            && let Some(latest) = self.latest(module).await?
        {
            versions.push(latest.version);
        }
        versions.retain(|version| is_selectable(version, current));
        Ok(versions)
    }

    /// When `module` was published at `version`, or `None` when no proxy has a readable date.
    ///
    /// # Errors
    ///
    /// Returns the lookup error if the proxy cannot be reached or the offline cache misses.
    pub(crate) async fn release_date(
        &self,
        module: &str,
        version: &str,
    ) -> Result<Option<Timestamp>, CoreError> {
        readable(self.date(module, version).await)
    }

    async fn date(&self, module: &str, version: &str) -> Result<Option<Timestamp>, CoreError> {
        // Pseudo-versions encode their commit time; trust the embedded value without a network
        // round-trip.
        if let Some(time) = semver::pseudo_time(version) {
            return Ok(Some(time));
        }
        let info = self.info(module, version).await?;
        Ok(info.and_then(|info| info.time))
    }

    /// Attach publish times to an explicit version list,
    /// producing [`RawRelease`]s. The Go adapter uses this to time the version set Go itself
    /// reports (`go list -m -versions`) rather than the raw `@v/list`, so cooldown reasons over the
    /// versions Go would actually select.
    ///
    /// # Errors
    ///
    /// Returns the lookup error if a required `.info` file cannot be fetched.
    /// A proxy response of 404, 410 or unreadable metadata leaves only that version undated.
    pub async fn releases_for(
        &self,
        module: &str,
        versions: Vec<String>,
    ) -> Result<Vec<RawRelease>, CoreError> {
        // Fetch .info for every version concurrently; the per-host semaphore bounds load.
        let dates = versions
            .iter()
            .map(|version| self.release_date(module, version));
        let dates = futures::future::join_all(dates).await;
        versions
            .into_iter()
            .zip(dates)
            .map(|(version, published_at)| {
                Ok(RawRelease {
                    version: Version::new(version),
                    published_at: published_at?,
                    yanked: false, // Go has no version retraction in the proxy metadata
                    artifacts: Vec::new(),
                })
            })
            .collect()
    }
}

/// Whether Go would select `version` for a module locked at `current`.
///
/// Mirrors Go's `go get -u`/`@latest` rule for `+incompatible` versions (major ≥ 2 tagged on a
/// path with no `/vN` suffix and no `go.mod`). The raw GOPROXY `@v/list` returns every such tag,
/// but Go only *selects* one when the module has not adopted module-style versioning on the line
/// you are on: a pin already on the `+incompatible` line (github.com/docker/cli
/// v29.5.2+incompatible) keeps moving within it, while a pin on a compatible, go.mod-bearing
/// version (k8s.io/client-go v0.36.1) never jumps to a bare `+incompatible` tag (its ancient
/// v11.0.0+incompatible). This matches what `go list -m -versions` reports, so cooldown only ever
/// suggests what Go would. The current pin is itself never dropped (a compatible pin is not
/// `+incompatible`; an incompatible pin keeps the whole line).
pub(crate) fn is_selectable(version: &str, current: &str) -> bool {
    semver::is_valid(version)
        && (semver::is_incompatible(current) || !semver::is_incompatible(version))
}

/// A proxy's answer about one version, or none where it is not readable.
/// A failed lookup says nothing about the version, so it stays an error.
pub(crate) fn readable<T>(answer: Result<Option<T>, CoreError>) -> Result<Option<T>, CoreError> {
    match answer {
        Err(CoreError::Parse(_)) => Ok(None),
        answer => answer,
    }
}

#[async_trait]
impl PackageRegistry for GoProxy {
    async fn releases(
        &self,
        package: &PackageId,
        locked: &Version,
    ) -> Result<Vec<RawRelease>, CoreError> {
        let module = &package.name;
        let versions = self.selectable_versions(module, locked.as_str()).await?;
        self.releases_for(module, versions).await
    }

    async fn published_at(
        &self,
        pkg: &PackageId,
        version: &Version,
        _artifacts: &[ArtifactId],
    ) -> Result<Option<Timestamp>, CoreError> {
        self.date(&pkg.name, version.as_str()).await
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

/// Whether one of the comma-separated `globs` matches `module` or a prefix of its path elements:
/// Go's `module.MatchPrefixPatterns`, which it matches `GONOPROXY` with.
fn matches_prefix_patterns(globs: &str, module: &str) -> bool {
    globs.split(',').any(|glob| {
        let glob = glob.strip_suffix('/').unwrap_or(glob);
        // A glob is held against as many leading path elements as it has itself.
        let slashes = glob.matches('/').count();
        let prefix = module
            .match_indices('/')
            .nth(slashes)
            .and_then(|(end, _)| module.get(..end))
            .unwrap_or(module);
        !glob.is_empty() && glob_matches(glob, prefix)
    })
}

/// Whether `glob` matches all of `name`: Go's `path.Match`, whose dialect no glob crate shares.
/// A malformed glob matches nothing.
fn glob_matches(glob: &str, name: &str) -> bool {
    let mut glob = glob.chars();
    let mut name = name.chars();
    let one_matches = match glob.next() {
        None => return name.as_str().is_empty(),
        Some('*') => {
            // Let the star take one character more at a time, within its path element.
            while !glob_matches(glob.as_str(), name.as_str()) {
                if name.next().is_none_or(|taken| taken == '/') {
                    return false;
                }
            }
            return true;
        }
        Some('?') => name.next().is_some_and(|character| character != '/'),
        Some('[') => name
            .next()
            .is_some_and(|character| class_matches(&mut glob, character) == Some(true)),
        Some('\\') => glob
            .next()
            .is_some_and(|literal| name.next() == Some(literal)),
        Some(literal) => name.next() == Some(literal),
    };
    one_matches && glob_matches(glob.as_str(), name.as_str())
}

/// Reads the rest of a `[…]` class from `glob`, and returns whether `character` is in it, or `None`
/// for a malformed class.
fn class_matches(glob: &mut Chars<'_>, character: char) -> Option<bool> {
    fn bound(glob: &mut Chars<'_>) -> Option<char> {
        match glob.next()? {
            '-' | ']' => None,
            '\\' => glob.next(),
            literal => Some(literal),
        }
    }
    fn skip(glob: &mut Chars<'_>, expected: char) -> bool {
        let found = glob.as_str().starts_with(expected);
        if found {
            glob.next();
        }
        found
    }

    let negated = skip(glob, '^');
    let mut found = false;
    loop {
        let low = bound(glob)?;
        let high = if skip(glob, '-') { bound(glob)? } else { low };
        found |= (low..=high).contains(&character);
        if skip(glob, ']') {
            return Some(found != negated);
        }
    }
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

    /// Each case holds in Go's `module.MatchPrefixPatterns`.
    #[test]
    fn gonoproxy_globs_match_as_they_do_in_go() {
        for (globs, module, expected) in [
            // A glob matches a module by as many leading path elements as it has.
            ("*.corp.example", "git.corp.example", true),
            ("*.corp.example", "git.corp.example/team/secret/v2", true),
            ("*.corp.example", "corp.example/team", false),
            ("*.corp.example", "git.corp.example.com/team", false),
            ("github.com/acme/*", "github.com/acme/tool/v2", true),
            ("github.com/acme/*", "github.com/acme", false),
            ("github.com/acme", "github.com/acme/tool", true),
            ("github.com/acme", "github.com/acme-public/tool", false),
            // A list, a trailing slash, and an empty or malformed entry
            (
                "example.org/one,,[,corp.example/",
                "corp.example/tool",
                true,
            ),
            (
                "example.org/one,,[,corp.example/",
                "example.org/one-more",
                false,
            ),
            ("", "github.com/acme/tool", false),
            // `*` stays within one path element, doubled or not.
            ("github.com/**/internal", "github.com/acme/internal", true),
            ("github.com/**/internal", "github.com/internal", false),
            // Classes, whose literal `-` needs a backslash, and which only `^` negates
            (r"corp.example/svc[\-_]*", "corp.example/svc-api", true),
            (r"corp.example/svc[a-z\-0-9]?", "corp.example/svc-1", true),
            ("corp.example/[!a]*", "corp.example/api", true),
            ("corp.example/[^a]*", "corp.example/api", false),
            ("corp.example/[^a]*", "corp.example/web", true),
            ("corp.example/[-a]*", "corp.example/api", false),
            (r"corp.example/a\*b", "corp.example/a*b", true),
            (r"corp.example\", "corp.example/tool", false),
        ] {
            assert_eq!(
                matches_prefix_patterns(globs, module),
                expected,
                "{globs} on {module}"
            );
        }
    }

    /// Offline, a proxy whose answer is cached serves it, whatever its place in the list.
    /// An answer that no proxy has cached is a miss, which is not the same as no versions.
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
            ProxySettings {
                goproxy: "https://a.example,https://b.example".into(),
                gonoproxy: String::new(),
            },
        );

        let versions = proxy.list("example.com/mod").await.expect("list");
        assert_eq!(versions, vec!["v1.0.0".to_string()]);
        let uncached = proxy.list("example.com/other").await;
        std::assert_matches!(uncached, Err(CoreError::OfflineMiss(_)));
        let package = PackageId::new(crate::GO_ID, "example.com/other", None);
        let version = Version::new("v1.0.0");
        let date = proxy.published_at(&package, &version, &[]).await;
        std::assert_matches!(date, Err(CoreError::OfflineMiss(_)));
    }
}
